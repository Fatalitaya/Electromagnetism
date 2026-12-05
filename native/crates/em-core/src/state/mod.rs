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

/// Remaining relative integration allowance per branch, in joules for absorbed,
/// returned and dissipated work, and newton metre seconds for shaft impulse.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct IntegrationBudget {
    pub end_seconds: f64,
    credits: Option<std::sync::Arc<Vec<[f64; 4]>>>,
}

impl IntegrationBudget {
    pub(crate) fn new(end_seconds: f64) -> Self { Self { end_seconds, credits: None } }

    pub(crate) fn credits(&self) -> &[[f64; 4]] {
        self.credits.as_deref().map_or(&[], Vec::as_slice)
    }

    pub(crate) fn branch_credits(&mut self, count: usize) -> &mut [[f64; 4]] {
        let credits = self.credits.get_or_insert_with(|| std::sync::Arc::new(vec![[0.0; 4]; count]));
        std::sync::Arc::make_mut(credits).as_mut_slice()
    }

    pub(crate) fn subset(&self, indices: &[usize]) -> Self {
        Self {
            end_seconds: self.end_seconds,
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
