//! Select a whole-window model only inside a gameplay advance. Reference
//! replays and independent protection probes keep their original equations.
use super::game::OperatingMode;
use super::*;
use crate::solver::SolveError;
use std::{future::Future, pin::Pin};

pub(crate) type TrialFuture = Pin<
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

/// Structural qualifications live with the symbolic layout. The numeric
/// source, history, observation bindings and boundary state are checked per trial.
pub(crate) struct RegionPlan {
    pub(crate) protection_branches: Vec<usize>,
    ports: bool,
    clock: bool,
    switching: bool,
    discontinuous: bool,
    pub(super) power_grid: bool,
    pub(super) excitation_feedback: bool,
    pub(super) piecewise_linear: bool,
    pub(super) independent: bool,
    pub(super) independent_game: bool,
}

impl RegionPlan {
    pub(crate) fn compile(branches: &[DcBranch]) -> Self {
        use Element::*;
        let mut plan = Self {
            protection_branches: Vec::new(),
            ports: true,
            clock: false,
            switching: false,
            discontinuous: false,
            power_grid: true,
            excitation_feedback: false,
            piecewise_linear: true,
            independent: true,
            independent_game: true,
        };
        let mut needs_ports = false;
        for (i, b) in branches.iter().enumerate() {
            if matches!(b.element, Relay { .. }) || b.element.thermal_node().is_some() {
                plan.protection_branches.push(i);
            }
            // Independent game units have their own protection clock. Mechanical
            // feedback and spatial paths still require joint stages.
            let linear_unit = matches!(
                b.element,
                Resistor { .. }
                    | DcVoltageSource { .. }
                    | Capacitor { .. }
                    | Inductor { .. }
                    | Windings(_)
                    | SineVoltageSource { .. }
                    | Diode { .. }
            );
            plan.independent &= linear_unit;
            let game_unit = linear_unit
                || matches!(
                    b.element,
                    Meter { .. }
                        | ThermalResistor(_)
                        | TappedWire(_)
                        | Rectifier(_)
                        | Insulation(_)
                        | IdealTransformer { .. }
                        | Mixer { .. }
                        | ControlledGain { .. }
                        | AntennaPair { .. }
                );
            plan.independent_game &= game_unit;
            plan.ports &= match b.element {
                TappedWire(_) => b.element.fixed_resistance_thermal_row().is_some(),
                _ => {
                    game_unit
                        || matches!(
                            b.element,
                            AcShaft { .. }
                                | FieldAcShaft { .. }
                                | ShaftBoundary { .. }
                                | Audio(_)
                                | Bipolar(_)
                                | Mosfet(_)
                                | BatteryContact { .. }
                                | Relay { .. }
                                | Regulator(_)
                        )
                }
            };
            needs_ports |= matches!(
                b.element,
                Mixer { .. } | Windings(_) | Rectifier(_) | Regulator(_)
            );
            plan.clock |= matches!(
                b.element,
                AcShaft { .. } | FieldAcShaft { .. } | SineVoltageSource { .. } | Mixer { .. }
            );
            plan.switching |= matches!(b.element, Relay { .. });
            plan.discontinuous |= matches!(
                b.element,
                Rectifier(_) | Relay { .. } | Bipolar(_) | Mosfet(_) | Regulator(_)
            );
            plan.excitation_feedback |= matches!(b.element, FieldAcShaft { .. });
            let nonlinear = matches!(
                b.element,
                Bipolar(_)
                    | Mosfet(_)
                    | Diode { .. }
                    | Mixer { .. }
                    | ControlledGain { .. }
                    | BatteryContact { .. }
                    | Regulator(_)
            );
            plan.piecewise_linear &= !nonlinear
                && (!matches!(b.element, ThermalResistor(_))
                    || b.element.fixed_resistance_thermal_row().is_some());
            plan.power_grid &= !nonlinear
                && !matches!(b.element, Capacitor { .. } | Audio(_) | AntennaPair { .. });
        }
        plan.protection_branches
            .sort_unstable_by_key(|&i| branches[i].id.0);
        plan.ports &= needs_ports;
        plan
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrialPurpose {
    Advance,
    Ringing,
    ProtectionProbe,
    ProtectionValidation,
}

pub(crate) struct ExecutionPlan {
    pub(crate) ports: bool,
    pub(crate) exact_interval: bool,
    pub(crate) step: f64,
    pub(crate) boundary: f64,
}

impl TransientCircuit {
    pub(super) fn region_plan(&self) -> &RegionPlan {
        &self.layout.region
    }

    // Reclassify at each accepted boundary, including after edits and retries.
    // A cold AC predictor still needs its independent residual check.
    fn operating_mode(&self, locating: bool) -> OperatingMode {
        if locating {
            OperatingMode::FaultLocation
        } else if self.electrically_idle() {
            OperatingMode::Idle
        } else if self.dc_equilibrium() {
            OperatingMode::Dc
        } else if self.cycle_ready() {
            OperatingMode::Periodic
        } else if self.harmonic_ready() {
            OperatingMode::Ac
        } else {
            OperatingMode::Dynamic
        }
    }

    pub(super) fn port_window_ready(&self) -> bool {
        self.supports_port_window()
            && !self.electrically_idle()
            && !self.dc_equilibrium()
            && !self.cycle_ready()
    }

    fn supports_port_window(&self) -> bool {
        let plan = self.region_plan();
        let magnetic = self.layout.game_observations.magnetic_bridge;
        plan.ports
            && self.layout.size <= 512
            && (magnetic || self.accepted.time_seconds >= self.solve_budget.boundary_until)
            && (plan.clock || self.receiver_hertz().is_some())
            && (magnetic
                || plan.switching
                || !self
                    .accepted
                    .operating_point
                    .branches
                    .iter()
                    .any(|p| p.voltage.abs() > 1e5))
    }
}

fn trace(model: &str) {
    if crate::solver::experiment::options().diagnostics {
        eprintln!("region model={model}");
    }
}

impl TransientCircuit {
    pub(crate) async fn region_window(
        &self,
        end: f64,
        accuracy: Accuracy,
        policy: &mut GameStepPolicy,
        units: &mut Vec<GameStepPolicy>,
    ) -> Result<Trial, SolveError> {
        // A transformer may span voltage references. Plans joins those
        // references as well as shared clocks and broadcast routes first.
        if self.layout.references.len() > 1 {
            self.prepare_game_units().await?;
            if self.multirate_ready() {
                trace("independent");
                return self.multirate_window(end, accuracy, units).await;
            }
        }
        self.local_region_window(end, accuracy, policy).await
    }

    pub(super) async fn local_region_window(
        &self,
        end: f64,
        accuracy: Accuracy,
        policy: &mut GameStepPolicy,
    ) -> Result<Trial, SolveError> {
        let obs = &self.layout.game_observations;
        if obs.has_mixer {
            if let Some(hz) = self.envelope_frequency()
                && (end - self.accepted.time_seconds) * hz >= 4.
            {
                let mut candidate_policy = *policy;
                match self
                    .clone()
                    .envelope_window(end, hz, accuracy, &mut candidate_policy)
                    .await
                {
                    Ok(t) if t.error <= 1. && t.end.time_seconds == end => {
                        *policy = candidate_policy;
                        trace("envelope");
                        return Ok(t);
                    }
                    Err(e) if !e.retryable() => return Err(e),
                    _ => trace("envelope-declined"),
                }
            }
            trace("carrier");
        } else if !self.region_plan().discontinuous {
            match self.harmonic_trial(end, accuracy, true).await {
                Ok(Some(t)) if t.error <= 1. && t.end.time_seconds == end => {
                    trace("phasor");
                    return Ok(t);
                }
                Err(e) if !e.retryable() => return Err(e),
                _ => trace("winding-transient"),
            }
        } else {
            trace("converter");
        }
        let started = crate::solver::experiment::options()
            .diagnostics
            .then(std::time::Instant::now);
        let result = self.port_window(end).await;
        if let Some(started) = started {
            eprintln!(
                "region ports branches={} wall_us={} outcome={}",
                self.branches.len(),
                started.elapsed().as_micros(),
                match &result {
                    Ok(t) if t.end.time_seconds < end => "prefix",
                    Ok(_) => "complete",
                    Err(_) => "declined",
                }
            );
        }
        result
    }
}

impl TransientCircuit {
    pub(crate) fn execution_plan(
        &mut self,
        requested_end: f64,
        accuracy: Option<Accuracy>,
        world_tick: bool,
        allow_exact_interval: bool,
        backward_euler: bool,
        port_declined: bool,
        locating: bool,
        suggested_step: f64,
        max_step_seconds: f64,
    ) -> ExecutionPlan {
        let game = world_tick && accuracy.is_some_and(Accuracy::gameplay);
        let mode = if game {
            self.operating_mode(locating)
        } else {
            OperatingMode::Dynamic
        };
        self.solve_budget.mode = mode;
        let ports = game
            && !backward_euler
            && !port_declined
            && matches!(mode, OperatingMode::Ac | OperatingMode::Dynamic)
            && self.supports_port_window();
        if crate::solver::experiment::options().diagnostics && game {
            eprintln!("region mode={mode:?} ports={ports}");
        }
        if game {
            self.prepare_cycle_history(ports);
        }
        let exact_interval = !backward_euler
            && allow_exact_interval
            && accuracy.is_some()
            && (self.constant_electrical()
                || self.exact_relaxation_plan()
                || self.sampled_broadcast()
                || game
                    && (ports
                        || matches!(
                            mode,
                            OperatingMode::Idle | OperatingMode::Dc | OperatingMode::Periodic
                        )
                        || self.multirate_ready())
                || game
                    && self.envelope_frequency().is_some_and(|hz| {
                        (requested_end - self.accepted().time_seconds) * hz >= 4.0
                    }));
        let h = if self.has_radio() && !exact_interval {
            suggested_step
                .min(max_step_seconds)
                .min(1.0 / 16000.0)
                .min(self.source_step_limit())
        } else if exact_interval {
            f64::INFINITY
        } else if !backward_euler
            && allow_exact_interval
            && accuracy.is_some_and(Accuracy::gameplay)
            && (if game {
                mode == OperatingMode::Ac
            } else {
                self.harmonic_ready()
            })
            && (world_tick || self.accepted().sampler.channels.is_empty())
        {
            max_step_seconds.min(0.05)
        } else {
            suggested_step
                .min(max_step_seconds)
                .min(self.source_step_limit())
                // Adaptive trials compare all four filter stages. Fixed-step sessions must
                // also resolve the input between output samples.
                .min(if accuracy.is_some() {
                    f64::INFINITY
                } else {
                    self.accepted().sampler.step_limit()
                })
        };
        self.accepted.sampler.align_boundary(requested_end);
        let dense_samples = !backward_euler
            && world_tick
            && accuracy.is_some_and(Accuracy::gameplay)
            && self.supports_game_stage()
            && h > accuracy.unwrap().minimum_step
            && !self.has_radio();
        let boundary = if exact_interval || dense_samples {
            requested_end
        } else if self.has_radio() {
            requested_end
                .min(self.accepted().sampler.next_time())
                .min(self.next_audio_boundary())
        } else {
            requested_end.min(self.accepted().sampler.next_time())
        };
        let boundary = if exact_interval && ports {
            boundary
        } else {
            self.cycle_boundary(boundary)
        };

        ExecutionPlan {
            ports,
            exact_interval,
            step: h,
            boundary,
        }
    }

    // Allocate the continuation only after selecting its path. Otherwise every
    // idle domain reserves the largest suspended transient solver on every tick.
    pub(crate) fn start_trial(
        self,
        end: f64,
        accuracy: Option<Accuracy>,
        purpose: TrialPurpose,
        use_ports: bool,
        world_tick: bool,
        mut policy: GameStepPolicy,
        mut unit_policies: Vec<GameStepPolicy>,
    ) -> TrialFuture {
        if purpose == TrialPurpose::Advance
            && world_tick
            && !use_ports
            && !policy.backward_euler()
            && let Some(a) = accuracy.filter(|a| a.gameplay())
        {
            if matches!(
                self.solve_budget.mode,
                OperatingMode::Idle | OperatingMode::Dc
            ) {
                return Box::pin(async move {
                    let result = self.equilibrium_trial(end, a).await;
                    (result, policy, unit_policies)
                });
            }
            // A compiled single-rate AC circuit with no special observation
            // model reaches harmonic_trial directly in refined_trial.
            if self.solve_budget.mode == OperatingMode::Ac
                && self.plans.get().is_some()
                && !self.multirate_ready()
                && !self.layout.game_observations.has_mixer
                && !self.has_radio()
                && !self.sampled_broadcast()
                && !self.constant_electrical()
                && self.accepted.sampler.channels.is_empty()
            {
                return Box::pin(async move {
                    let result = self.ac_trial(end, a).await;
                    (result, policy, unit_policies)
                });
            }
        }
        Box::pin(async move {
            let result = self
                .execute_trial(
                    end,
                    accuracy,
                    purpose,
                    use_ports,
                    world_tick,
                    &mut policy,
                    &mut unit_policies,
                )
                .await;
            (result, policy, unit_policies)
        })
    }

    async fn equilibrium_trial(self, end: f64, accuracy: Accuracy) -> Result<Trial, SolveError> {
        accuracy.validate()?;
        crate::solver::progress::refinement(0);
        self.constant_trial(end, true).await
    }

    async fn ac_trial(self, end: f64, accuracy: Accuracy) -> Result<Trial, SolveError> {
        accuracy.validate()?;
        crate::solver::progress::refinement(0);
        if let Some(trial) = self.harmonic_trial(end, accuracy, true).await? {
            return Ok(trial);
        }
        Box::pin(self.transient_after_harmonic(end, accuracy, true)).await
    }

    async fn execute_trial(
        self,
        end: f64,
        accuracy: Option<Accuracy>,
        purpose: TrialPurpose,
        use_ports: bool,
        world_tick: bool,
        policy: &mut GameStepPolicy,
        unit_policies: &mut Vec<GameStepPolicy>,
    ) -> Result<Trial, SolveError> {
        match accuracy {
            Some(accuracy) if use_ports && purpose == TrialPurpose::Advance => {
                self.region_window(end, accuracy, policy, unit_policies)
                    .await
            }
            Some(accuracy) if purpose == TrialPurpose::Ringing => {
                self.ringing_macro(end, accuracy).await
            }
            _ if purpose == TrialPurpose::ProtectionProbe => self.protection_probe(end).await,
            Some(accuracy) if policy.backward_euler() => {
                self.backward_euler_trial(end, accuracy, true).await
            }
            Some(accuracy) => {
                self.refined_trial(end, accuracy, world_tick, policy, unit_policies)
                    .await
            }
            None => self
                .trial_async(end)
                .await
                .map(|state| Trial::single(state, 0.0)),
        }
    }

    /// Start the full step and both half steps at the same accepted point. Return the refined
    /// ledger for the caller to commit or discard.
    async fn refined_trial(
        self,
        end: f64,
        accuracy: Accuracy,
        world_tick: bool,
        policy: &mut GameStepPolicy,
        unit_policies: &mut Vec<GameStepPolicy>,
    ) -> Result<Trial, SolveError> {
        accuracy.validate()?;
        crate::solver::progress::refinement(0);
        if world_tick
            && accuracy.gameplay()
            && matches!(
                self.solve_budget.mode,
                OperatingMode::Idle | OperatingMode::Dc
            )
        {
            return self.constant_trial(end, true).await;
        }
        if world_tick && accuracy.gameplay() && self.solve_budget.mode == OperatingMode::Periodic {
            if self.whole_cycle_bins(end) {
                return self.cycle_trial(end, accuracy).await;
            }
        }
        if world_tick && accuracy.gameplay() && !self.constant_electrical() {
            self.prepare_game_units().await?;
            if self.multirate_ready() {
                return self.multirate_window(end, accuracy, unit_policies).await;
            }
        }
        if world_tick
            && accuracy.gameplay()
            && let Some(frequency) = self.envelope_frequency()
            && (end - self.accepted.time_seconds) * frequency >= 4.0
        {
            return self.envelope_window(end, frequency, accuracy, policy).await;
        }
        if self.sampled_broadcast() {
            return self.broadcast_window(end, accuracy).await;
        }
        if self.has_radio() {
            return self.refine_local(end, accuracy, false, world_tick).await;
        }
        if self.constant_electrical() {
            return self
                .constant_trial(end, world_tick && accuracy.gameplay())
                .await;
        }
        if !self.accepted.sampler.channels.is_empty() {
            self.prepare_sampled_relaxation().await?;
            if self.exact_relaxation_plan() {
                return self
                    .island_or_coupled_trial(end, accuracy, world_tick)
                    .await;
            }
        }
        if let Some(trial) = self.harmonic_trial(end, accuracy, world_tick).await? {
            return Ok(trial);
        }
        self.transient_after_harmonic(end, accuracy, world_tick)
            .await
    }

    async fn transient_after_harmonic(
        self,
        end: f64,
        accuracy: Accuracy,
        world_tick: bool,
    ) -> Result<Trial, SolveError> {
        let start = self.accepted.time_seconds;
        // Keep the tick's integration policy after protection rebuilds the circuit. At large
        // absolute times, account for clock resolution when enforcing the minimum step.
        let clock_spacing = start.next_up() - start;
        if (world_tick || self.game_interval)
            && (accuracy.gameplay()
                || radau::reference_replay()
                || accuracy.minimum_step <= 4.0 * clock_spacing)
            && end <= (start + accuracy.minimum_step).max(start.next_up())
        {
            return self.refine_step_floor(end, accuracy).await;
        }
        if self.accepted.sampler.channels.is_empty() {
            return self
                .island_or_coupled_trial(end, accuracy, world_tick)
                .await;
        }
        self.refine_local(end, accuracy, true, world_tick).await
    }
}
