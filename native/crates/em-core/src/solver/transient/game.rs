//! Player-visible error estimates and continuous output of a game collocation step.
use super::*;
use crate::solver::{SolveError, cooperative::checkpoint};
use crate::topology::ObservationKind;

mod estimate;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum SolvePath {
    #[default]
    Detailed,
    Ports,
    Carrier,
    Magnetic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum OperatingMode {
    Idle,
    Dc,
    Ac,
    Periodic,
    #[default]
    Dynamic,
    FaultLocation,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct SolveBudget {
    pub(super) mode: OperatingMode,
    pub(crate) accepted_steps: u32,
    pub(super) boundary_until: f64,
    // Only the first trial after reconciliation can see the fast relaxation
    // caused by retiring legacy junction charge or replacing a clamp.
    pub(crate) reconciled_at: Option<f64>,
    pub(super) update_at: Option<f64>,
    // Right-hand operating point already reconciled for a motor drive input.
    pub(crate) motor_input_at: Option<f64>,
    pub(crate) motor_start_at: Option<f64>,
    pub(super) path: SolvePath,
}

impl TransientCircuit {
    // A deterministic workload estimate selects predictors only. The actual
    // deadline, residual checks and protection localization remain independent.
    pub(crate) fn plan_window(&mut self, update: bool, end: f64, suggested: f64) {
        // A 1 GΩ probe can carry a picosecond transient when the topology
        // changes at nonzero flux. Resolve the peak before coarsening.
        self.solve_budget.update_at = update.then_some(self.accepted.time_seconds);
        self.solve_budget.boundary_until = if update
            && self.layout.game_observations.magnetic_bridge
            && !self
                .branches
                .iter()
                .any(|b| matches!(b.element, Element::Relay { .. }))
            && self
                .branches
                .iter()
                .zip(&self.accepted.operating_point.branches)
                .any(|(b, p)| matches!(b.element, Element::Windings(_)) && p.current.abs() > 1e-8)
        {
            self.accepted.time_seconds + 1e-8
        } else {
            0.
        };
        let target_ms = if update { 20 } else { 5 };
        let history = self.solve_budget.accepted_steps;
        let estimated = ((end - self.accepted.time_seconds) / suggested).ceil() as u32;
        let steps = history.max(estimated);
        let cached = self.plans.get().is_some();
        let work = u64::from(steps) * self.layout.size as u64;
        let plan = &self.layout.game_observations;
        let risk = self.branches.iter().enumerate().any(|(i, b)| {
            let p = &self.accepted.operating_point.branches[i];
            matches!(
                b.element,
                Element::Relay { .. } | Element::Arc(_) | Element::Impulse { .. }
            ) || self
                .protection_margin(i, p)
                .is_some_and(|margin| margin >= -0.1)
        });
        let path = if risk || work < target_ms * if cached { 1024 } else { 512 } {
            SolvePath::Detailed
        } else if !plan.mixer_drives.is_empty() {
            SolvePath::Carrier
        } else if plan.magnetic_bridge {
            SolvePath::Magnetic
        } else if plan.has_rectifier {
            SolvePath::Ports
        } else {
            SolvePath::Detailed
        };
        self.solve_budget.path = path;
        if crate::solver::experiment::options().diagnostics {
            eprintln!(
                "solve_path={path:?} target_ms={target_ms} history_steps={history} predicted_steps={steps} cached={cached} protection_risk={risk}"
            );
        }
    }
}

struct GameAccuracy;

impl GameAccuracy {
    const WINDOW_RELATIVE: f64 = 0.005;
    const VOLTS: f64 = 0.01;
    const AMPS: f64 = 1e-6;
    const WATTS: f64 = 1e-5;
}

#[derive(Clone, Copy)]
pub(crate) enum RetryBoundary {
    CollocationError,
    ProtectionPrefix(f64),
    SmoothRectifier(f64),
    StorageExtremum(f64),
}

// An established Lobatto AM trajectory can propose 22.5 degrees per step.
// Allow a small relative margin for subtracting rounded absolute clocks.
// The actual step still has to pass all branch and energy estimates.
pub(super) const CARRIER_SAMPLES: f64 = 16.0;
const CARRIER_FRACTION: f64 = (1.0 + 1e-6) / CARRIER_SAMPLES;

// Domain-wide qualification for the AM quadrature estimate. Protection
// margins, sampled nodes, peaks and the energy ledger retain their checks.
fn smooth_carrier_branch(
    element: &Element,
    h: f64,
    old: &dc::BranchOperatingPoint,
    first: &dc::BranchOperatingPoint,
    last: &dc::BranchOperatingPoint,
) -> bool {
    let rule = Collocation::Lobatto;
    match *element {
        Element::Mixer { hertz, .. } | Element::SineVoltageSource { hertz, .. }
            if h * hertz.abs() <= CARRIER_FRACTION => {}
        Element::ThermalResistor(m) if m.coefficient_per_kelvin == 0.0 => {}
        Element::DcVoltageSource { .. }
        | Element::Capacitor { .. }
        | Element::Inductor { .. }
        | Element::Resistor { .. }
        | Element::AntennaPair { .. }
        | Element::Rectifier(_) => {}
        Element::Insulation(m) => {
            let (lo, hi) = dense_bounds_with(rule, old.voltage, first.voltage, last.voltage);
            if lo.abs().max(hi.abs()) >= m.withstand_volts {
                return false;
            }
        }
        Element::ControlledGain { full_scale, .. } => {
            let ctrl =
                |p: &dc::BranchOperatingPoint| (p.local_values[7] - p.local_values[9]) / full_scale;
            let (lo, hi) = dense_bounds_with(rule, ctrl(old), ctrl(first), ctrl(last));
            if lo <= -1.0 || hi >= 1.0 {
                return false;
            }
        }
        Element::Diode {
            thermal_volts,
            saturation_amperes,
            ..
        } => {
            let (lo, hi) = dense_bounds_with(rule, old.voltage, first.voltage, last.voltage);
            // Large reverse swings are harmless while even peak
            // conduction stays below the current observation floor.
            if hi - lo > 2.0 * thermal_volts
                && hi > 0.0
                && saturation_amperes
                    * crate::model::catalog::junction_exponent(hi / thermal_volts).0
                    > 1e-6
            {
                return false;
            }
        }
        _ => return false,
    }
    true
}

fn interpolate_smooth_crossings() -> bool {
    static INTERPOLATE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INTERPOLATE
        .get_or_init(|| std::env::var("EM_REPLAY_SMOOTH_CROSSINGS").as_deref() == Ok("interpolate"))
}

/// Adaptive choice for one domain and input window. Only a completed trial changes it.
#[derive(Clone, Copy, Default)]
pub(crate) enum GameStepPolicy {
    #[default]
    Radau,
    FirstRejection {
        anchor: f64,
        end: f64,
    },
    BackwardEuler {
        retry_end: f64,
    },
}

impl GameStepPolicy {
    pub(crate) fn backward_euler(&self) -> bool {
        matches!(self, Self::BackwardEuler { .. })
    }

    pub(crate) fn retry_end(
        &mut self,
        anchor: f64,
        end: f64,
        result: Result<&Trial, &SolveError>,
    ) -> Option<f64> {
        super::super::progress::rejection(
            if self.backward_euler() {
                "backward Euler"
            } else {
                "adaptive collocation"
            },
            anchor,
            end,
            result,
        );
        if let Self::BackwardEuler { retry_end } = *self {
            // Resume collocation once the BE controller can grow its step (0.9 / sqrt(error) > 1),
            // or when the original retry interval or a DC input jump has settled.
            if result.is_ok_and(|trial| {
                trial.error <= 1.0
                    && (end >= retry_end
                        || trial.end.source_phases.is_empty()
                        || trial.error < 0.81)
            }) {
                *self = Self::Radau;
            }
            return None;
        }
        let previous = match *self {
            Self::FirstRejection { anchor: start, end } if start == anchor => Some(end),
            _ => None,
        };
        if let Ok(trial) = result
            && trial.error > 1.0
            && let Some(boundary) = trial.retry_boundary
        {
            // First try the ordinary adaptive controller. On a repeated rejection
            // the stored-energy extremum separates returned and absorbed work.
            if matches!(boundary, RetryBoundary::StorageExtremum(_)) && previous.is_none() {
                *self = Self::FirstRejection { anchor, end };
                return None;
            }
            *self = Self::Radau;
            let split = match boundary {
                RetryBoundary::CollocationError => return None,
                RetryBoundary::ProtectionPrefix(time)
                | RetryBoundary::SmoothRectifier(time)
                | RetryBoundary::StorageExtremum(time) => time,
            };
            if split > anchor && split < end {
                if matches!(boundary, RetryBoundary::SmoothRectifier(_)) {
                    crate::solver::replay_profile::crossing_retry();
                }
                return Some(split);
            }
            return None;
        }
        match result {
            Err(SolveError::RadauNewton(_)) => {}
            Ok(trial) if trial.game_stage && trial.error > 1.0 => {
                if previous.is_none() {
                    *self = Self::FirstRejection { anchor, end };
                    return None;
                }
            }
            _ => {
                *self = Self::Radau;
                return None;
            }
        }
        *self = Self::BackwardEuler {
            retry_end: previous.unwrap_or(end),
        };
        super::super::progress::radau_fallback();
        Some(previous.unwrap_or(end))
    }
}

pub(super) fn dense_bounds(v: f64, u: f64, w: f64) -> (f64, f64) {
    dense_bounds_with(Collocation::Radau, v, u, w)
}

pub(super) fn dense_bounds_with(rule: Collocation, v: f64, u: f64, w: f64) -> (f64, f64) {
    let quadratic = rule.curvature(v, u, w);
    let linear = w - v - quadratic;
    let vertex = -0.5 * linear / quadratic;
    let mut low = v.min(u).min(w);
    let mut high = v.max(u).max(w);
    if (0.0..1.0).contains(&vertex) {
        let extremum = v + vertex * (linear + vertex * quadratic);
        low = low.min(extremum);
        high = high.max(extremum);
    }
    (low, high)
}

impl TransientCircuit {
    pub(crate) fn supports_game_stage(&self) -> bool {
        self.layout.size <= 4 * em_protocol::contract::MAX_BRANCHES
            && self.branches.iter().all(|b| {
                !matches!(
                    b.element,
                    Element::Broadcast(_)
                        | Element::Impulse { .. }
                        | Element::Audio(_)
                        | Element::RadioTransmitter { .. }
                )
            })
    }

    pub(super) async fn game_stage(
        self,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Trial, SolveError> {
        let start = self.accepted.time_seconds;
        let mut coarse = self.collocation_trial(end, accuracy).await?;
        coarse.game_stage = true;
        let check_mode = coarse
            .end
            .integration_budget
            .magnetic
            .as_ref()
            .is_some_and(|m| m.propagating());
        if !(cfg!(feature = "refined-window-observations") || check_mode) || coarse.error > 1.0 {
            return Ok(coarse);
        }

        // Quadrature measures the interpolant. Independent endpoints also
        // constrain its phase and numerical damping after a discontinuity.
        let middle = start + (end - start) * 0.5;
        if middle <= start || middle >= end {
            return Err(SolveError::Subdivide(rejected(
                "No representable midpoint for independent trajectory verification",
            )));
        }
        let first = self.collocation_trial(middle, accuracy).await?;
        if first
            .end
            .operating_point
            .branches
            .iter()
            .enumerate()
            .any(|(i, point)| self.protection_triggered(i, point))
        {
            // Rerun the first half with its own independent trajectory check.
            // Its quadrature estimate alone cannot certify an event prefix.
            coarse.error = coarse.error.max(2.0);
            coarse.retry_boundary = Some(RetryBoundary::ProtectionPrefix(middle));
            return Ok(coarse);
        }
        let mut second = self
            .trial_seed(Some(&first.end))
            .collocation_trial(end, accuracy)
            .await?;
        second.error = second.error.max(first.error);
        for (point, fine) in coarse
            .end
            .operating_point
            .branches
            .iter()
            .zip(&second.end.operating_point.branches)
        {
            // Half-step differences estimate integration error in the reading.
            // Reserve three quarters of its published allowance for accumulated
            // trajectory error. Stage residual and storage checks still use
            // the circuit's electrical tolerances.
            for (quantity, value, reference, floor) in [
                ("endpoint voltage (V)", point.voltage, fine.voltage, 0.01),
                ("endpoint current (A)", point.current, fine.current, 1e-6),
            ] {
                let tolerance = 0.25 * (floor + 0.01 * reference.abs());
                let error = (value - reference).abs() / tolerance;
                if error > second.error {
                    second.error = error;
                    super::super::progress::physical_error(
                        "collocation endpoints",
                        start,
                        end - start,
                        Some(point.id),
                        quantity,
                        error,
                        Some((value - reference, tolerance, point.voltage, point.current)),
                    );
                }
            }
        }
        second
            .end
            .measurements
            .prepend_window(&first.end.measurements)?;
        // A full step and two half steps may agree at their endpoint yet
        // disagree about the interior crest or the resulting junction heat.
        for (i, branch) in self.branches.iter().enumerate() {
            let full = &coarse.end.measurements.branches[i];
            let fine = &second.end.measurements.branches[i];
            let mut compare = |quantity, a: f64, b: f64, allowance: f64| {
                let difference = (a - b).abs();
                let ratio = difference / allowance;
                if ratio > second.error {
                    second.error = ratio;
                    super::super::progress::physical_error(
                        "collocation half steps",
                        start,
                        end - start,
                        Some(branch.id),
                        quantity,
                        ratio,
                        Some((a - b, allowance, a, b)),
                    );
                }
            };
            compare(
                "peak voltage (V)",
                full.peak_voltage,
                fine.peak_voltage,
                0.01 + 0.05 * fine.peak_voltage,
            );
            compare(
                "peak current (A)",
                full.peak_current,
                fine.peak_current,
                1e-6 + 0.05 * fine.peak_current,
            );
            if check_mode {
                let h = end - start;
                for (a, b, floor) in [
                    (
                        full.voltage_seconds,
                        fine.voltage_seconds,
                        GameAccuracy::VOLTS,
                    ),
                    (
                        full.current_seconds,
                        fine.current_seconds,
                        GameAccuracy::AMPS,
                    ),
                    (
                        (full.voltage_squared_seconds * h).sqrt(),
                        (fine.voltage_squared_seconds * h).sqrt(),
                        GameAccuracy::VOLTS,
                    ),
                    (
                        (full.current_squared_seconds * h).sqrt(),
                        (fine.current_squared_seconds * h).sqrt(),
                        GameAccuracy::AMPS,
                    ),
                ] {
                    compare(
                        "magnetic window moments",
                        a,
                        b,
                        h * floor + GameAccuracy::WINDOW_RELATIVE * b.abs(),
                    );
                }
                for (a, b) in [
                    (full.absorbed_joules, fine.absorbed_joules),
                    (full.returned_joules, fine.returned_joules),
                ] {
                    compare(
                        "magnetic work (J)",
                        a,
                        b,
                        accuracy.energy + GameAccuracy::WINDOW_RELATIVE * b,
                    );
                }
            }
            if let Some((thermal, row)) = branch.element.thermal_node() {
                let a = coarse.end.operating_point.branches[i].local_values[row];
                let b = second.end.operating_point.branches[i].local_values[row];
                compare(
                    "temperature (K)",
                    a,
                    b,
                    0.01 + 1e-5 * (thermal.ambient_kelvin + b).abs(),
                );
            }
        }
        #[cfg(feature = "refined-window-observations")]
        for (i, ((credit, coarse), fine)) in second
            .end
            .integration_budget
            .branch_credits(self.branches.len())
            .iter_mut()
            .zip(&coarse.end.measurements.branches)
            .zip(&second.end.measurements.branches)
            .enumerate()
        {
            // The two fine intervals already earned their work allowance.
            // Charge the independent trajectory difference once, after joining
            // the prefix. Retrying starts from the accepted seed's balance.
            for (slot, (a, b)) in [
                (coarse.absorbed_joules, fine.absorbed_joules),
                (coarse.returned_joules, fine.returned_joules),
                (coarse.dissipated_joules, fine.dissipated_joules),
                (coarse.torque_seconds, fine.torque_seconds),
            ]
            .into_iter()
            .enumerate()
            {
                let difference = (a - b).abs();
                let allowance = credit.work[slot];
                let ratio = difference / allowance.max(f64::MIN_POSITIVE);
                let error = if ratio.is_finite() {
                    ratio
                } else {
                    f64::INFINITY
                };
                if error > second.error {
                    second.error = error;
                    let quantity = [
                        "absorbed work (J)",
                        "returned work (J)",
                        "dissipation (J)",
                        "torque impulse (N m s)",
                    ][slot];
                    super::super::progress::physical_error(
                        "collocation half steps",
                        start,
                        end - start,
                        Some(self.branches[i].id),
                        quantity,
                        error,
                        Some((a - b, allowance, a, b)),
                    );
                }
                credit.work[slot] = (allowance - difference).max(0.0);
            }
            for (channel, (mean, square, floor)) in [
                (
                    fine.voltage_seconds - coarse.voltage_seconds,
                    fine.voltage_squared_seconds - coarse.voltage_squared_seconds,
                    0.01,
                ),
                (
                    fine.current_seconds - coarse.current_seconds,
                    fine.current_squared_seconds - coarse.current_squared_seconds,
                    1e-6,
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let credit = credit.window.get_or_insert_with(Default::default);
                let error = credit.moments[channel].trajectory_error(
                    credit.seconds,
                    mean,
                    square,
                    floor,
                    0.03,
                );
                if error > second.error {
                    second.error = error;
                    let quantity = ["window voltage moments", "window current moments"][channel];
                    super::super::progress::physical_error(
                        "collocation half steps",
                        start,
                        end - start,
                        Some(self.branches[i].id),
                        quantity,
                        error,
                        None,
                    );
                }
            }
        }
        second.game_stage = true;
        second.retry_boundary = first.retry_boundary.or(second.retry_boundary);
        let middle_state = first.end;
        let mut prefix_samples = middle_state.sampler.clone();
        second.end.sampler.commit_samples(&mut prefix_samples);
        // Only the independently verified endpoint can seed event localization.
        Ok(second)
    }

    async fn collocation_trial(&self, end: f64, accuracy: Accuracy) -> Result<Trial, SolveError> {
        super::choke_mode::begin_trial(self);
        let start = self.accepted.time_seconds;
        let h = end - start;
        if !radau::reference_replay()
            && super::linear_storage::tr_bdf2::enabled()
            && let Some(plan) = self.linear_storage_plan().await?
        {
            match plan.relaxation_trial(self, end, accuracy).await {
                Ok(Some(trial)) => return Ok(trial),
                Ok(None) => {}
                Err(error) if error.retryable() => {}
                Err(error) => return Err(error),
            }
        }
        if !cfg!(feature = "bdf-window-observations") && self.use_lobatto(h) {
            let phases = [
                self.phases_after(&self.accepted, h * 0.5).await?,
                self.phases_after(&self.accepted, h).await?,
            ];
            let times = [start + h * 0.5, end];
            if start < times[0] && times[0] < end {
                if let Some(step) = choke_mode::FittedStep::new(self, h, accuracy) {
                    let points = self
                        .radau_stages(
                            &self.accepted,
                            h,
                            times,
                            &phases,
                            radau::StageAssembly::Choke(&step),
                        )
                        .await?;
                    let attempt = self
                        .finish_collocation(
                            end,
                            accuracy,
                            points,
                            phases.clone(),
                            true,
                            Collocation::Lobatto,
                            None,
                            None,
                            Some(&step),
                        )
                        .await;
                    match attempt {
                        Ok(trial) if trial.error > 1. => {}
                        Err(e) if e.retryable() => {}
                        other => return other,
                    }
                }
                let result = self.lobatto_stages(&self.accepted, h, times, &phases).await;
                match result {
                    Ok(points) => {
                        return self
                            .finish_game_stage(
                                end,
                                accuracy,
                                points,
                                phases,
                                true,
                                Collocation::Lobatto,
                            )
                            .await;
                    }
                    Err(error) if error.retryable() => super::choke_mode::lobatto_fallback(self),
                    Err(error) => return Err(error),
                }
            }
        }
        let stage_time = start + h / 3.0;
        if stage_time <= start || stage_time >= end {
            return Err(SolveError::Subdivide(rejected(
                "Unrepresentable game stage",
            )));
        }
        let phases = [
            self.phases_after(&self.accepted, h / 3.0).await?,
            self.phases_after(&self.accepted, h).await?,
        ];
        #[cfg(feature = "bdf-window-observations")]
        if !radau::reference_replay() {
            return self.bdf_trial([stage_time, end], phases, accuracy).await;
        }
        if let Some(step) = magnetic::Step::predict(self, h, accuracy) {
            let points = self
                .radau_stages(
                    &self.accepted,
                    h,
                    [stage_time, end],
                    &phases,
                    radau::StageAssembly::Magnetic(&step),
                )
                .await?;
            if !step.clear(self, &points) {
                return Err(SolveError::Subdivide(rejected(
                    "Resolve magnetic bridge transition",
                )));
            }
            return self
                .finish_collocation(
                    end,
                    accuracy,
                    points,
                    phases,
                    true,
                    Collocation::Radau,
                    None,
                    Some(&step),
                    None,
                )
                .await;
        }
        if accuracy.gameplay()
            && let Some(ripple) = self.bridge_ripple(&self.accepted, h, false)
            && let Some(binding) = self.plans.get().and_then(|p| p.bridge.as_ref())
        {
            if ripple.theta > bridge::SHORT_ANGLE
                && (!ripple.clear || !binding.below_trip_energy(self, &self.accepted, h))
            {
                return Err(SolveError::Subdivide(rejected(
                    "Resolve possible bridge transition before propagating ripple",
                )));
            }
            let candidate = self
                .radau_stages(
                    &self.accepted,
                    h,
                    [stage_time, end],
                    &phases,
                    radau::StageAssembly::Ripple(&ripple),
                )
                .await;
            match candidate {
                Ok(points)
                    if binding.still_conducting(
                        &ripple,
                        &self.accepted.operating_point,
                        &points,
                    ) =>
                {
                    return self
                        .finish_collocation(
                            end,
                            accuracy,
                            points,
                            phases,
                            true,
                            Collocation::Radau,
                            Some(&ripple),
                            None,
                            None,
                        )
                        .await;
                }
                Err(e) if !e.retryable() => return Err(e),
                _ if ripple.theta > bridge::SHORT_ANGLE => {
                    return Err(SolveError::Subdivide(rejected(
                        "Resolve bridge commutation before propagating ripple",
                    )));
                }
                _ => super::super::progress::radau_fallback(),
            }
        }
        let points = self
            .full_radau_stages(&self.accepted, h, [stage_time, end], &phases)
            .await?;
        self.finish_game_stage(end, accuracy, points, phases, true, Collocation::Radau)
            .await
    }

    // A gigaohm meter return can discharge a winding in picoseconds. Keep the
    // adaptive stage abscissae relative to the switch, even on an old world clock.
    pub(super) async fn local_collocation_floor(
        &self,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Option<Trial>, SolveError> {
        let start = self.accepted.time_seconds;
        let duration = end - start;
        let mut local = self.trial_seed(None);
        let grid_origin = local.accepted.sampler.origin;
        local.accepted.sampler.origin -= start;
        let next_sample = self.accepted.sampler.next_time();
        if next_sample.is_finite() {
            local.accepted.sampler.aligned_time = Some(next_sample - start);
        }
        let budget_end = local.accepted.integration_budget.end_seconds;
        local.accepted.integration_budget.end_seconds -= start;
        local.accepted.time_seconds = 0.0;
        local.accepted.measurements.window_start = 0.0;
        let mut limit = duration;
        let mut worst = 0.0_f64;
        let repeat_steps = self.layout.game_observations.sine_rectifier;
        for _ in 0..4096 {
            checkpoint().await;
            let left = local.accepted.time_seconds;
            // Quantize only the proposal, never the remaining time or the
            // protection endpoint. Repeated steps share passive port factors.
            if repeat_steps && limit < duration - left {
                limit = 2.0_f64.powi(limit.log2().floor() as i32);
            }
            let right = (left + limit).min(duration);
            if right <= left {
                break;
            }
            let h = right - left;
            match local.trial_seed(None).game_stage(right, accuracy).await {
                Ok(mut trial) if trial.error <= 1.0 => {
                    if let Some(first) = trial.intermediate.into_iter().find(|state| {
                        state
                            .operating_point
                            .branches
                            .iter()
                            .enumerate()
                            .any(|(i, p)| self.protection_triggered(i, p))
                    }) {
                        trial.end = first;
                    }
                    let right = trial.end.time_seconds;
                    let event = trial
                        .end
                        .operating_point
                        .branches
                        .iter()
                        .enumerate()
                        .any(|(i, p)| self.protection_triggered(i, p));
                    trial
                        .end
                        .measurements
                        .prepend_window(&local.accepted.measurements)?;
                    trial
                        .end
                        .sampler
                        .commit_samples(&mut local.accepted.sampler);
                    worst = worst.max(trial.error);
                    if right == duration || event {
                        let physical_end = if right == duration {
                            end
                        } else {
                            start + right
                        };
                        if event && physical_end <= start {
                            return Err(super::super::permanent(
                                "Cannot order substep protection crossing",
                            ));
                        }
                        if physical_end < budget_end {
                            trial.end.integration_budget.end_seconds = budget_end;
                        }
                        trial.end.time_seconds = physical_end;
                        trial.end.measurements.window_start = start;
                        trial.end.sampler.origin = grid_origin;
                        trial.end.sampler.aligned_time = None;
                        for channel in &mut trial.end.sampler.channels {
                            for (time, _) in &mut channel.samples {
                                *time += start;
                            }
                        }
                        return Ok(Some(Trial::single(trial.end, worst)));
                    }
                    local.accepted = trial.end;
                    limit = h * (0.9 / trial.error.sqrt()).clamp(0.5, 2.0);
                }
                Ok(trial) => limit = h * (0.9 / trial.error.sqrt()).clamp(0.1, 0.5),
                Err(e) if e.retryable() => limit = 0.5 * h,
                Err(e) => return Err(e),
            }
        }
        // Restart the existing paired-step floor solver at the original accepted state.
        Ok(None)
    }

    // Across a direct gain-to-mixer connection the two conversion
    // ratios multiply. Interpolate this ratio and the load current
    // independently to predict curvature without the interior stage.
    #[cfg(not(feature = "window-observations"))]
    fn current_curvature(
        &self,
        i: usize,
        h: f64,
        points: [&dc::DcOperatingPoint; 2],
        end_phases: &Phases,
        probes: Option<&crate::state::ProbeMap>,
    ) -> Option<f64> {
        use crate::model::catalog::sin_cos;
        let [a, b] = points;
        let branch = &self.branches[i];
        let (j, g0, g1) = match branch.element {
            Element::Mixer { .. } => (i, 1.0, 1.0),
            Element::ControlledGain {
                full_scale,
                bias,
                span,
            } => {
                let &j = self.layout.game_observations.mixer_drives.get(&i)?;
                // Control pins are high impedance. Keep the original
                // estimate on instrumented supply and output terminals.
                if probes.is_some_and(|map| map.power_sampled(i)) {
                    return None;
                }
                // A clipping transition invalidates the linear gain predictor.
                let control = |p: &dc::BranchOperatingPoint| {
                    (p.local_values[7] - p.local_values[9]) / full_scale
                };
                let v = control(&self.accepted.operating_point.branches[i]);
                let w = control(&b.branches[i]);
                if v.abs() > 1.0 || w.abs() > 1.0 || control(&a.branches[i]).abs() > 1.0 {
                    return None;
                }
                (j, bias + span * v, bias + span * w)
            }
            Element::Diode {
                saturation_amperes,
                thermal_volts,
                ..
            } if !self.layout.game_observations.mixer_drives.is_empty()
                && !radau::reference_replay()
                && probes.is_none_or(|map| !map.sampled(i)) =>
            {
                // With linear voltage, the exponential current at the
                // midpoint is the geometric mean of its endpoint values.
                // The displacement current is interpolated separately.
                let v0 = self.accepted.operating_point.branches[i].voltage / thermal_volts;
                let v1 = b.branches[i].voltage / thermal_volts;
                if (v1 - v0).abs() > 3.0 {
                    return None;
                }
                let d = crate::model::catalog::junction_exponent(0.5 * v1).1
                    - crate::model::catalog::junction_exponent(0.5 * v0).1;
                return Some(2.0 * saturation_amperes * d * d);
            }
            _ => return None,
        };
        let mixer = &self.branches[j];
        let Element::Mixer { hertz, ratio, .. } = mixer.element else {
            return None;
        };
        if h * hertz.abs() > CARRIER_FRACTION
            || radau::reference_replay()
            || probes.is_some_and(|map| map.sampled(j))
        {
            return None;
        }
        let clock = mixer.clock_id();
        let start = *self.accepted.source_phases.get(&clock)?;
        let end = *end_phases.get(&clock)?;
        let change = ratio * (g1 * sin_cos(end).1 - g0 * sin_cos(start).1);
        Some(
            -change
                * (b.branches[j].local_values[4]
                    - self.accepted.operating_point.branches[j].local_values[4]),
        )
    }

    pub(super) async fn finish_game_stage(
        &self,
        end: f64,
        accuracy: Accuracy,
        points: [dc::DcOperatingPoint; 2],
        phases: [Phases; 2],
        radau: bool,
        rule: Collocation,
    ) -> Result<Trial, SolveError> {
        self.finish_collocation(end, accuracy, points, phases, radau, rule, None, None, None)
            .await
    }
}
