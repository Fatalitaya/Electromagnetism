//! Snapshots record stable identities and accepted physical time. Restore reconstructs
//! process-local objects.

use crate::{
    observation::{EnergyLedger, Measurements},
    solver::dc::DcOperatingPoint,
};
use em_protocol::contract::Id;
use std::collections::HashMap;

/// Supply initial storage explicitly, oriented from branch terminal a to b.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InitialStorage {
    DetectorVoltageSquared(f64),
    ChargeCoulombs(f64),
    TemperatureKelvin(f64),
    /// Store rise above ambient to avoid subtracting nearly equal absolute temperatures during
    /// migration.
    TemperatureRiseKelvin(f64),
    FluxWebers(f64),
    WindingFluxes {
        primary: f64,
        secondary: f64,
    },
    PortCharges {
        control_return: f64,
        control_output: f64,
    },
}

pub type InitialConditions = HashMap<Id, InitialStorage>;

#[cfg(feature = "window-observations")]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct MomentBudget {
    integral: f64,
    square_integral: f64,
    integral_error: f64,
    square_error: f64,
}

#[cfg(feature = "window-observations")]
impl MomentBudget {
    /// Compare the Radau readings with an embedded integration of the same
    /// quadratic trajectory. Charge only the new defect against the remaining
    /// prefix allowance so a small accepted step can grow again.
    pub(crate) fn advance(&mut self, h: f64, duration: f64, [v, u, w]: [f64; 3],
        floor: f64, relative: f64, rule: crate::solver::transient::Collocation) -> ([(f64, f64); 2], f64) {
        let mean = rule.mean(v,u,w);
        // In normalized time the interpolant is v + b*t + c*t^2. Radau
        // integrates its mean exactly. Only the cubic and quartic terms of
        // its square contribute to the difference from exact integration.
        let curvature = rule.curvature(v,u,w);
        let slope = w - v - curvature;
        // The polynomial's mean is exact, but the sampled trajectory can still
        // curve away from the true solution. Use the endpoint trapezoid when
        // no independently integrated half steps are available.
        let mean_defect = if cfg!(feature = "refined-window-observations") {
            0.0
        } else {
            h * (curvature / 6.0).abs()
        };
        let square_defect = match rule {
            crate::solver::transient::Collocation::Radau => (h * curvature * (slope / 18.0 + curvature * (8.0 / 135.0))).abs(),
            crate::solver::transient::Collocation::Lobatto => h * curvature * curvature / 120.0,
        };
        // Squared norm in the shifted Legendre basis. Every contribution
        // is nonnegative, even when voltage or current changes sign.
        let linear_mode = (w - v) * 0.5;
        let quadratic_mode = curvature / 6.0;
        let square_seconds = h * (mean * mean + linear_mode * linear_mode / 3.0
            + quadratic_mode * quadratic_mode / 5.0);
        self.integral += h * mean;
        self.square_integral += square_seconds;
        let mean_room = floor * duration + relative * self.integral.abs() - self.integral_error;
        let square_room = self.square_allowance(duration, floor, relative) - self.square_error;
        self.integral_error += mean_defect;
        self.square_error += square_defect;
        ([(mean_defect, mean_room), (square_defect, square_room)], square_seconds)
    }

    fn square_allowance(&self, duration: f64, floor: f64, relative: f64) -> f64 {
        // Convert the tolerance in delivered RMS units to an integral error.
        // If the permitted lower RMS is zero, only the upper bound restricts
        // the nonnegative integral. No division by a near-zero RMS is needed.
        let rms = (self.square_integral / duration).sqrt();
        let tolerance = floor + relative * rms;
        if rms > tolerance {
            duration * tolerance * (2.0 * rms - tolerance)
        } else {
            // Meet the two-sided bound continuously at rms == tolerance.
            // Increasing the accepted prefix cannot revoke spent RMS credit.
            floor * floor * duration + relative * (2.0 - relative) * self.square_integral
        }
    }

    /// Charge independent trajectory differences to the same prefix budget as
    /// quadrature. Moments are integrals, including for a protection prefix.
    #[cfg(feature = "refined-window-observations")]
    pub(crate) fn trajectory_error(&mut self, duration: f64, mean_defect: f64,
        square_defect: f64, floor: f64, relative: f64) -> f64 {
        let mean_room = floor * duration + relative * self.integral.abs() - self.integral_error;
        let square_room = self.square_allowance(duration, floor, relative) - self.square_error;
        let mean = mean_defect.abs();
        let square = square_defect.abs();
        self.integral_error += mean;
        self.square_error += square;
        if mean_room < 0.0 || square_room < 0.0 {
            return f64::INFINITY;
        }
        // The adaptive controller grows the next step from its *new* error.
        // Recharging earlier defects here keeps shrinking even exact steps.
        (mean / mean_room.max(f64::MIN_POSITIVE)).max(square / square_room.max(f64::MIN_POSITIVE))
    }

}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct BranchBudget {
    pub work: [f64; 4],
    pub initialized: bool,
    /// AC voltage amplitude from the last collocation polynomial in this window.
    pub choke_swing_volts: f64,
    #[cfg(feature = "window-observations")]
    pub moments: [MomentBudget; 2],
    #[cfg(feature = "window-observations")]
    pub seconds: f64,
}

/// Remaining relative integration allowance per branch, in joules for absorbed,
/// returned and dissipated work, and newton metre seconds for shaft impulse.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct IntegrationBudget {
    #[cfg(feature = "bdf-window-observations")]
    pub bdf: Option<std::sync::Arc<crate::solver::transient::bdf::History>>,
    pub end_seconds: f64,
    pub work_roundoff: WorkRoundoff,
    credits: Option<std::sync::Arc<Vec<BranchBudget>>>,
}

/// Remainders from adding stage work to the lifetime counters in this request.
/// A rejected candidate drops its own remainders. A completed request publishes
/// the rounded counters, which are also the starting point after snapshot restore.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct WorkRoundoff {
    supplied: f64,
    absorbed: f64,
    dissipated: f64,
    damping: f64,
}

impl WorkRoundoff {
    fn add(sum: &mut f64, remainder: &mut f64, work: f64) {
        let increment = work - *remainder;
        let total = *sum + increment;
        *remainder = (total - *sum) - increment;
        *sum = total;
    }

    pub(crate) fn add_damping(&mut self, ledger: &mut EnergyLedger, joules: f64) {
        Self::add(&mut ledger.numerical_damping_joules, &mut self.damping, joules);
    }

    pub(crate) fn add_transfers(&mut self, ledger: &mut EnergyLedger, step: &EnergyLedger) {
        Self::add(&mut ledger.source_supplied_joules, &mut self.supplied, step.source_supplied_joules);
        Self::add(&mut ledger.source_absorbed_joules, &mut self.absorbed, step.source_absorbed_joules);
        Self::add(&mut ledger.dissipated_joules, &mut self.dissipated, step.dissipated_joules);
        self.add_damping(ledger, step.numerical_damping_joules);
    }
}

impl IntegrationBudget {
    pub(crate) fn new(end_seconds: f64) -> Self { Self { end_seconds, ..Default::default() } }

    pub(crate) fn credits(&self) -> &[BranchBudget] {
        self.credits.as_deref().map_or(&[], Vec::as_slice)
    }

    pub(crate) fn branch_credits(&mut self, count: usize) -> &mut [BranchBudget] {
        let credits = self.credits.get_or_insert_with(|| std::sync::Arc::new(vec![BranchBudget::default(); count]));
        std::sync::Arc::make_mut(credits).as_mut_slice()
    }

    pub(crate) fn subset(&self, indices: &[usize]) -> Self {
        Self {
            #[cfg(feature = "bdf-window-observations")]
            bdf: None,
            end_seconds: self.end_seconds,
            work_roundoff: Default::default(),
            credits: self.credits.as_ref().map(|all|
                std::sync::Arc::new(indices.iter().map(|&i| all[i]).collect())),
        }
    }
}

#[derive(Clone, Debug)]
pub struct AcceptedState {
    pub(crate) integration_budget: IntegrationBudget,
    pub(crate) envelope: Option<std::sync::Arc<crate::solver::transient::EnvelopeHistory>>,
    pub time_seconds: f64,
    pub operating_point: DcOperatingPoint,
    pub energy: EnergyLedger,
    pub measurements: Measurements,
    pub sampler: crate::observation::waveform::Sampler,
    /// Source phase at the accepted time, advanced from its initial value.
    pub source_phases: HashMap<Id, f64>,
}

// The adaptive controller may discard unused credit when restoring a snapshot.
impl PartialEq for AcceptedState {
    fn eq(&self, other: &Self) -> bool {
        let Self { integration_budget: _, envelope, time_seconds, operating_point, energy,
            measurements, sampler, source_phases } = self;
        envelope == &other.envelope && time_seconds == &other.time_seconds
            && operating_point == &other.operating_point && energy == &other.energy
            && measurements == &other.measurements && sampler == &other.sampler
            && source_phases == &other.source_phases
    }
}
