//! Advance physical time in transaction order and apply circuit edits atomically at accepted
//! boundaries.
use crate::{
    model::element::{Element, rejected},
    solver::{
        SolveError, cooperative,
        transient::{Accuracy, GameStepPolicy, TransientCircuit, Trial, reduced_step},
    },
    state::AcceptedState,
};
use em_protocol::contract::{Accepted, Advance, Diagnostic, Revision, Status};
use std::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    task::Poll,
    time::{Duration, Instant},
};

mod inputs;
mod protection;
mod snapshot;

type ParameterRequest = (
    Revision,
    f64,
    Vec<(em_protocol::contract::Id, crate::model::element::Element)>,
);

// Cooperative suspension may retain event-search progress. Circuit or input changes invalidate it.
// Snapshots contain accepted state only.
struct ProtectionBracket {
    anchor: f64,
    low: f64,
    high: AcceptedState,
    seed: Option<AcceptedState>,
    triggers: Vec<usize>,
    // Only trajectories that meet normal accuracy requirements tighten the bracket. A single-step
    // probe selects the next time to validate.
    validation_time: Option<f64>,
    bisect: bool,
}

impl ProtectionBracket {
    fn estimate(
        &self,
        circuit: &TransientCircuit,
        low: &AcceptedState,
        high: &AcceptedState,
    ) -> Option<f64> {
        let thermal = circuit.first_thermal_crossing(low, high.time_seconds);
        high.operating_point
            .branches
            .iter()
            .enumerate()
            .filter_map(|(i, point)| {
                if thermal.is_some() && circuit.branches[i].element.thermal_node().is_some() {
                    return None;
                }
                let right = circuit.protection_margin(i, point)?;
                let left = circuit.protection_margin(i, &low.operating_point.branches[i])?;
                if left >= 0.0 || right < 0.0 {
                    return None;
                }
                let fraction = -left / (right - left);
                Some(low.time_seconds + (high.time_seconds - low.time_seconds) * fraction)
            })
            .chain(thermal)
            .filter(|time| time.is_finite())
            .min_by(f64::total_cmp)
    }

    fn first(
        circuit: &TransientCircuit,
        seed: Option<&AcceptedState>,
        trial: Trial,
    ) -> Result<Result<Self, AcceptedState>, Diagnostic> {
        let anchor = circuit.accepted().time_seconds;
        let mut previous = seed.cloned();
        let states = trial
            .intermediate
            .into_iter()
            .chain(std::iter::once(trial.end));
        for mut state in states {
            if let Some(seed) = seed {
                // Each substep result spans the interval since the trial began, so only the
                // original prefix needs prepending.
                state.measurements.prepend_window(&seed.measurements)?;
                let mut sampler = seed.sampler.clone();
                state.sampler.commit_samples(&mut sampler);
            }
            let triggers = protection::triggered(circuit, &state);
            if !triggers.is_empty() {
                return Ok(Ok(Self {
                    anchor,
                    low: previous.as_ref().map_or(anchor, |s| s.time_seconds),
                    high: state,
                    seed: previous,
                    triggers,
                    validation_time: None,
                    bisect: false,
                }));
            }
            previous = Some(state);
        }
        Ok(Err(previous.expect("trajectory contains an endpoint")))
    }
}

fn cooperative_pause(cancelled: &AtomicBool, reason: &str) -> Diagnostic {
    Diagnostic {
        status: Status::Partial,
        reason: if cancelled.load(Ordering::Acquire) {
            "Cancelled"
        } else {
            reason
        }
        .into(),
    }
}

type TrialFuture = Pin<
    Box<
        dyn Future<
                Output = (
                    Result<Trial, SolveError>,
                    GameStepPolicy,
                    Vec<GameStepPolicy>,
                ),
            > + Send,
    >,
>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrialPurpose {
    Advance,
    Ringing,
    ProtectionProbe,
    ProtectionValidation,
}

#[derive(Default)]
struct TrialCursor {
    carrier_declined: bool,
    port_declined: bool,
    // A shortened prefix needs one accepted detailed step across the
    // suspected edge. A failed solve instead disables ports for this window.
    port_edge: Option<f64>,
    port_resumes: u8,
    ringing_fallback_until: Option<f64>,
    window_end: Option<f64>,
    errors: crate::solver::progress::ErrorHistory,
    restart_end: Option<f64>,
    policy: GameStepPolicy,
    unit_policies: Vec<GameStepPolicy>,
    pending: Option<(f64, f64, TrialPurpose, TrialFuture)>,
}

impl TrialCursor {
    fn poll(
        &mut self,
        kernel: &TransientCircuit,
        seed: Option<&AcceptedState>,
        end: f64,
        accuracy: Option<Accuracy>,
        purpose: TrialPurpose,
        world_tick: bool,
        started: Instant,
        budget: Option<Duration>,
        cancelled: &AtomicBool,
    ) -> Poll<Result<Trial, SolveError>> {
        let anchor = seed.unwrap_or_else(|| kernel.accepted()).time_seconds;
        if !self
            .pending
            .as_ref()
            .is_some_and(|p| p.0 == anchor && p.1 == end && p.2 == purpose)
        {
            crate::solver::replay_profile::begin_trial();
            let trial = kernel.trial_seed(seed);
            let use_ports = world_tick
                && purpose == TrialPurpose::Advance
                && !self.port_declined
                && accuracy.is_some_and(Accuracy::gameplay)
                && trial.port_window_ready();
            let mut policy = self.policy;
            let mut unit_policies = std::mem::take(&mut self.unit_policies);
            self.pending = Some((
                anchor,
                end,
                purpose,
                Box::pin(async move {
                    let result = match accuracy {
                        Some(accuracy) if use_ports => {
                            trial
                                .region_window(end, accuracy, &mut policy, &mut unit_policies)
                                .await
                        }
                        Some(accuracy) if purpose == TrialPurpose::Ringing => {
                            trial.ringing_macro(end, accuracy).await
                        }
                        _ if purpose == TrialPurpose::ProtectionProbe => {
                            trial.protection_probe(end).await
                        }
                        Some(accuracy) if policy.backward_euler() => {
                            trial.backward_euler_trial(end, accuracy, true).await
                        }
                        Some(accuracy) => {
                            trial
                                .refined_trial(
                                    end,
                                    accuracy,
                                    world_tick,
                                    &mut policy,
                                    &mut unit_policies,
                                )
                                .await
                        }
                        None => trial
                            .trial_async(end)
                            .await
                            .map(|state| Trial::single(state, 0.0)),
                    };
                    (result, policy, unit_policies)
                }),
            ));
        }
        let (_, _, _, future) = self.pending.as_mut().expect("installed trial");
        // Check cancellation between short polls even when the caller's deadline is distant.
        let poll_start = crate::solver::replay_profile::trial_poll_start();
        let iteration_start = crate::solver::progress::trial_iteration_start();
        let backward_euler = self.policy.backward_euler();
        let result = loop {
            let remaining = budget.map_or(Duration::MAX, |budget| {
                budget.saturating_sub(started.elapsed())
            });
            if cancelled.load(Ordering::Acquire) || remaining.is_zero() {
                break Poll::Pending;
            }
            match cooperative::poll(
                future.as_mut(),
                Instant::now(),
                remaining.min(Duration::from_millis(2)),
                cancelled,
            ) {
                Poll::Pending => continue,
                Poll::Ready((trial, policy, policies)) => {
                    // GameStepPolicy records its own accepted/rejected trial before retry.
                    if purpose == TrialPurpose::ProtectionProbe
                        || !world_tick
                        || !accuracy.is_some_and(Accuracy::gameplay)
                    {
                        crate::solver::progress::rejection(
                            if purpose == TrialPurpose::ProtectionProbe {
                                "protection probe"
                            } else if self.policy.backward_euler() {
                                "backward Euler"
                            } else {
                                "adaptive trial"
                            },
                            anchor,
                            end,
                            trial.as_ref(),
                        );
                    }
                    crate::solver::replay_profile::finish_trial(trial.as_ref().err());
                    self.policy = policy;
                    self.unit_policies = policies;
                    break Poll::Ready(trial);
                }
            }
        };
        if let Some(start) = poll_start {
            crate::solver::replay_profile::record_trial_time(start, |p| match purpose {
                TrialPurpose::Advance => &mut p.advance_trials,
                TrialPurpose::ProtectionProbe => &mut p.probe_trials,
                TrialPurpose::ProtectionValidation => &mut p.validation_trials,
                TrialPurpose::Ringing => &mut p.ringing_trials,
            });
        }
        if let Some(before) = iteration_start {
            let kind = match purpose {
                TrialPurpose::Ringing => "ringing macro",
                TrialPurpose::Advance => "advance",
                TrialPurpose::ProtectionProbe => "probe",
                TrialPurpose::ProtectionValidation => "validation",
            };
            let method = if backward_euler {
                "backward Euler"
            } else {
                "adaptive trial"
            };
            crate::solver::progress::record_trial_poll(before, anchor, end, kind, method, &result);
        }
        if result.is_ready() || cancelled.load(Ordering::Acquire) {
            self.pending = None;
        }
        result
    }
}

#[derive(Default, Debug)]
pub struct TickProfile {
    pub slices: u64,
    pub resumed_trials: u64,
    pub harmonic_trials: u64,
    pub game_stages: u64,
    pub newton_iterations: u64,
    pub backtracks: u64,
    pub factor_hits: u64,
    pub recovery_failures: u64,
    pub factorizations: u64,
    pub factor_updates: [u64; 6],
    pub symbolic_rebuilds: u64,
    pub reduced_factorizations: u64,
    pub max_reduced_unknowns: usize,
    pub max_unknowns: usize,
    pub max_nonzeros: usize,
    pub assembly_us: u128,
    pub factor_us: u128,
    pub substitution_us: u128,
    pub localization_us: u128,
}

/// Solve against one immutable input and publish the finished prefix under the original request
/// revision.
pub struct TickContinuation {
    pub profile: TickProfile,
    candidate: CircuitSession,
    request: Advance,
    work: em_protocol::contract::AdvanceWork,
}

impl TickContinuation {
    pub fn new(candidate: CircuitSession, request: Advance) -> Self {
        Self::with_update(candidate, request, false)
    }

    pub fn with_update(mut candidate: CircuitSession, request: Advance, update: bool) -> Self {
        if candidate.accuracy.is_some_and(Accuracy::gameplay)
            && !crate::solver::transient::reference_replay()
        {
            candidate
                .kernel
                .plan_window(update, request.requested_end, candidate.suggested_step);
        }
        if crate::solver::transient::reference_replay()
            && let Some(accuracy) = candidate.accuracy
        {
            // Full and half implicit steps can both skip a fast discharge after
            // a boundary edit. Seed the first reference step from accepted
            // charge/flux rates. Later steps follow the usual error controller.
            let start = candidate.accepted().time_seconds;
            let limit = candidate.kernel.storage_step_limit(accuracy, 1.0);
            candidate.suggested_step = candidate
                .suggested_step
                .min(limit)
                .max(start.next_up() - start);
        }
        if candidate.accuracy.is_some_and(Accuracy::gameplay) {
            let mut slot = 0;
            for (i, branch) in candidate.kernel.branches.iter().enumerate() {
                if !matches!(branch.element, Element::Meter { .. }) {
                    continue;
                }
                let mut counters = candidate
                    .meters
                    .get(slot)
                    .filter(|(_, id, _)| *id == branch.id)
                    .map(|entry| entry.2)
                    .unwrap_or_default();
                if !candidate.kernel.accepted.measurements.branches[i].seed_meter(&mut counters) {
                    continue;
                }
                let entry = (i, branch.id, counters);
                if slot < candidate.meters.len() {
                    candidate.meters[slot] = entry;
                } else {
                    candidate.meters.push(entry);
                }
                slot += 1;
            }
            candidate.meters.truncate(slot);
        } else {
            candidate.meters.clear();
        }
        Self {
            candidate,
            request,
            work: Default::default(),
            profile: Default::default(),
        }
    }

    pub fn poll(&mut self, cancelled: &AtomicBool) -> Result<Option<Accepted>, Diagnostic> {
        self.poll_for(cancelled, u64::MAX)
    }

    pub fn poll_for(
        &mut self,
        cancelled: &AtomicBool,
        remaining_nanos: u64,
    ) -> Result<Option<Accepted>, Diagnostic> {
        let start = self.candidate.accepted().time_seconds;
        let base = self.candidate.revision;
        let slice = Advance {
            accepted_start: start,
            budget_nanos: self.request.budget_nanos.min(remaining_nanos),
            ..self.request
        };
        let profile = &mut self.profile;
        profile.slices += 1;
        profile.resumed_trials += u64::from(self.candidate.trial.pending.is_some());
        let mut result = self.candidate.advance_request(
            slice,
            cancelled,
            true,
            start > self.request.accepted_start,
        )?;
        let counters = crate::solver::last_advance_profile();
        profile.harmonic_trials += counters.harmonic_trials;
        profile.game_stages += counters.game_stages;
        profile.newton_iterations += counters.newton_iterations;
        profile.backtracks += counters.backtracks;
        profile.factor_hits += counters.factor_hits;
        profile.recovery_failures += counters.recovery_failures;
        profile.factorizations += counters.factorizations;
        profile.symbolic_rebuilds += counters.symbolic_rebuilds;
        profile.reduced_factorizations += counters.reduced_factorizations;
        profile.max_reduced_unknowns = profile
            .max_reduced_unknowns
            .max(counters.max_reduced_unknowns);
        for (total, count) in profile
            .factor_updates
            .iter_mut()
            .zip(counters.factor_update_counts())
        {
            *total += count;
        }
        profile.max_unknowns = profile.max_unknowns.max(counters.max_unknowns);
        profile.max_nonzeros = profile.max_nonzeros.max(counters.max_nonzeros);
        profile.assembly_us += counters.assembly_us;
        profile.factor_us += counters.factor_us;
        profile.substitution_us += counters.substitution_us;
        profile.localization_us +=
            counters.localization_validation_us + counters.localization_probe_us;
        let total = &mut self.work;
        let work = result.work;
        total.accepted_steps = total.accepted_steps.saturating_add(work.accepted_steps);
        total.rejected_steps = total.rejected_steps.saturating_add(work.rejected_steps);
        total.discarded_steps = total.discarded_steps.saturating_add(work.discarded_steps);
        total.attempted_steps = total.attempted_steps.saturating_add(work.attempted_steps);
        total.localization_trials = total
            .localization_trials
            .saturating_add(work.localization_trials);
        if result.diagnostic.status == Status::Partial
            && self.candidate.pending_events.is_empty()
            && !cancelled.load(Ordering::Acquire)
        {
            self.candidate.cached = None;
            self.candidate.revision = base;
            return Ok(None);
        }
        // Java reads signed counters. The three disposition counts must add up to the number of
        // attempted steps.
        let limit = i32::MAX as u32;
        total.attempted_steps = total.attempted_steps.min(limit);
        total.accepted_steps = total.accepted_steps.min(total.attempted_steps);
        total.rejected_steps = total
            .rejected_steps
            .min(total.attempted_steps - total.accepted_steps);
        total.discarded_steps = total.attempted_steps - total.accepted_steps - total.rejected_steps;
        total.localization_trials = total.localization_trials.min(limit);
        result.work = *total;
        result.start = self.request.accepted_start;
        // Only now do we have the accepted integral over all slices.
        let measurements = &mut self.candidate.kernel.accepted.measurements;
        if result.diagnostic.status == Status::Ready && measurements.window_start == result.start {
            self.candidate
                .meters
                .retain_mut(|(i, _, counters)| measurements.branches[*i].finish_meter(counters));
        } else {
            self.candidate.meters.clear();
        }
        self.candidate.kernel.solve_budget.accepted_steps = total.accepted_steps;
        self.candidate.cached = Some((self.request, result.clone()));
        Ok(Some(result))
    }

    pub fn progress(&self) -> (f64, Option<(f64, f64)>) {
        (
            self.candidate.accepted().time_seconds,
            self.candidate.trial.pending.as_ref().map(|p| (p.0, p.1)),
        )
    }

    pub fn into_candidate(self) -> CircuitSession {
        self.candidate
    }
}

pub struct CircuitSession {
    // Derived from accepted meter totals. Re-seed after restore or edits.
    meters: Vec<(
        usize,
        em_protocol::contract::Id,
        [crate::observation::MeterCounter; 3],
    )>,
    localization: Option<ProtectionBracket>,
    trial: TrialCursor,
    reduced_anchor: Option<f64>,
    interval: Option<em_protocol::contract::IntervalInputs>,
    external_cached: Option<(Revision, f64, em_protocol::contract::Id, f64, f64)>,
    pending_events: Vec<em_protocol::contract::ProtectionEvent>,
    next_event: u64,
    event_cached: Option<(
        bool,
        Revision,
        f64,
        Vec<em_protocol::contract::Id>,
        Vec<em_protocol::contract::Id>,
    )>,
    revision: Revision,
    kernel: TransientCircuit,
    max_step_seconds: f64,
    cached: Option<(Advance, Accepted)>,
    accuracy: Option<Accuracy>,
    suggested_step: f64,
    parameter_cached: Option<ParameterRequest>,
    topology_cached: Option<(Revision, f64, Vec<crate::solver::dc::DcBranch>, bool, bool)>,
    subscription_cached: Option<em_protocol::contract::WaveformSubscription>,
}

impl CircuitSession {
    /// Construct every destination before transferring ownership. Each branch goes to exactly one
    /// destination with its storage intact.
    pub fn repartition(
        sources: &[(&Self, Revision)],
        targets: &[(Revision, Vec<em_protocol::contract::Id>)],
        time: f64,
    ) -> Result<Vec<Self>, Diagnostic> {
        use std::collections::{HashMap, HashSet};
        if sources.is_empty() || targets.is_empty() {
            return Err(rejected("Empty repartition"));
        }
        let first = sources[0].0;
        for (source, revision) in sources {
            if !time.is_finite()
                || source.revision != *revision
                || source.accepted().time_seconds > time
                || !source.pending_events.is_empty()
                || source.localization.is_some()
                || source.accuracy != first.accuracy
                || source.max_step_seconds != first.max_step_seconds
            {
                return Err(rejected(
                    "Repartition requires idle sources, a nondecreasing time and matching solver settings",
                ));
            }
        }
        let mut combined = first.kernel.clone();
        let mut combined_branches = Vec::new();
        let point = std::sync::Arc::make_mut(&mut combined.accepted.operating_point);
        point.branches.clear();
        point.voltages.clear();
        point.references.clear();
        combined.accepted.measurements.branches.clear();
        combined.accepted.source_phases.clear();
        combined.accepted.energy = Default::default();
        combined.accepted.sampler = Default::default();
        let mut owners = HashMap::new();
        for (source, _) in sources {
            for (i, branch) in source.kernel.branches.iter().enumerate() {
                if owners.insert(branch.id, combined_branches.len()).is_some() {
                    return Err(rejected("Duplicate source branch"));
                }
                combined_branches.push(branch.clone());
                point
                    .branches
                    .push(source.accepted().operating_point.branches[i].clone());
                combined
                    .accepted
                    .measurements
                    .branches
                    .push(source.accepted().measurements.branches[i].clone());
            }
            for (port, value) in &source.accepted().operating_point.voltages {
                if point.voltages.insert(*port, *value).is_some() {
                    return Err(rejected("Source domains share a port"));
                }
            }
            point
                .references
                .extend(&source.accepted().operating_point.references);
            combined.accepted.source_phases.extend(
                source
                    .accepted()
                    .source_phases
                    .iter()
                    .map(|(id, phase)| (*id, *phase)),
            );
            let e = source.accepted().energy;
            let total = &mut combined.accepted.energy;
            total.initial_stored_joules += e.initial_stored_joules;
            total.stored_joules += e.stored_joules;
            total.source_supplied_joules += e.source_supplied_joules;
            total.source_absorbed_joules += e.source_absorbed_joules;
            total.dissipated_joules += e.dissipated_joules;
            total.numerical_damping_joules += e.numerical_damping_joules;
            total.parameter_work_joules += e.parameter_work_joules;
            total.removed_joules += e.removed_joules;
        }
        // Exclude missing intervals from integration. Rebasing the clock preserves charge, heat,
        // source phase and lifetime energy.
        combined.accepted.time_seconds = time;
        combined.accepted.measurements.reset_window(time);
        combined.layout =
            std::sync::Arc::new(crate::topology::Layout::compile(&combined_branches)?);
        combined.branches = std::sync::Arc::new(combined_branches);
        if !combined.accepted.energy.is_finite() {
            return Err(rejected("Non-finite repartition ledger"));
        }
        let mut used = HashSet::new();
        let mut sessions = HashSet::new();
        let mut port_owners = HashMap::new();
        let mut candidates = Vec::new();
        for (target_index, (revision, ids)) in targets.iter().enumerate() {
            if !sessions.insert(revision.session)
                || revision.topology != 0
                || revision.parameters != 0
                || revision.sequence != 0
            {
                return Err(rejected(
                    "Repartition destination must have a fresh session identity",
                ));
            }
            let mut branches = Vec::new();
            for id in ids {
                if !used.insert(*id) {
                    return Err(rejected("Branch assigned to multiple destinations"));
                }
                let branch = combined.branches[*owners
                    .get(id)
                    .ok_or_else(|| rejected("Unknown repartition branch"))?]
                .clone();
                for port in branch.ports() {
                    if let Some(previous) = port_owners.insert(port.device, target_index) {
                        if previous != target_index {
                            return Err(rejected("Repartition splits a device dependency"));
                        }
                    }
                }
                branches.push(branch);
            }
            let mut kernel = combined.rebuild_boundary(branches, false, true)?;
            let stored = kernel.accepted.energy.stored_joules;
            // Divide the aggregate ledger in proportion to retained storage. Copy branch state and
            // measurements by identity. With zero storage, the first destination takes the ledger.
            let total = combined.accepted.energy;
            let weight = if total.stored_joules > 0.0 {
                stored / total.stored_joules
            } else if target_index == 0 {
                1.0
            } else {
                0.0
            };
            kernel.accepted.energy = crate::observation::EnergyLedger {
                initial_stored_joules: total.initial_stored_joules * weight,
                stored_joules: stored,
                source_supplied_joules: total.source_supplied_joules * weight,
                source_absorbed_joules: total.source_absorbed_joules * weight,
                dissipated_joules: total.dissipated_joules * weight,
                numerical_damping_joules: total.numerical_damping_joules * weight,
                parameter_work_joules: total.parameter_work_joules * weight,
                removed_joules: total.removed_joules * weight,
            };
            if !kernel.accepted.energy.is_finite() {
                return Err(rejected("Invalid destination ledger"));
            }
            let mut candidate = Self::new(*revision, kernel, first.max_step_seconds)?;
            candidate.accuracy = first.accuracy;
            candidate.suggested_step = first.suggested_step;
            candidates.push(candidate);
        }
        if used.len() != owners.len() {
            return Err(rejected("Repartition omits retained branches"));
        }
        let stored: f64 = candidates
            .iter()
            .map(|s| s.accepted().energy.stored_joules)
            .sum();
        if (stored - combined.accepted.energy.stored_joules).abs() > 1e-12 + 1e-9 * stored.abs() {
            return Err(rejected("Repartition changed total storage"));
        }
        Ok(candidates)
    }

    /// Adaptive sessions use the caller's work ceiling and retain snapshot accuracy and accepted
    /// state. Fixed-step sessions retain their settings.
    pub fn adaptive_step_limit(&self) -> Option<f64> {
        self.accuracy.map(|_| self.max_step_seconds)
    }

    pub fn retain_adaptive_step_limit(&mut self, owner: Option<f64>) {
        if let (Some(seconds), Some(accuracy)) = (owner, self.accuracy) {
            // The restored accuracy must be achievable under the work ceiling validated when the
            // session was created.
            self.max_step_seconds = seconds.max(accuracy.minimum_step);
            self.suggested_step = self.suggested_step.min(self.max_step_seconds);
            self.trial = TrialCursor::default();
            self.localization = None;
        }
    }

    pub fn new(
        revision: Revision,
        mut kernel: TransientCircuit,
        max_step_seconds: f64,
    ) -> Result<Self, Diagnostic> {
        kernel.harmonic = Default::default();
        kernel.qualification = Default::default();
        Self::from_kernel(revision, kernel, max_step_seconds)
    }

    fn from_kernel(
        revision: Revision,
        kernel: TransientCircuit,
        max_step_seconds: f64,
    ) -> Result<Self, Diagnostic> {
        if !max_step_seconds.is_finite() || max_step_seconds <= 0.0 {
            return Err(rejected("Maximum step must be positive and finite"));
        }
        Ok(Self {
            localization: None,
            trial: TrialCursor::default(),
            reduced_anchor: None,
            meters: Vec::new(),
            interval: None,
            external_cached: None,
            pending_events: Vec::new(),
            next_event: 1,
            event_cached: None,
            revision,
            kernel,
            max_step_seconds,
            cached: None,
            accuracy: None,
            suggested_step: max_step_seconds,
            parameter_cached: None,
            topology_cached: None,
            subscription_cached: None,
        })
    }

    pub fn new_adaptive(
        revision: Revision,
        kernel: TransientCircuit,
        max_step_seconds: f64,
        accuracy: Accuracy,
    ) -> Result<Self, Diagnostic> {
        accuracy.validate()?;
        if accuracy.minimum_step > max_step_seconds {
            return Err(rejected("Minimum step exceeds maximum step"));
        }
        let mut session = Self::new(revision, kernel, max_step_seconds)?;
        session.accuracy = Some(accuracy);
        Ok(session)
    }

    fn reset_step_after_edit(&mut self) {
        self.suggested_step = self.accuracy.map_or(self.max_step_seconds, |a| {
            self.max_step_seconds
                .min(self.kernel.storage_step_limit(a, 0.01))
        });
    }

    /// Measure the first receiver load on the same candidate stages as energy and RMS.
    pub fn observe_pilot(&mut self, branch: em_protocol::contract::Id) -> Result<(), Diagnostic> {
        let index = *self
            .kernel
            .layout
            .branch_indices
            .get(&branch)
            .ok_or_else(|| rejected("Missing pilot receiver"))?;
        self.kernel.accepted.measurements.branches[index].pilot_quadrature =
            Some([self.kernel.accepted.time_seconds, 0.0, 0.0]);
        Ok(())
    }

    pub fn accepted(&self) -> &AcceptedState {
        self.kernel.accepted()
    }

    /// Evaluate both bridge formulations at identical stage times without committing a trajectory.
    pub fn compare_bridge_stages(
        &self,
        seconds: f64,
    ) -> Result<[[crate::solver::dc::DcOperatingPoint; 2]; 2], Diagnostic> {
        crate::solver::cooperative::complete(self.kernel.bridge_stage_pair(seconds))
            .map_err(Into::into)
    }

    pub fn branches(&self) -> &[crate::solver::dc::DcBranch] {
        &self.kernel.branches
    }

    /// Compare full and port-reduced equations at the captured boundary.
    pub fn compare_port_stages(
        &self,
        seconds: f64,
    ) -> Result<[[crate::solver::dc::DcOperatingPoint; 2]; 2], Diagnostic> {
        crate::solver::cooperative::complete(self.kernel.compare_port_stages(seconds))
            .map_err(Into::into)
    }

    /// Exchange energy atomically with a capacity-limited, positive-voltage buffer. Queries
    /// preserve sequence and physical state.
    pub fn exchange_energy(
        &mut self,
        revision: Revision,
        time: f64,
        id: em_protocol::contract::Id,
        delta: f64,
        maximum: f64,
        commit: bool,
    ) -> Result<bool, Diagnostic> {
        let request = (revision, time, id, delta, maximum);
        if commit && self.external_cached == Some(request) && self.revision == revision {
            return Ok(true);
        }
        if revision.session != self.revision.session
            || revision.topology != self.revision.topology
            || revision.parameters != self.revision.parameters
            || time != self.accepted().time_seconds
            || !delta.is_finite()
            || !maximum.is_finite()
            || maximum <= 0.0
            || revision.sequence
                != self
                    .revision
                    .sequence
                    .checked_add(u64::from(commit))
                    .ok_or_else(|| rejected("Sequence exhausted"))?
        {
            return Err(rejected(
                "External energy boundary revision/time/parameter conflict",
            ));
        }
        if !self.pending_events.is_empty() {
            return Err(rejected(
                "External energy boundary awaits protection confirmation",
            ));
        }
        let index = self
            .kernel
            .branches
            .iter()
            .position(|b| b.id == id)
            .ok_or_else(|| rejected("Unknown external buffer identity"))?;
        if !matches!(
            self.kernel.branches[index].element,
            crate::model::element::Element::Capacitor { .. }
        ) {
            return Err(rejected("External buffer must be a capacitor"));
        }
        let remaining = self.accepted().operating_point.branches[index].stored_joules + delta;
        if remaining < 0.0 || remaining > maximum || !remaining.is_finite() {
            return Ok(false);
        }
        if commit {
            let candidate = self.kernel.exchange_capacitor_energy(id, delta, maximum)?;
            self.kernel = candidate;
            self.revision = revision;
            self.cached = None;
            self.localization = None;
            self.trial = TrialCursor::default();
            self.parameter_cached = None;
            self.topology_cached = None;
            self.subscription_cached = None;
            self.event_cached = None;
            self.external_cached = Some(request);
        }
        Ok(true)
    }

    /// Read the latest accepted request. A restored cursor cannot reissue world effects.
    pub fn observations(
        &self,
        revision: Revision,
    ) -> Result<em_protocol::contract::Observations, Diagnostic> {
        let Some((_, accepted)) = &self.cached else {
            return Err(rejected(
                "No publishable accepted request; advance after creation, edit or restore",
            ));
        };
        if revision != self.revision {
            return Err(rejected("Observation revision conflict"));
        }
        let state = self.accepted();
        let mut readings = if accepted.end == accepted.start {
            Vec::new()
        } else {
            if state.measurements.window_start != accepted.start {
                return Err(rejected(
                    "Observation window does not match accepted request",
                ));
            }
            state
                .measurements
                .readings(accepted.end, &state.operating_point.branches)?
        };
        for (((reading, branch), moments), point) in readings
            .iter_mut()
            .zip(self.kernel.branches.iter())
            .zip(&state.measurements.branches)
            .zip(&state.operating_point.branches)
        {
            if point.id != branch.id {
                return Err(rejected("Observation branch order mismatch"));
            }
            if matches!(
                branch.element,
                crate::model::element::Element::FieldShaft { .. }
                    | crate::model::element::Element::FieldAcShaft { .. }
            ) {
                reading.torque_newton_metres =
                    Some(moments.torque_seconds / (accepted.end - accepted.start));
            }
            if let crate::model::element::Element::AcShaft {
                omega, pole_pairs, ..
            } = branch.element
            {
                reading.torque_newton_metres =
                    Some(moments.torque_seconds / (accepted.end - accepted.start));
                if omega != 0.0 {
                    reading.frequency = Some((omega * pole_pairs / std::f64::consts::TAU).abs());
                }
            }
            if let crate::model::element::Element::ShaftBoundary {
                newton_metres_per_ampere: k,
                ..
            } = branch.element
            {
                let torque = k * reading.mean_current;
                if !torque.is_finite() {
                    return Err(rejected("Non-finite observed shaft torque"));
                }
                reading.torque_newton_metres = Some(torque);
            }
            if let Some((model, row)) = branch.element.thermal_node() {
                reading.temperature_kelvin = Some(model.ambient_kelvin + point.local_values[row]);
            }
            if let crate::model::element::Element::SineVoltageSource { peak, hertz, .. } =
                branch.element
                && peak > 0.0
                && hertz > 0.0
            {
                let cycles = hertz * (accepted.end - accepted.start);
                if cycles.is_finite() {
                    reading.frequency = Some(hertz);
                    reading.phase = Some(
                        (state.source_phases[&branch.id] - std::f64::consts::TAU * cycles.fract())
                            .rem_euclid(std::f64::consts::TAU),
                    );
                }
            }
        }
        if accepted.end > accepted.start {
            for channel in state
                .sampler
                .channels
                .iter()
                .filter(|c| c.channel.voltmeter())
            {
                let volts =
                    crate::observation::waveform::probe(&channel.channel, &state.operating_point)?;
                let rms = (channel.square_volt_seconds / (accepted.end - accepted.start)).sqrt();
                if !rms.is_finite() {
                    return Err(rejected("Non-finite differential RMS"));
                }
                readings.push(em_protocol::contract::Reading {
                    source: em_protocol::contract::ReadingSource::TerminalDifference,
                    branch: channel.channel.channel,
                    window_start: accepted.start,
                    window_end: accepted.end,
                    end_voltage: volts,
                    rms_voltage: rms,
                    peak_voltage: volts.abs().max(rms),
                    mean_voltage: 0.0,
                    end_current: 0.0,
                    mean_current: 0.0,
                    rms_current: 0.0,
                    peak_current: 0.0,
                    active_power: 0.0,
                    absorbed_energy: 0.0,
                    returned_energy: 0.0,
                    dissipated_energy: 0.0,
                    total_absorbed_energy: 0.0,
                    total_returned_energy: 0.0,
                    total_dissipated_energy: 0.0,
                    frequency: None,
                    phase: None,
                    temperature_kelvin: None,
                    torque_newton_metres: None,
                });
            }
        }
        Ok(em_protocol::contract::Observations {
            accepted: accepted.clone(),
            readings,
            events: self.pending_events.clone(),
            waveforms: if accepted.end == accepted.start {
                Vec::new()
            } else {
                state.sampler.waveforms()
            },
        })
    }

    pub fn subscribe_waveforms(
        &mut self,
        subscription: em_protocol::contract::WaveformSubscription,
    ) -> Result<(), Diagnostic> {
        if !self.pending_events.is_empty() {
            return Err(rejected("Protection event awaits world acknowledgement"));
        }
        if self.subscription_cached.as_ref() == Some(&subscription) {
            return Ok(());
        }
        let r = subscription.revision;
        if r.session != self.revision.session
            || r.topology != self.revision.topology
            || r.parameters != self.revision.parameters
            || r.sequence <= self.revision.sequence
        {
            return Err(rejected("Waveform subscription revision conflict"));
        }
        let mut valid = subscription.clone();
        valid.channels.retain(|c| {
            !c.voltmeter() || self.kernel.validate_probes(std::slice::from_ref(c)).is_ok()
        });
        self.kernel.validate_probes(&valid.channels)?;
        let candidate = crate::observation::waveform::Sampler::new(
            &valid,
            self.accepted().time_seconds,
            &self.accepted().operating_point,
        )?;
        for old in &self.accepted().sampler.channels {
            if subscription
                .channels
                .iter()
                .any(|channel| channel.channel == old.channel.channel)
            {
                return Err(rejected(
                    "Rebinding a waveform subscription requires fresh channel identities",
                ));
            }
        }
        self.kernel.accepted.sampler = candidate;
        self.kernel.harmonic = Default::default();
        self.kernel.qualification = Default::default();
        self.event_cached = None;
        self.revision = r;
        self.cached = None;
        self.localization = None;
        self.trial = TrialCursor::default();
        self.parameter_cached = None;
        self.topology_cached = None;
        self.subscription_cached = Some(subscription);
        Ok(())
    }

    /// Parameter edits share the advance sequence and commit atomically at the accepted boundary.
    pub fn set_parameters(
        &mut self,
        revision: Revision,
        accepted_time: f64,
        changes: Vec<(em_protocol::contract::Id, crate::model::element::Element)>,
    ) -> Result<(), Diagnostic> {
        if !self.pending_events.is_empty() {
            return Err(rejected("Protection event awaits world acknowledgement"));
        }
        if let Some((cached_revision, cached_time, cached_changes)) = &self.parameter_cached
            && *cached_revision == revision
            && *cached_time == accepted_time
            && *cached_changes == changes
        {
            return Ok(());
        }
        if revision.session != self.revision.session
            || revision.topology != self.revision.topology
            || Some(revision.parameters) != self.revision.parameters.checked_add(1)
            || revision.sequence <= self.revision.sequence
            || accepted_time != self.accepted().time_seconds
        {
            return Err(rejected(
                "Parameter transaction revision, sequence or time conflict",
            ));
        }
        let candidate = self.kernel.with_parameters(&changes)?;
        self.kernel = candidate;
        self.event_cached = None;
        self.revision = revision;
        self.cached = None;
        self.localization = None;
        self.trial = TrialCursor::default();
        self.reset_step_after_edit();
        self.parameter_cached = Some((revision, accepted_time, changes));
        self.topology_cached = None;
        self.subscription_cached = None;
        Ok(())
    }

    /// Migrate retained branches by stable identity and replace the accepted topology atomically.
    pub fn apply_topology(
        &mut self,
        revision: Revision,
        accepted_time: f64,
        branches: Vec<crate::solver::dc::DcBranch>,
    ) -> Result<(), Diagnostic> {
        self.apply_topology_with_disposition(revision, accepted_time, branches, false)
    }

    /// Book remaining stored energy as exported when its branch is removed.
    pub fn apply_topology_with_disposition(
        &mut self,
        revision: Revision,
        accepted_time: f64,
        branches: Vec<crate::solver::dc::DcBranch>,
        export_removed_energy: bool,
    ) -> Result<(), Diagnostic> {
        self.apply_boundary_edit(
            revision,
            accepted_time,
            branches,
            export_removed_energy,
            false,
        )
    }
    /// Commit topology and SI parameter changes in one boundary transaction.
    pub fn apply_boundary(
        &mut self,
        revision: Revision,
        accepted_time: f64,
        branches: Vec<crate::solver::dc::DcBranch>,
        export_removed_energy: bool,
    ) -> Result<(), Diagnostic> {
        self.apply_boundary_edit(
            revision,
            accepted_time,
            branches,
            export_removed_energy,
            true,
        )
    }
    fn apply_boundary_edit(
        &mut self,
        revision: Revision,
        accepted_time: f64,
        branches: Vec<crate::solver::dc::DcBranch>,
        export_removed_energy: bool,
        parameter_edit: bool,
    ) -> Result<(), Diagnostic> {
        if !self.pending_events.is_empty() {
            return Err(rejected("Protection event awaits world acknowledgement"));
        }
        if let Some((
            cached_revision,
            cached_time,
            cached_branches,
            cached_export,
            cached_parameters,
        )) = &self.topology_cached
            && *cached_revision == revision
            && *cached_time == accepted_time
            && *cached_branches == branches
            && *cached_export == export_removed_energy
            && *cached_parameters == parameter_edit
        {
            return Ok(());
        }
        if revision.session != self.revision.session
            || Some(revision.topology) != self.revision.topology.checked_add(1)
            || Some(revision.parameters)
                != self
                    .revision
                    .parameters
                    .checked_add(u64::from(parameter_edit))
            || revision.sequence <= self.revision.sequence
            || accepted_time != self.accepted().time_seconds
        {
            return Err(rejected(
                "Topology transaction revision, sequence or time conflict",
            ));
        }
        // Submit parameter changes on retained branches through the parameter transaction.
        if !parameter_edit
            && branches.iter().any(|b| {
                self.kernel
                    .branches
                    .iter()
                    .any(|old| old.id == b.id && old.element != b.element)
            })
        {
            return Err(rejected(
                "Topology transaction cannot edit retained parameters",
            ));
        }
        let candidate = self.kernel.rebuild_boundary(
            branches.clone(),
            parameter_edit,
            export_removed_energy,
        )?;
        self.kernel = candidate;
        self.event_cached = None;
        self.revision = revision;
        self.cached = None;
        self.localization = None;
        self.trial = TrialCursor::default();
        self.parameter_cached = None;
        self.reset_step_after_edit();
        self.topology_cached = Some((
            revision,
            accepted_time,
            branches,
            export_removed_energy,
            parameter_edit,
        ));
        self.subscription_cached = None;
        Ok(())
    }

    /// Evaluate frequency response at DC bias while preserving transient state.
    pub fn analyze_ac(
        &self,
        hertz: f64,
        excitations: &[(em_protocol::contract::Id, crate::solver::ac::Phasor)],
    ) -> Result<crate::solver::ac::FrequencyResponse, Diagnostic> {
        crate::solver::ac::solve(&self.kernel.branches, hertz, excitations)
    }

    /// Replay the cached result for the latest request and reject expired sequences. Budget
    /// exhaustion can suspend a candidate, while cancellation discards it. Both retain the accepted
    /// prefix.
    pub fn advance(
        &mut self,
        request: Advance,
        cancelled: &AtomicBool,
    ) -> Result<Accepted, Diagnostic> {
        self.advance_request(request, cancelled, false, false)
    }

    /// Resolve electrical transients within a world tick and continue on the changed circuit after
    /// protection is acknowledged.
    pub fn advance_tick(
        &mut self,
        request: Advance,
        cancelled: &AtomicBool,
    ) -> Result<Accepted, Diagnostic> {
        self.advance_request(request, cancelled, true, false)
    }

    fn advance_request(
        &mut self,
        request: Advance,
        cancelled: &AtomicBool,
        world_tick: bool,
        preserve_window: bool,
    ) -> Result<Accepted, Diagnostic> {
        let mut trial = std::mem::take(&mut self.trial);
        let result =
            self.advance_with_trial(request, cancelled, &mut trial, world_tick, preserve_window);
        if cancelled.load(Ordering::Acquire) {
            trial = TrialCursor::default();
            self.localization = None;
        } else if result.as_ref().is_ok_and(|r| {
            r.diagnostic.status != Status::Partial || !self.pending_events.is_empty()
        }) {
            trial = TrialCursor::default();
        }
        self.trial = trial;
        result
    }

    pub fn tick_candidate(&self, start: f64) -> Result<Self, Diagnostic> {
        use crate::model::element::Element;
        if !self.pending_events.is_empty() {
            return Err(rejected("World effect acknowledgement pending"));
        }
        let mut kernel = self.kernel.clone();
        let old = kernel.accepted.time_seconds;
        // Skipping an interval freezes storage, advances prescribed source clocks and restarts
        // observation windows. No work accrues across the gap.
        if (old - start).abs() > 1e-9 {
            kernel.harmonic = Default::default();
            kernel.qualification = Default::default();
            let mut seen = std::collections::HashSet::new();
            let mut excitation_changed = false;
            for branch in kernel.branches.iter() {
                if let Some((hz, _)) = branch.element.source_clock()
                    && seen.insert(branch.clock_id())
                    && let Some(phase) = kernel.accepted.source_phases.get_mut(&branch.clock_id())
                {
                    let previous = *phase;
                    *phase = (*phase + std::f64::consts::TAU * ((start - old) * hz).fract())
                        .rem_euclid(std::f64::consts::TAU);
                    excitation_changed |= previous != *phase
                        && matches!(
                            branch.element,
                            Element::AcShaft { .. }
                                | Element::FieldAcShaft { .. }
                                | Element::SineVoltageSource { .. }
                        );
                }
            }
            if excitation_changed {
                // Storage is frozen across the gap, but the advanced clocks prescribe
                // a new algebraic operating point at the start of the candidate.
                kernel.accepted.time_seconds = start;
                kernel = kernel.rebuild_boundary(kernel.branches.as_ref().clone(), false, false)?;
            }
            for moments in &mut kernel.accepted.measurements.branches {
                moments.periodicity = Default::default();
            }
            if !kernel.accepted.sampler.channels.is_empty() {
                kernel.accepted.sampler.origin = start;
                kernel.accepted.sampler.next_index = 1;
                kernel.accepted.sampler.reset_output();
            }
        }
        for channel in &mut kernel.accepted.sampler.channels {
            channel.square_volt_seconds = 0.0;
        }
        kernel.accepted.time_seconds = start;
        kernel.accepted.measurements.reset_window(start);
        let mut candidate = Self::from_kernel(self.revision, kernel, self.max_step_seconds)?;
        candidate.meters.clone_from(&self.meters);
        candidate.next_event = self.next_event;
        candidate.accuracy = self.accuracy;
        candidate.suggested_step = self.suggested_step;
        Ok(candidate)
    }

    fn advance_with_trial(
        &mut self,
        request: Advance,
        cancelled: &AtomicBool,
        cursor: &mut TrialCursor,
        world_tick: bool,
        preserve_window: bool,
    ) -> Result<Accepted, Diagnostic> {
        request.validate()?;
        if request.revision.session != self.revision.session
            || request.revision.topology != self.revision.topology
            || request.revision.parameters != self.revision.parameters
        {
            return Err(rejected("Session/topology/parameter revision conflict"));
        }
        if let Some((previous, result)) = &self.cached
            && request.revision.sequence == previous.revision.sequence
        {
            if request.accepted_start == previous.accepted_start
                && request.requested_end == previous.requested_end
                && request.max_steps == previous.max_steps
                && request.budget_nanos == previous.budget_nanos
            {
                return Ok(result.clone());
            }
            return Err(rejected("Sequence reused with different request contents"));
        }
        if request.revision.sequence <= self.revision.sequence {
            return Err(rejected("Expired or out-of-order request sequence"));
        }
        if request.accepted_start != self.accepted().time_seconds {
            return Err(rejected(
                "Requested start differs from accepted physical time",
            ));
        }
        if self
            .interval
            .as_ref()
            .is_some_and(|input| request.requested_end > input.end)
        {
            return Err(rejected("Advance exceeds supplied input interval"));
        }
        if self.pending_events.is_empty() {
            let triggered = protection::triggered(&self.kernel, self.accepted());
            if !triggered.is_empty() {
                self.register_events(&triggered)?;
            }
        }
        let _trace = crate::solver::progress::begin(request);
        if let Some(plans) = self.kernel.plans.get() {
            plans.report(self.kernel.layout.size);
        }
        let start = Instant::now();
        let unlimited = request.is_unlimited();
        let budget = (!unlimited).then(|| Duration::from_nanos(request.budget_nanos));
        let out_of_time = || budget.is_some_and(|budget| start.elapsed() >= budget);
        let out_of_steps = |steps| !unlimited && steps >= request.max_steps;
        let game_window = (world_tick && self.accuracy.is_some_and(Accuracy::gameplay))
            .then_some(request.requested_end);
        if cursor.window_end != game_window {
            *cursor = TrialCursor {
                window_end: game_window,
                ..Default::default()
            };
            self.localization = None;
            self.reduced_anchor = None;
        }
        crate::solver::progress::restore_errors(std::mem::take(&mut cursor.errors));
        let mut continuation = cursor.pending.as_ref().map(|p| (p.0, p.1, p.2));
        let reduced_anchor = self.reduced_anchor.take();
        let mut advancing = if preserve_window {
            self.kernel.clone()
        } else {
            self.kernel.trial_seed(None)
        };
        if world_tick
            && self.accuracy.is_some_and(Accuracy::gameplay)
            && advancing.accepted.integration_budget.end_seconds != request.requested_end
        {
            advancing.accepted.integration_budget =
                crate::state::WindowBudget::new(request.requested_end);
        }
        if cursor.carrier_declined {
            advancing.solve_budget = Default::default();
        }
        let mut steps = 0_u32;
        let mut work = em_protocol::contract::AdvanceWork::default();
        let mut diagnostic = Diagnostic {
            status: Status::Ready,
            reason: "Requested interval accepted".into(),
        };
        let mut allow_exact_interval = reduced_anchor != Some(request.accepted_start);
        'advance: while advancing.accepted().time_seconds < request.requested_end {
            if !self.pending_events.is_empty() {
                diagnostic = Diagnostic {
                    status: Status::Partial,
                    reason: "Protection event awaits world acknowledgement".into(),
                };
                break;
            }
            let reason = if cancelled.load(Ordering::Acquire) {
                Some("Cancelled")
            } else if out_of_steps(steps) {
                Some("Step budget exhausted")
            } else if out_of_time() {
                Some("Cooperative time budget exhausted")
            } else {
                None
            };
            if let Some(reason) = reason {
                diagnostic = Diagnostic {
                    status: Status::Partial,
                    reason: reason.into(),
                };
                break;
            }
            if world_tick && self.accuracy.is_some_and(Accuracy::gameplay) {
                let ports = !cursor.port_declined && advancing.port_window_ready();
                advancing.prepare_cycle_history(ports);
            }
            let exact_interval = !cursor.policy.backward_euler()
                && allow_exact_interval
                && self.accuracy.is_some()
                && (advancing.constant_electrical()
                    || advancing.exact_relaxation_plan()
                    || advancing.sampled_broadcast()
                    || world_tick
                        && self.accuracy.is_some_and(Accuracy::gameplay)
                        && ((!cursor.port_declined && advancing.port_window_ready())
                            || advancing.electrically_idle()
                            || advancing.dc_equilibrium()
                            || advancing.multirate_ready()
                            || advancing.cycle_ready())
                    || world_tick
                        && self.accuracy.is_some_and(Accuracy::gameplay)
                        && advancing.envelope_frequency().is_some_and(|hz| {
                            (request.requested_end - advancing.accepted().time_seconds) * hz >= 4.0
                        }));
            let h = if advancing.has_radio() && !exact_interval {
                self.suggested_step
                    .min(self.max_step_seconds)
                    .min(1.0 / 16000.0)
                    .min(advancing.source_step_limit())
            } else if exact_interval {
                f64::INFINITY
            } else if !cursor.policy.backward_euler()
                && allow_exact_interval
                && self.accuracy.is_some_and(Accuracy::gameplay)
                && advancing.harmonic_ready()
                && (world_tick || advancing.accepted().sampler.channels.is_empty())
            {
                self.max_step_seconds.min(0.05)
            } else {
                self.suggested_step
                    .min(self.max_step_seconds)
                    .min(advancing.source_step_limit())
                    // Adaptive trials compare all four filter stages. Fixed-step sessions must
                    // also resolve the input between output samples.
                    .min(if self.accuracy.is_some() {
                        f64::INFINITY
                    } else {
                        advancing.accepted().sampler.step_limit()
                    })
            };
            advancing
                .accepted
                .sampler
                .align_boundary(request.requested_end);
            let dense_samples = !cursor.policy.backward_euler()
                && world_tick
                && self.accuracy.is_some_and(Accuracy::gameplay)
                && advancing.supports_game_stage()
                && h > self.accuracy.unwrap().minimum_step
                && !advancing.has_radio();
            let boundary = if exact_interval || dense_samples {
                request.requested_end
            } else if advancing.has_radio() {
                request
                    .requested_end
                    .min(advancing.accepted().sampler.next_time())
                    .min(advancing.next_audio_boundary())
            } else {
                request
                    .requested_end
                    .min(advancing.accepted().sampler.next_time())
            };
            let boundary =
                if exact_interval && !cursor.port_declined && advancing.port_window_ready() {
                    boundary
                } else {
                    advancing.cycle_boundary(boundary)
                };
            let anchor = advancing.accepted().time_seconds;
            let restart_end = cursor.restart_end.take();
            let mut end = restart_end.unwrap_or(anchor + h).min(boundary);
            if restart_end.is_none()
                && continuation.is_none()
                && self.localization.is_none()
                && !exact_interval
                && !cursor.policy.backward_euler()
                && world_tick
                && let Some(accuracy) = self.accuracy.filter(|a| a.gameplay())
                && !crate::solver::transient::reference_replay()
            {
                let limit = advancing.choke_step_limit(end - anchor, accuracy);
                end = end.min(anchor + limit);
            }
            if end == anchor
                && h > 0.0
                && boundary > anchor
                && (world_tick || advancing.game_interval)
                && self.accuracy.is_some_and(Accuracy::gameplay)
                && anchor.next_up() - anchor <= self.max_step_seconds
            {
                end = anchor.next_up();
            }
            // Bisect the remainder early enough to leave a tail the estimator can split, with both
            // trials inside input and sampling boundaries.
            if end < boundary && boundary - end <= 4.0 * f64::EPSILON * boundary.abs() {
                let middle = anchor + (boundary - anchor) * 0.5;
                if middle > anchor && middle < end {
                    end = middle;
                }
            }
            let mut purpose = TrialPurpose::Advance;
            if restart_end.is_none()
                && continuation.is_none()
                && world_tick
                && self.localization.is_none()
                && cursor.ringing_fallback_until.is_none_or(|t| anchor >= t)
                && let Some(right) = crate::solver::transient::ringing::macro_end(anchor, boundary)
                && self.accuracy.is_some_and(Accuracy::gameplay)
            {
                end = right;
                purpose = TrialPurpose::Ringing;
            }
            if let Some((trial_anchor, trial_end, pending_purpose)) = continuation.take()
                && trial_anchor == anchor
                && trial_end <= boundary
            {
                end = trial_end;
                if pending_purpose == TrialPurpose::Ringing {
                    purpose = pending_purpose;
                }
            }
            let saved = self.localization.take().filter(|bracket| {
                bracket.anchor == anchor && bracket.high.time_seconds <= request.requested_end
            });
            let (candidate, bracket) = if let Some(saved) = saved {
                // Resume localization using the previously solved upper candidate.
                work.attempted_steps = work.attempted_steps.saturating_add(1);
                (None, Some(saved))
            } else {
                if !end.is_finite() || end <= anchor {
                    diagnostic = Diagnostic {
                        status: Status::Rejected,
                        reason: "Step end cannot advance at floating-point resolution".into(),
                    };
                    break;
                }
                let limit = if end == boundary {
                    if boundary == advancing.accepted().sampler.next_time() {
                        2
                    } else {
                        4
                    }
                } else if h == self.max_step_seconds {
                    1
                } else if h == self.suggested_step {
                    0
                } else {
                    3
                };
                crate::solver::progress::step_limit(limit);
                crate::solver::progress::trial(anchor, end, work);
                let fallback_start = cursor
                    .ringing_fallback_until
                    .filter(|&t| anchor < t)
                    .map(|_| Instant::now());
                let trial = cursor.poll(
                    &advancing,
                    None,
                    end,
                    self.accuracy,
                    purpose,
                    world_tick,
                    start,
                    budget,
                    cancelled,
                );
                steps = steps.saturating_add(1);
                work.attempted_steps = work.attempted_steps.saturating_add(1);
                if let Some(timer) = fallback_start {
                    crate::solver::transient::ringing::fallback_time(anchor, timer.elapsed());
                }
                if world_tick
                    && purpose == TrialPurpose::Advance
                    && !cursor.port_declined
                    && advancing.port_window_ready()
                    && let Poll::Ready(Err(err)) = &trial
                    && err.retryable()
                {
                    if crate::solver::experiment::options().diagnostics {
                        eprintln!("port window fallback: {}", err.diagnostic().reason);
                    }
                    cursor.port_declined = true;
                    work.rejected_steps = work.rejected_steps.saturating_add(1);
                    allow_exact_interval = false;
                    continue;
                }
                // Discard the entire speculative envelope, including its phase
                // history. Retry from the same anchor on the detailed radio grid.
                if exact_interval
                    && advancing.trying_wired_carrier()
                    && let Poll::Ready(Err(error)) = &trial
                    && error.retryable()
                {
                    cursor.carrier_declined = true;
                    cursor.policy = GameStepPolicy::Radau;
                    advancing.solve_budget = Default::default();
                    work.rejected_steps = work.rejected_steps.saturating_add(1);
                    continue;
                }
                if purpose == TrialPurpose::Ringing
                    && let Poll::Ready(Err(error)) = &trial
                    && error.retryable()
                {
                    cursor.ringing_fallback_until = Some(end);
                    work.rejected_steps = work.rejected_steps.saturating_add(1);
                    continue;
                }
                if game_window.is_some()
                    && let Poll::Ready(result) = &trial
                    && let Some(retry_end) = cursor.policy.retry_end(anchor, end, result.as_ref())
                {
                    work.rejected_steps = work.rejected_steps.saturating_add(1);
                    cursor.restart_end = Some(retry_end);
                    self.suggested_step = retry_end - anchor;
                    allow_exact_interval = false;
                    continue;
                }
                let trial = match trial {
                    Poll::Pending => {
                        diagnostic =
                            cooperative_pause(cancelled, "Cooperative time budget exhausted");
                        break;
                    }
                    Poll::Ready(Ok(trial)) => trial,
                    Poll::Ready(Err(error)) => {
                        advancing.discard_cycle();
                        let retryable = error.retryable();
                        let reason = error.diagnostic().reason.clone();
                        crate::solver::progress::failure(&reason);
                        work.rejected_steps = work.rejected_steps.saturating_add(1);
                        if let Some(accuracy) = self.accuracy
                            && retryable
                            && let Some(next) = reduced_step(
                                anchor,
                                end,
                                (end - anchor) * 0.5,
                                accuracy.minimum_step,
                            )
                        {
                            allow_exact_interval = false;
                            self.suggested_step = next;
                            continue;
                        }
                        diagnostic = Diagnostic {
                            status: Status::Rejected,
                            reason,
                        };
                        break;
                    }
                };
                if cancelled.load(Ordering::Acquire) {
                    diagnostic = cooperative_pause(cancelled, "Cooperative time budget exhausted");
                    break;
                }
                if let Some(accuracy) = self.accuracy {
                    if trial.end.time_seconds < end
                        && !cursor.port_declined
                        && advancing.port_window_ready()
                        && world_tick
                        && accuracy.gameplay()
                    {
                        cursor.port_declined = true;
                        if cursor.port_resumes < 2 {
                            cursor.port_edge = Some(trial.end.time_seconds);
                        }
                        allow_exact_interval = false;
                        end = trial.end.time_seconds;
                    }
                    let actual_step = end - anchor;
                    // The next shaft interval starts with the usual full/half estimator. When
                    // only four quarters passed, apply the controller's safety factor before
                    // trying that estimator again. The accepted error still belongs to the finer path.
                    let factor = if advancing.game_interval
                        && trial.recovered_with_quarters
                        && trial.error <= 1.0
                    {
                        0.9
                    } else if trial.error == 0.0 {
                        2.0
                    } else {
                        (0.9 / trial.error.sqrt()).clamp(0.2, 2.0)
                    };
                    let proposed = (actual_step * factor).min(self.max_step_seconds);
                    // Binary intervals have exactly repeatable stage coefficients even at
                    // large world times. The sampler and event bracket still clip the end.
                    let next = if world_tick
                        && accuracy.gameplay()
                        && !advancing.has_radio()
                        && proposed < self.max_step_seconds
                    {
                        let grid = advancing.grid_step(proposed);
                        advancing.bridge_step_limit(&trial, actual_step, grid, accuracy)
                    } else {
                        proposed
                    }
                    .max(accuracy.minimum_step);
                    if trial.error > 1.0 {
                        crate::solver::progress::failure("Adaptive error exceeds tolerance");
                        work.rejected_steps = work.rejected_steps.saturating_add(1);
                        let Some(next) = reduced_step(anchor, end, next, accuracy.minimum_step)
                        else {
                            diagnostic = Diagnostic {
                                status: Status::Rejected,
                                reason: crate::solver::progress::accuracy_failure(
                                    "Accuracy cannot be met at minimum step or floating-point time resolution",
                                    &advancing.branches,
                                ),
                            };
                            break;
                        };
                        allow_exact_interval = false;
                        self.suggested_step = next;
                        continue;
                    }
                    self.suggested_step = next;
                }
                match ProtectionBracket::first(&advancing, None, trial) {
                    Ok(Ok(bracket)) => (None, Some(bracket)),
                    Ok(Err(candidate)) => (Some(candidate), None),
                    Err(error) => {
                        diagnostic = error;
                        work.rejected_steps = work.rejected_steps.saturating_add(1);
                        break;
                    }
                }
            };
            if let Some(mut crossing) = bracket {
                loop {
                    let high = crossing.high.time_seconds;
                    // The allowed event-time error is local to this window. A large
                    // world clock only limits the spacing of representable endpoints.
                    let tolerance = 1e-10_f64.max(high - high.next_down());
                    let committing = high - crossing.low <= tolerance;
                    if out_of_steps(steps) || cancelled.load(Ordering::Acquire) || out_of_time() {
                        self.localization = Some(crossing);
                        diagnostic = cooperative_pause(
                            cancelled,
                            "Protection localization suspended at cooperative boundary",
                        );
                        break 'advance;
                    }
                    let midpoint = crossing.low + (high - crossing.low) * 0.5;
                    let seed = crossing.seed.as_ref().unwrap_or(advancing.accepted());
                    static BISECTION: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                    let reference = *BISECTION.get_or_init(|| {
                        std::env::var("EM_PROTECTION_SEARCH").as_deref() == Ok("bisection")
                    });
                    let seed_time = seed.time_seconds;
                    let probe = !reference
                        && !committing
                        && self.accuracy.is_some()
                        && !crossing.bisect
                        && crossing.validation_time.is_none();
                    let interior = |t: f64| {
                        if high - crossing.low <= 4.0 * tolerance {
                            midpoint
                        } else {
                            t.clamp(crossing.low + tolerance, high - tolerance)
                        }
                    };
                    let middle = if committing {
                        high
                    } else if probe {
                        interior(
                            crossing
                                .estimate(&advancing, seed, &crossing.high)
                                .unwrap_or(midpoint),
                        )
                    } else {
                        crossing.validation_time.unwrap_or(midpoint)
                    };
                    let middle = if cursor.policy.backward_euler() {
                        middle.min(seed.sampler.next_time())
                    } else {
                        middle
                    };
                    let committing = committing && middle == high;
                    if !committing && (middle <= crossing.low || middle >= high) {
                        diagnostic = Diagnostic {
                            status: Status::Rejected,
                            reason:
                                "Protection bracket cannot be bisected at floating-point resolution"
                                    .into(),
                        };
                        break 'advance;
                    }
                    crate::solver::progress::trial(anchor, middle, work);
                    let timing = crate::solver::progress::localization_start();
                    let purpose = if probe {
                        TrialPurpose::ProtectionProbe
                    } else {
                        TrialPurpose::ProtectionValidation
                    };
                    let trial = cursor.poll(
                        &advancing,
                        crossing.seed.as_ref(),
                        middle,
                        self.accuracy,
                        purpose,
                        world_tick,
                        start,
                        budget,
                        cancelled,
                    );
                    crate::solver::progress::localization_end(
                        timing,
                        probe,
                        committing,
                        trial.is_ready(),
                        matches!(&trial, Poll::Ready(Err(_)))
                            || matches!(&trial, Poll::Ready(Ok(t)) if t.error > 1.0),
                    );
                    steps = steps.saturating_add(1);
                    let trial = match trial {
                        Poll::Pending => {
                            self.localization = Some(crossing);
                            diagnostic = cooperative_pause(
                                cancelled,
                                "Protection localization suspended at cooperative boundary",
                            );
                            break 'advance;
                        }
                        Poll::Ready(trial) => {
                            work.localization_trials = work.localization_trials.saturating_add(1);
                            trial
                        }
                    };
                    if probe {
                        if let Ok(approximation) = &trial
                            && approximation.error <= 1.0
                        {
                            let point = &approximation.end;
                            let prediction = if protection::triggered(&advancing, point).is_empty()
                            {
                                crossing.estimate(&advancing, point, &crossing.high)
                            } else {
                                crossing.estimate(&advancing, seed, point)
                            };
                            crossing.validation_time = Some(interior(prediction.unwrap_or(middle)));
                            continue;
                        }
                        if trial.as_ref().is_ok_and(|trial| trial.error > 1.0)
                            || trial.as_ref().is_err_and(|error| error.retryable())
                        {
                            // An inconclusive estimate leaves the verified endpoints in place.
                            crossing.bisect = true;
                            continue;
                        }
                    }
                    if game_window.is_some()
                        && !probe
                        && let Some(retry_end) =
                            cursor.policy.retry_end(seed_time, middle, trial.as_ref())
                    {
                        work.rejected_steps = work.rejected_steps.saturating_add(1);
                        crossing.validation_time =
                            Some(if retry_end < high { retry_end } else { middle });
                        continue;
                    }
                    let failure = match &trial {
                        Err(error) => Some((error.diagnostic().reason.clone(), error.retryable())),
                        Ok(trial) if !trial.error.is_finite() || trial.error > 1.0 => {
                            Some(("Protection localization accuracy failed".into(), true))
                        }
                        _ => None,
                    };
                    if let Some((reason, retryable)) = failure {
                        crate::solver::progress::failure(&reason);
                        work.rejected_steps = work.rejected_steps.saturating_add(1);
                        if retryable
                            && let Some(accuracy) = self.accuracy
                            && let Some(next) = reduced_step(
                                seed_time,
                                middle,
                                (middle - seed_time) * 0.5,
                                accuracy.minimum_step,
                            )
                        {
                            self.suggested_step = next;
                            allow_exact_interval = false;
                            continue 'advance;
                        }
                        diagnostic = Diagnostic {
                            status: Status::Rejected,
                            reason,
                        };
                        break 'advance;
                    }
                    let old_width = high - crossing.low;
                    crossing.validation_time = None;
                    let trial = trial.expect("successful localization trial");
                    match ProtectionBracket::first(&advancing, crossing.seed.as_ref(), trial) {
                        Ok(Ok(mut localized)) => {
                            if crossing.low < localized.high.time_seconds {
                                localized.low = localized.low.max(crossing.low);
                            }
                            let verified = committing && localized.high.time_seconds == high;
                            crossing = localized;
                            if verified {
                                break;
                            }
                        }
                        Ok(Err(_)) if committing => {
                            // If the refined trajectory disagrees with the stored upper point,
                            // reintegrate a shorter window from accepted state.
                            work.rejected_steps = work.rejected_steps.saturating_add(1);
                            let minimum = self.accuracy.map_or(0.0, |a| a.minimum_step);
                            if let Some(next) =
                                reduced_step(seed_time, middle, (middle - seed_time) * 0.5, minimum)
                            {
                                self.suggested_step = next;
                                allow_exact_interval = false;
                                continue 'advance;
                            }
                            diagnostic = Diagnostic {
                                status: Status::Rejected,
                                reason: "Cannot verify protection crossing at minimum step".into(),
                            };
                            break 'advance;
                        }
                        Ok(Err(prefix)) => {
                            crossing.low = prefix.time_seconds;
                            crossing.seed = Some(prefix);
                        }
                        Err(error) => {
                            diagnostic = error;
                            work.rejected_steps = work.rejected_steps.saturating_add(1);
                            break 'advance;
                        }
                    }
                    crossing.bisect = crossing.high.time_seconds - crossing.low > old_width * 0.75;
                }
                if cancelled.load(Ordering::Acquire) {
                    diagnostic = cooperative_pause(cancelled, "Protection localization suspended");
                    break;
                }
                let ProtectionBracket {
                    mut high, triggers, ..
                } = crossing;
                if crate::solver::progress::tracing_trial_limits() {
                    for &i in &triggers {
                        let branch = &advancing.branches[i];
                        let high_margin =
                            advancing.protection_margin(i, &high.operating_point.branches[i]);
                        eprintln!(
                            "verified_protection branch={:?} direction=armed_to_triggered anchor_s={anchor:.17e} bracket_offset_s=[{:.17e},{:.17e}] margin={high_margin:?}",
                            branch.id.0,
                            crossing.low - anchor,
                            high.time_seconds - anchor
                        );
                    }
                }
                if self.next_event.checked_add(triggers.len() as u64).is_none() {
                    diagnostic = Diagnostic {
                        status: Status::Rejected,
                        reason: "Protection event identity exhausted".into(),
                    };
                    break;
                }
                if let Err(error) = high
                    .measurements
                    .prepend_window(&advancing.accepted().measurements)
                {
                    diagnostic = error;
                    work.rejected_steps = work.rejected_steps.saturating_add(1);
                    break;
                }
                work.accepted_steps = work.accepted_steps.saturating_add(1);
                high.integration_budget = Default::default();
                crate::solver::replay_profile::accepted(
                    high.time_seconds - advancing.accepted().time_seconds,
                );
                advancing.commit_owned_candidate(high);
                self.kernel = advancing.clone();
                self.register_events(&triggers)?;
                diagnostic = Diagnostic {
                    status: Status::Partial,
                    reason: "Protection threshold reached; world acknowledgement required".into(),
                };
                break;
            }
            let mut candidate = candidate.expect("uninterrupted candidate");
            if world_tick && self.accuracy.is_some_and(Accuracy::gameplay) {
                advancing.record_cycle_step(&candidate);
            }
            if let Err(error) = candidate
                .measurements
                .prepend_window(&advancing.accepted().measurements)
            {
                diagnostic = error;
                work.rejected_steps = work.rejected_steps.saturating_add(1);
                break;
            }
            work.accepted_steps = work.accepted_steps.saturating_add(1);
            if candidate.time_seconds >= request.requested_end {
                candidate.integration_budget = Default::default();
            }
            crate::solver::replay_profile::accepted(
                candidate.time_seconds - advancing.accepted().time_seconds,
            );
            if cursor
                .port_edge
                .is_some_and(|edge| candidate.time_seconds > edge)
                && self.localization.is_none()
                && !cursor.policy.backward_euler()
            {
                cursor.port_edge = None;
                cursor.port_resumes += 1;
                cursor.port_declined = false;
            }
            advancing.commit_owned_candidate(candidate);
            crate::solver::transient::choke_mode::accepted(&advancing);
            crate::solver::transient::ringing::accepted(&advancing);
            allow_exact_interval = true;
        }
        self.reduced_anchor = (!allow_exact_interval && diagnostic.status == Status::Partial)
            .then_some(advancing.accepted().time_seconds);
        if advancing.accepted().time_seconds > request.accepted_start {
            advancing.record_opening_pulses();
            self.kernel = advancing;
        }
        if unlimited {
            // Bound telemetry counts to the range of Java's signed integers.
            let limit = i32::MAX as u32;
            work.attempted_steps = work.attempted_steps.min(limit);
            work.accepted_steps = work.accepted_steps.min(work.attempted_steps);
            work.rejected_steps = work
                .rejected_steps
                .min(work.attempted_steps - work.accepted_steps);
            work.localization_trials = work.localization_trials.min(limit);
        }
        work.discarded_steps = work
            .attempted_steps
            .saturating_sub(work.accepted_steps)
            .saturating_sub(work.rejected_steps);
        cursor.errors = crate::solver::progress::errors();
        crate::solver::progress::complete(self.accepted().time_seconds, work, &diagnostic);
        let result = Accepted {
            revision: request.revision,
            start: request.accepted_start,
            end: self.accepted().time_seconds,
            requested_end: request.requested_end,
            diagnostic,
            work,
        };
        self.event_cached = None;
        self.revision = request.revision;
        self.parameter_cached = None;
        self.topology_cached = None;
        self.subscription_cached = None;
        self.cached = Some((request, result.clone()));
        Ok(result)
    }
}
