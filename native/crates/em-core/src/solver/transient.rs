//! Advance independent candidate trajectories by implicit integration.
use crate::{
    model::{
        DeviceModel,
        element::{Element, rejected},
    },
    observation::{EnergyLedger, Measurements},
    solver::dc::{self, DcBranch},
    state::{AcceptedState, InitialConditions},
};
use em_protocol::contract::Diagnostic;

pub(crate) mod choke_mode;
mod collocation;
pub(crate) use collocation::Collocation;
mod broadcast;
pub(super) mod envelope;
mod islands;
pub(crate) use envelope::EnvelopeHistory;
mod game;
pub(crate) use game::GameStepPolicy;
mod cycle;
mod port_window;
mod regions;
pub(crate) use port_window::PortCache;
pub(crate) use regions::{RegionPlan, TrialFuture, TrialPurpose};
mod harmonic;
mod radau;
pub mod ringing;
pub(crate) use radau::StageAssemblyCache;
pub(crate) use radau::reference_replay;
#[cfg(feature = "bdf-window-observations")]
pub(crate) mod bdf;
mod bridge;
mod inductor_cutsets;
mod linear_storage;
pub(crate) mod magnetic;
pub(crate) mod stage_ports;
type Phases = std::collections::HashMap<em_protocol::contract::Id, f64>;

#[derive(Clone, Copy)]
enum BoundaryEdit {
    Circuit {
        allow_parameter_work: bool,
        export_removed_energy: bool,
    },
    ExternalCharge(em_protocol::contract::Id, f64),
    Protection,
}

/// Owned by one candidate trajectory. Intermediate collocation stages update
/// the same ledgers without copying branch histories or the waveform filters.
struct StageTotals {
    energy: EnergyLedger,
    measurements: Measurements,
    sampler: crate::observation::waveform::Sampler,
    integration_budget: crate::state::WindowBudget,
}

impl StageTotals {
    fn from_seed(seed: &AcceptedState) -> Self {
        Self {
            energy: seed.energy,
            measurements: seed.measurements.clone(),
            sampler: seed.sampler.candidate(),
            integration_budget: seed.integration_budget.clone(),
        }
    }

    fn finish(
        self,
        time_seconds: f64,
        operating_point: dc::DcOperatingPoint,
        source_phases: Phases,
    ) -> AcceptedState {
        AcceptedState {
            integration_budget: self.integration_budget,
            envelope: None,
            time_seconds,
            operating_point: operating_point.into(),
            energy: self.energy,
            measurements: self.measurements,
            sampler: self.sampler,
            source_phases,
        }
    }
}

/// Contiguous storage for the local Q rows of one operating point. Algebraic
/// branches have an empty range. Indices follow the frozen branch ordering.
#[derive(Debug, Default, PartialEq)]
struct StorageHistory {
    offsets: Vec<usize>,
    values: Vec<f64>,
}

impl StorageHistory {
    fn stiff_magnetic(&self, branches: &[DcBranch], h: f64) -> bool {
        branches.iter().zip(self.rows()).any(|(branch, q)| {
            matches!(
                branch.element,
                Element::Windings(_) | Element::Inductor { .. }
            ) && q.iter().any(|&flux| Self::stiff_flux(flux, h))
        })
    }
    fn stiff_flux(flux: f64, h: f64) -> bool {
        f64::EPSILON * flux.abs() > h * 1e-10
    }

    fn rows(&self) -> impl Iterator<Item = &[f64]> {
        self.offsets.windows(2).map(|w| &self.values[w[0]..w[1]])
    }
}

impl std::ops::Index<usize> for StorageHistory {
    type Output = [f64];
    fn index(&self, i: usize) -> &[f64] {
        &self.values[self.offsets[i]..self.offsets[i + 1]]
    }
}

fn storage_extremum(start: f64, stage: f64, finish: f64, rule: Collocation) -> Option<(f64, f64)> {
    let change = finish - start;
    let quadratic = rule.curvature(start, stage, finish);
    if quadratic == 0.0 {
        return None;
    }
    let linear = change - quadratic;
    let fraction = -0.5 * linear / quadratic;
    (fraction > 0.0 && fraction < 1.0).then(|| (fraction, start + 0.5 * fraction * linear))
}

// Integrate C v dv or L i di along the accepted linear or Radau trajectory.
fn storage_work(
    scale: f64,
    start: f64,
    stage: Option<f64>,
    finish: f64,
    rule: Collocation,
) -> Result<(f64, f64), Diagnostic> {
    let mut previous = start;
    let mut absorbed = 0.0;
    let mut returned = 0.0;
    let mut segment = |next: f64| {
        if previous.signum() != next.signum() {
            returned += 0.5 * scale * previous * previous;
            absorbed += 0.5 * scale * next * next;
        } else {
            let work = 0.5 * scale * (next - previous) * (next + previous);
            absorbed += work.max(0.0);
            returned += (-work).max(0.0);
        }
        previous = next;
    };
    if let Some((_, peak)) = stage.and_then(|stage| storage_extremum(start, stage, finish, rule)) {
        segment(peak);
    }
    segment(finish);
    if !absorbed.is_finite() || !returned.is_finite() {
        return Err(rejected("Non-finite storage work"));
    }
    Ok((absorbed, returned))
}

/// Frozen topology owns the accepted state associated with it.
#[derive(Clone)]
pub struct TransientCircuit {
    pub(crate) branches: std::sync::Arc<Vec<DcBranch>>,
    pub(crate) layout: std::sync::Arc<crate::topology::Layout>,
    pub(crate) accepted: AcceptedState,
    pub(crate) broadcast: std::sync::Arc<std::sync::OnceLock<broadcast::Routes>>,
    pub(crate) opening_pulses: Vec<inductor_cutsets::OpeningPulse>,
    pub(crate) game_interval: bool,
    pub(crate) solve_budget: game::SolveBudget,
    pub(crate) linear_plan:
        std::sync::Arc<std::sync::OnceLock<Option<std::sync::Arc<linear_storage::Plan>>>>,
    pub(crate) newton_plan:
        std::sync::Arc<std::sync::OnceLock<std::sync::Arc<super::newton::StepPlan>>>,
    pub(crate) qualification: harmonic::Qualification,
    pub(crate) harmonic: std::sync::Arc<std::sync::OnceLock<Result<harmonic::Plan, &'static str>>>,
    pub(crate) plans: std::sync::Arc<std::sync::OnceLock<islands::Plans>>,
    // At most one prior set of immutable equations. Never retain a session,
    // an accepted state or a chain of past circuit revisions here.
    pub(crate) prior_units: Option<std::sync::Arc<std::sync::OnceLock<islands::Plans>>>,
}

pub(crate) struct Trial {
    pub(crate) end: AcceptedState,
    pub(crate) intermediate: Vec<AcceptedState>,
    pub(crate) error: f64,
    pub(crate) recovered_with_quarters: bool,
    pub(crate) game_stage: bool,
    pub(crate) retry_boundary: Option<game::RetryBoundary>,
}

impl Trial {
    pub(crate) fn single(end: AcceptedState, error: f64) -> Self {
        Self {
            end,
            intermediate: Vec::new(),
            error,
            recovered_with_quarters: false,
            retry_boundary: None,
            game_stage: false,
        }
    }
}

/// Step-doubling tolerances use the unknowns' physical units. Output sampling has its own rate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Accuracy {
    pub relative: f64,
    pub voltage: f64,
    pub current: f64,
    pub charge: f64,
    pub flux: f64,
    pub energy: f64,
    pub minimum_step: f64,
}

impl Accuracy {
    // Absolute energy accuracy of windows already accepted by the game (joules).
    // A replay may tighten its tolerances for future windows.
    pub(crate) const GAME_ENERGY_JOULES: f64 = 1e-9;

    pub(crate) fn gameplay(self) -> bool {
        !radau::reference_replay()
            && self.relative >= 1e-3
            && self.voltage >= 1e-6
            && self.current >= 1e-9
            && self.charge >= 1e-15
            && self.flux >= 1e-12
            && self.energy >= Self::GAME_ENERGY_JOULES
    }

    pub fn validate(&self) -> Result<(), Diagnostic> {
        if [
            self.relative,
            self.voltage,
            self.current,
            self.charge,
            self.flux,
            self.energy,
            self.minimum_step,
        ]
        .iter()
        .any(|v| !v.is_finite() || *v <= 0.0)
        {
            return Err(rejected(
                "Adaptive tolerances and minimum step must be finite and positive",
            ));
        }
        Ok(())
    }
}

// The alternate order avoids a spurious overflow or underflow in the intermediate product.
fn product_over(a: f64, b: f64, divisor: f64) -> f64 {
    let product = a * b;
    if product.is_normal() {
        return product / divisor;
    }
    let (larger, smaller) = if a >= b { (a, b) } else { (b, a) };
    if product.is_infinite() {
        (larger / divisor) * smaller
    } else {
        (smaller / divisor) * larger
    }
}

fn compact_resistor(point: &dc::BranchOperatingPoint, ohms: f64) -> Option<[f32; 2]> {
    let voltage = point.local_values[0] as f32 - point.local_values[1] as f32;
    let current = voltage / ohms as f32;
    // Subtracting nearly equal potentials can lose the whole drop. Validate
    // both quantities independently, without an absolute floor at zero.
    let agrees = |x: f32, y: f64| y.is_finite() && (f64::from(x) - y).abs() <= 1e-6 * y.abs();
    if !agrees(voltage, point.voltage) || !agrees(current, point.current) {
        return None;
    }
    Some([voltage, current])
}

// The static models have fixed heat input. A rectifier is admitted only at
// zero bias with no stored electrical energy or excitation anywhere in the circuit.
fn fixed_heating_watts(element: &Element, point: &dc::BranchOperatingPoint) -> f64 {
    match element {
        Element::ThermalResistor(m) => m.ambient_ohms * point.current * point.current,
        Element::TappedWire(m) => m.fixed_heating_watts(&point.local_values),
        Element::Rectifier(_) | Element::Insulation(_) => point.voltage * point.current,
        _ => unreachable!("constant electrical thermal model"),
    }
}

impl TransientCircuit {
    /// Solve a DC operating point when initial storage is unspecified. Explicit initialization
    /// requires consistent initial values for every capacitor and inductor.
    pub fn new(
        branches: Vec<DcBranch>,
        initial: Option<&InitialConditions>,
    ) -> Result<Self, Diagnostic> {
        Self::initialize_at(
            branches,
            initial,
            0.0,
            &std::collections::HashMap::new(),
            None,
            None,
        )
    }

    fn initialize_at(
        branches: Vec<DcBranch>,
        initial: Option<&InitialConditions>,
        time: f64,
        previous_phases: &std::collections::HashMap<em_protocol::contract::Id, f64>,
        winding_constraints: Option<Vec<super::newton::InitialVoltageRow>>,
        reusable_layout: Option<std::sync::Arc<crate::topology::Layout>>,
    ) -> Result<Self, Diagnostic> {
        let profile = super::progress::InitializationProfile::begin();
        let layout = match reusable_layout {
            Some(layout) => layout,
            None => std::sync::Arc::new(crate::topology::Layout::compile(&branches)?),
        };
        let mut source_phases = std::collections::HashMap::new();
        let mut clocks = std::collections::HashMap::new();
        for b in &branches {
            if let Some((frequency, phase)) = b.element.source_clock() {
                let clock = b.clock_id();
                let description = (
                    b.positive.device,
                    frequency,
                    matches!(
                        b.element,
                        Element::AcShaft { .. } | Element::FieldAcShaft { .. }
                    ),
                );
                if let Some(old) = clocks.insert(clock, description)
                    && (old != description || !description.2)
                {
                    return Err(rejected(
                        "Conflicting source clock identity or shaft speeds",
                    ));
                }
                source_phases.insert(
                    clock,
                    previous_phases
                        .get(&clock)
                        .copied()
                        .unwrap_or_else(|| phase.rem_euclid(std::f64::consts::TAU)),
                );
            }
        }
        let point_started = super::progress::InitializationProfile::timer();
        let point = if let Some(initial) = initial {
            let dynamic_count = branches.iter().filter(|b| b.element.is_dynamic()).count();
            if initial.len() != dynamic_count {
                return Err(rejected(
                    "Initial storage must identify exactly every dynamic branch",
                ));
            }
            let voltage_rows = match winding_constraints {
                Some(rows) => rows,
                None => inductor_cutsets::prepare(&branches, &layout, initial, false)?.voltage_rows,
            };
            let evaluate = |branch: &DcBranch, values: &[f64]| {
                let mut e = evaluate_at_phase(branch, values, time, &source_phases)?;
                branch
                    .element
                    .constrain_storage(initial.get(&branch.id), values, &mut e)
                    .map_err(|mut error| {
                        error.reason = format!(
                            "{}; branch={:?}, ports={:?}/{:?}, model={:?}, initial={:?}",
                            error.reason,
                            branch.id,
                            branch.positive,
                            branch.negative,
                            branch.element,
                            initial.get(&branch.id)
                        );
                        error
                    })?;
                Ok(e)
            };
            if !voltage_rows.is_empty() || branches.iter().any(|b| b.element.is_nonlinear()) {
                super::newton::solve_boundary(
                    &branches,
                    time,
                    initial,
                    &layout,
                    &voltage_rows,
                    evaluate,
                )
            } else {
                dc::solve_compiled(&branches, time, &layout, |b| {
                    evaluate(b, &vec![0.0; b.element.unknown_count()])
                })
            }
            .map_err(|failure| {
                crate::topology::voltage_loop::explain(
                    failure,
                    &branches,
                    Some(initial),
                    &source_phases,
                )
            })?
        } else {
            dc::equilibrium(&branches, &layout)?
        };
        if let (Some(profile), Some(started)) = (profile, point_started) {
            profile.report_point(started, branches.len());
        }
        let stored_joules = point.branches.iter().map(|b| b.stored_joules).sum();
        let energy = EnergyLedger {
            initial_stored_joules: stored_joules,
            stored_joules,
            ..EnergyLedger::default()
        };
        if !energy.is_finite() {
            return Err(rejected("Non-finite initial storage"));
        }
        let measurements = Measurements::new(time, branches.len());
        Ok(Self {
            branches: std::sync::Arc::new(branches),
            game_interval: false,
            solve_budget: Default::default(),
            opening_pulses: Vec::new(),
            broadcast: Default::default(),
            harmonic: Default::default(),
            qualification: Default::default(),
            linear_plan: Default::default(),
            newton_plan: Default::default(),
            plans: Default::default(),
            prior_units: None,
            layout,
            accepted: AcceptedState {
                integration_budget: Default::default(),
                envelope: None,
                time_seconds: time,
                operating_point: point.into(),
                energy,
                measurements,
                sampler: Default::default(),
                source_phases,
            },
        })
    }

    pub(crate) fn protection_triggered(&self, i: usize, point: &dc::BranchOperatingPoint) -> bool {
        self.protection_margin(i, point)
            .is_some_and(|margin| margin >= 0.0)
    }

    pub(crate) fn protection_margin(
        &self,
        i: usize,
        point: &dc::BranchOperatingPoint,
    ) -> Option<f64> {
        let element = &self.branches[i].element;
        if let Some(margin) = element.relay_margin(point.voltage) {
            return Some(margin);
        }
        let (_, row) = element.thermal_node()?;
        element.thermal_protection_margin(point.local_values[row], point.voltage, point.current)
    }

    pub fn accepted(&self) -> &AcceptedState {
        &self.accepted
    }

    pub(crate) fn record_opening_pulses(&mut self) {
        let seconds = self.accepted.time_seconds - self.accepted.measurements.window_start;
        for pulse in self.opening_pulses.drain(..) {
            pulse.record(&self.layout, &mut self.accepted.measurements, seconds);
        }
    }

    pub(crate) fn trial_seed(&self, seed: Option<&AcceptedState>) -> Self {
        let seed = seed.unwrap_or(&self.accepted);
        let measurements = seed.measurements.trial_window(seed.time_seconds);
        Self {
            branches: self.branches.clone(),
            game_interval: self.game_interval,
            solve_budget: self.solve_budget,
            opening_pulses: self.opening_pulses.clone(),
            broadcast: self.broadcast.clone(),
            harmonic: self.harmonic.clone(),
            qualification: self.qualification.clone(),
            linear_plan: self.linear_plan.clone(),
            newton_plan: self.newton_plan.clone(),
            plans: self.plans.clone(),
            prior_units: self.prior_units.clone(),
            layout: self.layout.clone(),
            accepted: AcceptedState {
                integration_budget: seed.integration_budget.clone(),
                envelope: seed.envelope.clone(),
                time_seconds: seed.time_seconds,
                operating_point: seed.operating_point.clone(),
                energy: seed.energy,
                measurements,
                sampler: seed.sampler.candidate(),
                source_phases: seed.source_phases.clone(),
            },
        }
    }

    /// Symbolic layout depends on terminal bindings, sparsity and state rows.
    /// Numeric plans have separate keys and must never inherit this weaker check.
    fn same_layout(previous: &[DcBranch], branches: &[DcBranch]) -> bool {
        branches.len() == previous.len()
            && branches.iter().zip(previous.iter()).all(|(next, old)| {
                next.id == old.id
                    && next.ports().eq(old.ports())
                    && std::mem::discriminant(&next.element) == std::mem::discriminant(&old.element)
                    && next.element.unknown_count() == old.element.unknown_count()
                    && next.element.shunt_conductance().is_some()
                        == old.element.shunt_conductance().is_some()
                    && (!crate::topology::passive::enabled()
                        || matches!(next.element, Element::DcVoltageSource { volts: 0.0 })
                            == matches!(old.element, Element::DcVoltageSource { volts: 0.0 }))
                    && next.element.fixed_resistance_thermal_row()
                        == old.element.fixed_resistance_thermal_row()
                    && next.element.internal_state() == old.element.internal_state()
                    && next.element.electrical_edges() == old.element.electrical_edges()
            })
    }

    /// Preserve charge and flux in a parameter candidate and book the resulting energy change as
    /// external boundary work.
    pub(crate) fn with_parameters(
        &self,
        changes: &[(em_protocol::contract::Id, Element)],
    ) -> Result<Self, Diagnostic> {
        let mut branches = self.branches.as_ref().clone();
        let mut seen = std::collections::HashSet::new();
        for &(id, ref element) in changes {
            element.validate()?;
            if !seen.insert(id) {
                return Err(rejected("Duplicate parameter target"));
            }
            let branch = branches
                .iter_mut()
                .find(|b| b.id == id)
                .ok_or_else(|| rejected("Unknown parameter target"))?;
            if !branch.element.same_kind(&element) {
                return Err(rejected(
                    "Model replacement requires a topology transaction",
                ));
            }
            if matches!((&branch.element, element),
                (Element::SineVoltageSource { phase: old, .. }, Element::SineVoltageSource { phase: new, .. }) if old != new)
            {
                return Err(rejected(
                    "Changing initial phase requires an explicit phase reset command",
                ));
            }
            branch.element = element.clone();
        }
        // A parameter transaction may repeat already prescribed values. Its
        // revision still advances, but the accepted orbit and phase bins remain
        // valid. Start a fresh output window as for any parameter transaction.
        if branches == *self.branches {
            return Ok(self.trial_seed(None));
        }
        self.rebuild_boundary(branches, true, false)
    }

    /// Only an acknowledged protection boundary may switch retained relay contacts,
    /// dissipate destroyed storage and drop disconnected scope channels.
    pub(crate) fn with_protection(&self, branches: Vec<DcBranch>) -> Result<Self, Diagnostic> {
        self.rebuild(branches, BoundaryEdit::Protection)
    }

    pub(crate) fn rebuild_boundary(
        &self,
        branches: Vec<DcBranch>,
        allow_parameter_work: bool,
        export_removed_energy: bool,
    ) -> Result<Self, Diagnostic> {
        self.rebuild(
            branches,
            BoundaryEdit::Circuit {
                allow_parameter_work,
                export_removed_energy,
            },
        )
    }

    pub(crate) fn exchange_capacitor_energy(
        &self,
        id: em_protocol::contract::Id,
        delta: f64,
        maximum: f64,
    ) -> Result<Self, Diagnostic> {
        let index = self
            .branches
            .iter()
            .position(|b| b.id == id)
            .ok_or_else(|| rejected("Unknown external energy buffer"))?;
        let Element::Capacitor { farads } = self.branches[index].element else {
            return Err(rejected(
                "External energy exchange requires a capacitor buffer",
            ));
        };
        let point = &self.accepted.operating_point.branches[index];
        let next = point.stored_joules + delta;
        if !delta.is_finite()
            || !maximum.is_finite()
            || maximum <= 0.0
            || next < 0.0
            || next > maximum
            || point.voltage < 0.0
        {
            return Err(rejected("External energy buffer bounds exceeded"));
        }
        let charge = (2.0 * farads * next).sqrt();
        let mut candidate = self.rebuild(
            self.branches.as_ref().clone(),
            BoundaryEdit::ExternalCharge(id, charge),
        )?;
        candidate.accepted.energy.parameter_work_joules =
            self.accepted.energy.parameter_work_joules;
        if delta >= 0.0 {
            candidate.accepted.energy.source_supplied_joules += delta;
        } else {
            candidate.accepted.energy.source_absorbed_joules -= delta;
        }
        if !candidate.accepted.energy.is_finite() {
            return Err(rejected("Non-finite external energy ledger"));
        }
        Ok(candidate)
    }

    fn rebuild(&self, mut branches: Vec<DcBranch>, edit: BoundaryEdit) -> Result<Self, Diagnostic> {
        let protection = matches!(edit, BoundaryEdit::Protection);
        let (allow_parameter_work, export_removed_energy, override_charge) = match edit {
            BoundaryEdit::Circuit {
                allow_parameter_work,
                export_removed_energy,
            } => (allow_parameter_work, export_removed_energy, None),
            BoundaryEdit::ExternalCharge(id, charge) => (true, false, Some((id, charge))),
            BoundaryEdit::Protection => (false, true, None),
        };
        for branch in &mut branches {
            if !protection
                && let Element::Relay { ref mut active, .. } = branch.element
                && let Some(old) = self
                    .layout
                    .branch_indices
                    .get(&branch.id)
                    .map(|&i| &self.branches[i])
                && let Element::Relay {
                    active: previous, ..
                } = old.element
            {
                *active = previous;
            }
        }
        for branch in &branches {
            branch.element.validate()?;
        }
        let can_reuse_layout = Self::same_layout(&self.branches, &branches);
        let layout = if can_reuse_layout {
            self.layout.clone()
        } else {
            let mut next = crate::topology::Layout::compile(&branches)?;
            // Opening a contact changes connectivity, so rebuild the layout.
            // Keep the bounded response cache across repeated switching of
            // the same devices. Each lookup still checks the complete matrix
            // key including contact state, terminal order and row mappings.
            if protection
                && branches.len() == self.branches.len()
                && branches
                    .iter()
                    .zip(self.branches.iter())
                    .all(|(a, b)| a.id == b.id && a.ports().eq(b.ports()))
            {
                next.port_cache = self.layout.port_cache.clone();
            }
            std::sync::Arc::new(next)
        };
        let mut opening_loss_joules = 0.0;
        let mut storage = InitialConditions::new();
        let mut merged_tracks = std::collections::HashSet::new();
        let mut expected_storage = 0.0;
        let mut changed_storage_parameter = false;
        for branch in &branches {
            let previous = self.layout.branch_indices.get(&branch.id).map(|&i| {
                (
                    &self.branches[i].element,
                    self.accepted.operating_point.branches[i]
                        .local_values
                        .as_slice(),
                )
            });
            // Combine heat from the old potentiometer's 0→1 and 1→2 segments in the tapped track,
            // which retains the first identity.
            if let Element::TappedWire(track) = branch.element
                && let [wiper] = branch.additional_ports.as_slice()
                && track.ports == 3
                && branch.positive.device == wiper.device
                && branch.negative.device == wiper.device
                && (
                    branch.positive.terminal,
                    wiper.terminal,
                    branch.negative.terminal,
                ) == (0, 1, 2)
                && let Some(&first) = self.layout.branch_indices.get(&branch.id)
                && matches!(self.branches[first].element, Element::ThermalResistor(_))
                && self.branches[first].positive == branch.positive
                && self.branches[first].negative == *wiper
            {
                let second = self
                    .branches
                    .iter()
                    .position(|old| {
                        old.positive == *wiper
                            && old.negative == branch.negative
                            && matches!(old.element, Element::ThermalResistor(_))
                            && !layout.branch_indices.contains_key(&old.id)
                    })
                    .ok_or_else(|| {
                        rejected("Missing thermal segment during potentiometer migration")
                    })?;
                let points = &self.accepted.operating_point.branches;
                let heat = points[first].stored_joules + points[second].stored_joules;
                let rise = heat / track.thermal.heat_capacity_joules_per_kelvin;
                storage.insert(
                    branch.id,
                    crate::state::InitialStorage::TemperatureRiseKelvin(rise),
                );
                expected_storage += heat;
                merged_tracks.insert(self.branches[second].id);
                continue;
            }
            let charge = override_charge
                .filter(|(id, _)| *id == branch.id)
                .map(|(_, value)| value);
            if let Some((initial, joules, changed)) =
                branch
                    .element
                    .transfer_storage(previous, allow_parameter_work, charge)?
            {
                storage.insert(branch.id, initial);
                expected_storage += joules;
                changed_storage_parameter |= changed;
            }
        }
        let mut removed = 0.0;
        for old in &self.accepted.operating_point.branches {
            if !layout.branch_indices.contains_key(&old.id)
                && !merged_tracks.contains(&old.id)
                && old.stored_joules != 0.0
            {
                if !export_removed_energy {
                    return Err(rejected(
                        "Removing stored energy requires an explicit destination",
                    ));
                }
                removed += old.stored_joules;
            }
        }
        let cuts = inductor_cutsets::prepare(&branches, &layout, &storage, !can_reuse_layout)?;
        for (id, flux) in cuts.transferred_fluxes {
            storage.insert(id, flux);
        }
        for (id, joules) in cuts.insulation_heat {
            let Some(crate::state::InitialStorage::TemperatureRiseKelvin(rise)) =
                storage.get_mut(&id)
            else {
                return Err(rejected("Missing insulation heat state at opening"));
            };
            let branch = &branches[layout.branch_indices[&id]];
            let (body, _) = branch.element.thermal_node().unwrap();
            *rise += joules / body.heat_capacity_joules_per_kelvin;
        }
        expected_storage -= cuts.opening_loss_joules;
        opening_loss_joules += cuts.opening_loss_joules;
        let mut candidate = Self::initialize_at(
            branches,
            Some(&storage),
            self.accepted.time_seconds,
            &self.accepted.source_phases,
            Some(cuts.voltage_rows),
            Some(layout),
        )?;
        if candidate.layout.references.len() > 1 && self.plans.get().is_some() {
            candidate.prior_units = Some(self.plans.clone());
        }
        if let Some(routes) = self
            .broadcast
            .get()
            .and_then(|r| r.rebind(&self.branches, &candidate.branches))
        {
            let _ = candidate.broadcast.set(routes);
        }
        let previous = self.accepted.energy.stored_joules;
        let next = candidate.accepted.energy.stored_joules;
        if !expected_storage.is_finite()
            || !removed.is_finite()
            || (expected_storage - next).abs()
                > 1e-12 + 1e-9 * expected_storage.abs().max(next.abs())
        {
            return Err(rejected(&format!(
                "Circuit edit failed charge/flux storage consistency: expected={expected_storage:e} J, actual={next:e} J, removed={removed:e} J"
            )));
        }
        candidate.opening_pulses.clone_from(&self.opening_pulses);
        candidate.opening_pulses.extend(cuts.pulses);
        candidate.accepted.energy = self.accepted.energy;
        candidate.accepted.energy.stored_joules = next;
        if protection {
            candidate.accepted.energy.dissipated_joules += removed;
        } else {
            candidate.accepted.energy.removed_joules += removed;
        }
        candidate.accepted.energy.dissipated_joules += opening_loss_joules;
        if allow_parameter_work && changed_storage_parameter {
            candidate.accepted.energy.parameter_work_joules +=
                next - previous + removed + opening_loss_joules;
        } else if (previous - removed - opening_loss_joules - next).abs()
            > 1e-12 + 1e-9 * previous.abs().max(next.abs())
        {
            return Err(rejected(
                "Topology edit changed retained storage without external work",
            ));
        }
        if !candidate.accepted.energy.is_finite() {
            return Err(rejected("Non-finite circuit edit energy ledger"));
        }
        // Rotor speed feeds back into the speed EMFs on the tick after startup.
        // Keep measuring successive zero crossings across this mechanical update.
        // A wiring or source change still starts a new observation history.
        let mut resistance_changed = false;
        let continuous_inputs = override_charge.is_none()
            && self.branches.len() == candidate.branches.len()
            && candidate.branches.iter().all(|next| {
                self.layout.branch_indices.get(&next.id).is_some_and(|&index| {
                    let old = &self.branches[index];
                    if !old.ports().eq(next.ports()) { return false; }
                    if matches!((&old.element, &next.element),
                        (Element::Resistor { .. }, Element::Resistor { .. })) {
                        resistance_changed |= old.element != next.element;
                        return true;
                    }
                    old.element == next.element
                        || matches!((&old.element, &next.element),
                            (Element::FieldShaft { k: a, .. }, Element::FieldShaft { k: b, .. }) if a == b)
                })
            });
        for (i, branch) in candidate.branches.iter().enumerate() {
            if let Some(old) = self.layout.branch_indices.get(&branch.id).copied() {
                candidate.accepted.measurements.branches[i] =
                    self.accepted.measurements.branches[old].clone();
                // A boundary edit can change waveform and phase even when branch identity is
                // retained.
                // Axle position can change rail resistance on every tick. Retain measured
                // zero crossings where the accepted terminal waveform remains continuous.
                let previous = self.accepted.operating_point.branches[old].voltage;
                let next = candidate.accepted.operating_point.branches[i].voltage;
                if !continuous_inputs
                    || resistance_changed
                        && (next - previous).abs() > 1e-6 + 0.01 * next.abs().max(previous.abs())
                {
                    candidate.accepted.measurements.branches[i].periodicity = Default::default();
                }
            }
        }
        candidate
            .accepted
            .measurements
            .reset_window(self.accepted.time_seconds);
        let mut sampler = self.accepted.sampler.clone();
        if !protection {
            for s in sampler.channels.iter().filter(|s| !s.channel.voltmeter()) {
                candidate.validate_probes(std::slice::from_ref(&s.channel))?;
            }
        }
        sampler.channels.retain(|s| {
            (!protection && !s.channel.voltmeter())
                || candidate
                    .validate_probes(std::slice::from_ref(&s.channel))
                    .is_ok()
        });
        candidate.accepted.sampler = sampler;
        candidate.accepted.sampler.reset_output();
        Ok(candidate)
    }

    pub(crate) fn validate_probes(
        &self,
        channels: &[em_protocol::contract::WaveformChannel],
    ) -> Result<(), Diagnostic> {
        let layout = &self.layout;
        for channel in channels {
            let a = layout
                .components
                .get(&channel.positive)
                .ok_or_else(|| rejected("Unknown positive waveform terminal"))?;
            let b = layout
                .components
                .get(&channel.negative)
                .ok_or_else(|| rejected("Unknown negative waveform terminal"))?;
            if a != b {
                return Err(rejected(
                    "Waveform voltage across floating islands is undefined",
                ));
            }
        }
        Ok(())
    }

    /// Limit step size so full and half steps cannot both sample a fast AC source as a constant.
    pub(crate) fn has_radio(&self) -> bool {
        self.branches
            .iter()
            .any(|b| matches!(b.element, Element::Broadcast(ref s) if s.frequency().is_some()))
    }

    /// Resolve the initial storage slope before an implicit step can damp a switch transient.
    pub(crate) fn storage_step_limit(&self, accuracy: Accuracy, fractional_change: f64) -> f64 {
        let mut limit = f64::INFINITY;
        for (branch, point) in self
            .branches
            .iter()
            .zip(&self.accepted.operating_point.branches)
        {
            let mut bound = |value: f64, rate: f64, floor: f64| {
                if rate != 0.0 {
                    limit = limit.min((floor + fractional_change * value.abs()) / rate.abs());
                }
            };
            match branch.element {
                Element::Capacitor { farads } => {
                    bound(point.voltage, point.current / farads, accuracy.voltage)
                }
                Element::Inductor { henries } => {
                    bound(point.current, point.voltage / henries, accuracy.current)
                }
                Element::Windings(model) => {
                    let values = &point.local_values;
                    let (primary, secondary) = model.currents(
                        point.voltage - model.primary_ohms * values[2],
                        values[3] - values[5] - model.secondary_ohms * values[4],
                    );
                    bound(values[2], primary, accuracy.current);
                    bound(values[4], secondary, accuracy.current);
                }
                _ => {}
            }
        }
        limit.max(accuracy.minimum_step)
    }

    pub(crate) fn source_step_limit(&self) -> f64 {
        let impulse = self
            .branches
            .iter()
            .filter_map(|branch| {
                if let Element::RadioTransmitter { ref audio, .. } = branch.element {
                    let now = self.accepted.time_seconds;
                    if now < audio.start {
                        return Some(audio.start - now);
                    }
                    if now < audio.start + 800.0 * audio.step {
                        return Some(audio.step / 4.0);
                    }
                }
                if let Element::Audio(ref model) = branch.element {
                    let now = self.accepted.time_seconds;
                    if now < model.start {
                        return Some(model.start - now);
                    }
                    if now < model.start + 800.0 * model.step {
                        return Some(model.step / 4.0);
                    }
                    return None;
                }
                if let Element::Impulse {
                    start,
                    rise,
                    fall,
                    duration,
                    ..
                } = branch.element
                {
                    let now = self.accepted.time_seconds;
                    if now < start {
                        Some(start - now)
                    } else if now < start + duration {
                        Some(
                            (if now < start + 20.0 * fall {
                                rise / 8.0
                            } else {
                                duration / 256.0
                            })
                            .min(start + duration - now),
                        )
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .fold(f64::INFINITY, f64::min);
        self.branches
            .iter()
            .enumerate()
            .filter_map(|(i, b)| {
                if matches!(b.element, Element::Broadcast(_)) {
                    return None;
                }
                b.element.source_clock().and_then(|(frequency, _)| {
                    if frequency != 0.0 {
                        // Limit cancellation error between opposite half cycles
                        // when computing the mean current of a sine-fed bridge.
                        let count = if self.layout.game_observations.sine_rectifier
                            && !radau::reference_replay()
                        {
                            64.0
                        } else if matches!(b.element, Element::Mixer { .. })
                            && !radau::reference_replay()
                            && self
                                .layout
                                .game_observations
                                .mixer_drives
                                .values()
                                .any(|&j| j == i)
                            && self
                                .accepted
                                .integration_budget
                                .radio_prediction
                                .as_ref()
                                .is_some_and(|p| {
                                    p.smooth
                                        && p.end == self.accepted.time_seconds
                                        && (self.accepted.integration_budget.end_seconds - p.end)
                                            * frequency.abs()
                                            >= 2.0 + 1.0 / game::CARRIER_SAMPLES
                                })
                        {
                            game::CARRIER_SAMPLES
                        } else {
                            32.0
                        };
                        Some(1.0 / (frequency.abs() * count))
                    } else {
                        None
                    }
                })
            })
            .fold(impulse, f64::min)
            .min(
                self.plans
                    .get()
                    .and_then(|p| p.bridge.as_ref())
                    .filter(|_| {
                        radau::reference_replay()
                            && self.game_interval
                            && self.accepted.sampler.channels.is_empty()
                    })
                    .map_or(f64::INFINITY, |bridge| bridge.initial_step_limit(self)),
            )
    }

    /// Reuse algebraic equilibrium only for the listed static models. Recompute after topology or
    /// parameter changes.
    pub(crate) fn first_thermal_crossing(&self, seed: &AcceptedState, end: f64) -> Option<f64> {
        if !self.constant_electrical() {
            return None;
        }
        self.layout
            .region
            .protection_branches
            .iter()
            .filter_map(|&i| {
                let b = &self.branches[i];
                let p = &seed.operating_point.branches[i];
                let (m, row) = b.element.thermal_node()?;
                let rise = m.trip_kelvin? - m.ambient_kelvin - p.local_values[row];
                let cooling = m.conductance_watts_per_kelvin;
                let net = fixed_heating_watts(&b.element, p) - cooling * p.local_values[row];
                // Positive net heating decreases monotonically towards zero.
                // Skip the logarithm only if even its initial slope falls short.
                if rise <= 0.0
                    || net <= cooling * rise
                    || product_over(
                        net,
                        end - seed.time_seconds,
                        m.heat_capacity_joules_per_kelvin,
                    ) < rise * (1.0 - 1e-12)
                {
                    return None;
                }
                let fraction = cooling * rise / net;
                let seconds = if fraction == 0.0 {
                    rise / net * m.heat_capacity_joules_per_kelvin
                } else {
                    -(-fraction).ln_1p() / fraction
                        * (rise / net)
                        * m.heat_capacity_joules_per_kelvin
                };
                let t = seed.time_seconds + seconds;
                (t.is_finite() && t > seed.time_seconds && t <= end).then_some(t)
            })
            .min_by(f64::total_cmp)
    }

    /// Zero crossings do not qualify. Every source must be identically zero
    /// and every electrical coordinate, including internal storage, at rest.
    /// Thermal nodes can still cool and source clocks must still advance.
    pub(crate) fn electrically_idle(&self) -> bool {
        self.branches
            .iter()
            .zip(&self.accepted.operating_point.branches)
            .all(|(b, p)| {
                let thermal = match b.element {
                    Element::SineVoltageSource {
                        peak: 0.0,
                        offset: 0.0,
                        ..
                    }
                    | Element::DcVoltageSource { volts: 0.0 }
                    | Element::AcShaft { omega: 0.0, .. }
                    | Element::Resistor { .. }
                    | Element::Meter { .. }
                    | Element::Windings(_)
                    | Element::IdealTransformer { .. }
                    // These radio ports are homogeneous at zero supply and
                    // zero signal, including a mixer at any carrier phase.
                    | Element::ControlledGain { .. }
                    | Element::AntennaPair { .. }
                    | Element::Mixer { .. }
                    | Element::Diode { .. }
                    | Element::Inductor { .. }
                    | Element::Capacitor { .. }
                    | Element::Regulator(_) => None,
                    Element::ThermalResistor(_)
                    | Element::TappedWire(_)
                    | Element::Insulation(_)
                    | Element::Rectifier(_) => b.element.thermal_node().map(|(_, row)| row),
                    _ => return false,
                };
                p.local_values
                    .iter()
                    .enumerate()
                    .all(|(row, &x)| x == 0.0 || Some(row) == thermal)
            })
    }

    // Static eligibility is also used by the descriptor assembler. Keep
    // state-dependent equilibrium separate: a later edit still needs all
    // charge and flux rows, even if the previous derivatives vanished.
    pub(crate) fn dc_equilibrium(&self) -> bool {
        self.layout.clock_branches.is_empty()
            && self
                .branches
                .iter()
                .zip(&self.accepted.operating_point.branches)
                .all(|(b, point)| match b.element {
                    Element::Capacitor { .. } => point.current == 0.,
                    Element::Inductor { .. } => point.voltage == 0.,
                    Element::Windings(w) => {
                        let residual = w.residual(&point.local_values);
                        residual[2] == 0. && residual[4] == 0.
                    }
                    Element::IdealTransformer { .. } => true,
                    _ => Self::static_dc_branch(b),
                })
    }

    pub(crate) fn constant_electrical(&self) -> bool {
        self.branches.iter().all(Self::static_dc_branch)
    }

    fn static_dc_branch(b: &DcBranch) -> bool {
        match b.element {
            Element::Resistor { .. } | Element::DcVoltageSource { .. } | Element::Meter { .. } => {
                true
            }
            // At a consistent DC operating point neither junction law feeds
            // temperature back into the electrical equations. Their heat and
            // earliest trip can therefore be advanced analytically.
            Element::Rectifier(_) | Element::Insulation(_) => true,
            Element::ThermalResistor(model) => model.coefficient_per_kelvin == 0.0,
            Element::TappedWire(model) => model.thermal.coefficient_per_kelvin == 0.0,
            _ => false,
        }
    }

    async fn constant_trial(self, end: f64, gameplay: bool) -> Result<Trial, super::SolveError> {
        let seconds = end - self.accepted.time_seconds;
        if !seconds.is_finite() || seconds <= 0.0 {
            return Err(super::permanent(
                "Step end must advance finite physical time",
            ));
        }
        let compact = gameplay
            && self.accepted.sampler.channels.is_empty()
            && self.branches.iter().all(|b| {
                matches!(
                    b.element,
                    Element::Resistor { .. }
                        | Element::DcVoltageSource { .. }
                        | Element::Meter { .. }
                )
            });
        let phases = if self.layout.clock_branches.is_empty() {
            None
        } else {
            Some(self.phases_after(&self.accepted, seconds).await?)
        };
        let mut candidate = self.accepted;
        if let Some(phases) = phases {
            candidate.source_phases = phases;
        }
        if !candidate.sampler.channels.is_empty() {
            let curves = candidate
                .sampler
                .channels
                .iter()
                .map(|channel| {
                    let value = crate::observation::waveform::probe(
                        &channel.channel,
                        &candidate.operating_point,
                    )?;
                    Ok::<_, Diagnostic>((value, value, f64::INFINITY))
                })
                .collect::<Result<Vec<_>, _>>()?;
            candidate
                .sampler
                .analytic_interval(candidate.time_seconds, end, &curves)
                .await?;
        }
        candidate.energy.stored_joules = 0.0;
        let mut account = |model: &DcBranch,
                           point: &dc::BranchOperatingPoint,
                           moments: &mut crate::observation::BranchMoments|
         -> Result<(), Diagnostic> {
            candidate.energy.stored_joules += point.stored_joules;
            // Only the constant signal used for metering may be compact. Keep
            // the algebraic endpoint, dissipated heat and signed work in f64.
            if compact
                && let Element::Resistor { ohms } = model.element
                && let Some(signal) = compact_resistor(point, ohms)
            {
                moments.integrate_constant(point, signal, seconds)?;
            } else {
                moments.integrate(point, point, seconds)?;
            }
            candidate.energy.dissipated_joules += seconds * point.dissipated_watts;
            if matches!(model.element, Element::DcVoltageSource { .. }) {
                candidate
                    .energy
                    .integrate_external_power(point.absorbed_watts, seconds);
            }
            Ok(())
        };
        // Keep immutable DC voltages and branch vectors shared with the accepted
        // state. Meter quadrature and signed energy still belong to this trial.
        if self.layout.region.protection_branches.is_empty() {
            for ((model, point), moments) in self
                .branches
                .iter()
                .zip(&candidate.operating_point.branches)
                .zip(&mut candidate.measurements.branches)
            {
                super::cooperative::checkpoint().await;
                account(model, point, moments)?;
            }
        } else {
            for ((model, point), moments) in self
                .branches
                .iter()
                .zip(&mut std::sync::Arc::make_mut(&mut candidate.operating_point).branches)
                .zip(&mut candidate.measurements.branches)
            {
                super::cooperative::checkpoint().await;
                // Fixed electrical coefficients give constant Joule input and a monotone
                // temperature trajectory. The session localizes a crossed threshold on this curve.
                let endpoint_cooling = if let Some((m, row)) = model.element.thermal_node() {
                    let g = m.conductance_watts_per_kelvin;
                    let capacity = m.heat_capacity_joules_per_kelvin;
                    let initial = point.local_values[row];
                    let power = fixed_heating_watts(&model.element, point);
                    let x = product_over(g, seconds, capacity);
                    let response = crate::model::thermal::ThermalResponse::at(x);
                    let heating = if x <= 1.0 {
                        product_over(power, seconds, capacity) * response.mean_decay
                    } else {
                        (power / g) * response.change
                    };
                    let final_rise = initial * response.decay + heating;
                    point.local_values[row] = final_rise;
                    point.stored_joules = capacity * final_rise;
                    let initial_cooling = if x <= 1.0 {
                        g * (initial * response.mean_decay)
                    } else {
                        product_over(capacity, initial, seconds) * response.change
                    };
                    point.dissipated_watts = initial_cooling + power * response.mean_change;
                    let endpoint = g * final_rise;
                    if !endpoint.is_finite() || !final_rise.is_finite() {
                        return Err(rejected("Non-finite analytic thermal endpoint").into());
                    }
                    Some(endpoint)
                } else {
                    None
                };
                account(model, point, moments)?;
                if let Some(watts) = endpoint_cooling {
                    point.dissipated_watts = watts;
                }
            }
        }
        if !candidate.energy.is_finite() {
            return Err(rejected("Non-finite constant DC energy ledger").into());
        }
        candidate.time_seconds = end;
        super::progress::fast_trial();
        Ok(Trial::single(candidate, 0.0))
    }

    async fn refine_local(
        self,
        end: f64,
        accuracy: Accuracy,
        heavy: bool,
        world_tick: bool,
    ) -> Result<Trial, super::SolveError> {
        if self.constant_electrical() {
            return self
                .constant_trial(end, world_tick && accuracy.gameplay())
                .await;
        }
        let start = self.accepted.time_seconds;
        let middle = start + (end - start) * 0.5;
        if middle <= start || middle >= end {
            return Err(super::permanent(
                "Step cannot be bisected at floating-point resolution",
            ));
        }
        // Small slow domains can use the coupled sparse solve. Large, sample-limited systems use
        // the general path.
        if world_tick && accuracy.gameplay() && self.supports_game_stage() {
            return self.game_stage(end, accuracy).await;
        }
        let open_bridge = self.accepted.sampler.channels.is_empty()
            && self.plans.get().is_some_and(|plans| plans.open_bridge);
        if open_bridge
            && heavy
            && let Some(binding) = self.plans.get().and_then(|p| p.bridge.as_ref())
            && end - start > binding.initial_step_limit(&self).max(accuracy.minimum_step)
        {
            return Err(super::SolveError::Subdivide(rejected(
                "Resolve initial bridge winding transient",
            )));
        }
        let linear_storage = self.linear_storage_plan().await?.is_some();
        if (linear_storage || heavy && radau::enabled(open_bridge))
            && self.layout.size <= radau::stage_limit()
            && !self.constant_electrical()
            && self.branches.iter().all(|b| {
                !matches!(
                    b.element,
                    Element::Broadcast(_)
                        | Element::Impulse { .. }
                        | Element::Audio(_)
                        | Element::RadioTransmitter { .. }
                        | Element::Arc(_)
                )
            })
        {
            match self.radau_pair(end, middle, accuracy).await {
                Ok(trial) => return Ok(trial),
                Err(e @ super::SolveError::Subdivide(_)) => return Err(e),
                Err(e) if e.retryable() && (radau::reference_replay() || linear_storage) => {
                    return Err(e);
                }
                Err(e) if e.retryable() => super::progress::radau_fallback(),
                Err(e) => return Err(e),
            }
        }
        self.backward_euler_trial(end, accuracy, heavy).await
    }

    pub(crate) async fn backward_euler_trial(
        &self,
        end: f64,
        accuracy: Accuracy,
        heavy: bool,
    ) -> Result<Trial, super::SolveError> {
        let start = self.accepted.time_seconds;
        let middle = start + (end - start) * 0.5;
        if middle <= start
            || middle >= end
            || (accuracy.gameplay() && end <= start + accuracy.minimum_step)
        {
            return self.refine_step_floor(end, accuracy).await;
        }
        let (full, (half, refined)) = super::cooperative::trajectories(
            heavy,
            async {
                super::progress::refinement(1);
                self.trial_async(end).await
            },
            async {
                super::progress::refinement(2);
                let half = self.trial_async(middle).await?;
                super::progress::refinement(2);
                let refined = self.trial_from(&half, end).await?;
                Ok((half, refined))
            },
        )
        .await?;
        let error = self
            .refinement_error(
                &self.accepted,
                &full,
                &refined,
                accuracy,
                false,
                end - start,
            )
            .await?;
        if error > 1.0 {
            super::progress::refinement(4);
            // A stiff decaying mode can leave a full backward Euler step far from a settled
            // half-step result. Check four quarter steps before reducing the interval.
            let first = self.accepted.time_seconds + (end - self.accepted.time_seconds) * 0.25;
            let third = middle + (end - middle) * 0.5;
            if first > self.accepted.time_seconds && first < middle && third > middle && third < end
            {
                let (quarter, second, third, finer) = super::progress::timed_trajectory(2, async {
                    super::progress::refinement(3);
                    let quarter = self.trial_async(first).await?;
                    super::progress::refinement(3);
                    let second = self.trial_from(&quarter, middle).await?;
                    super::progress::refinement(3);
                    let third = self.trial_from(&second, third).await?;
                    super::progress::refinement(3);
                    let finer = self.trial_from(&third, end).await?;
                    Ok::<_, super::SolveError>((quarter, second, third, finer))
                })
                .await?;
                let finer_error = self
                    .refinement_error(
                        &self.accepted,
                        &refined,
                        &finer,
                        accuracy,
                        false,
                        end - start,
                    )
                    .await?;
                if finer_error <= 1.0 {
                    return Ok(Trial {
                        end: finer,
                        intermediate: vec![quarter, second, third],
                        error: finer_error,
                        recovered_with_quarters: true,
                        retry_boundary: None,
                        game_stage: false,
                    });
                }
            }
        }
        Ok(Trial {
            end: refined,
            intermediate: vec![half],
            error,
            recovered_with_quarters: false,
            retry_boundary: None,
            game_stage: false,
        })
    }

    async fn refine_step_floor(
        &self,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Trial, super::SolveError> {
        let origin = self.accepted.time_seconds;
        let duration = end - origin;
        let sample = self.accepted.sampler.sample_at_end(origin, end)?;
        // A source reconnected to a rectifier's junction capacitance can
        // also have a boundary layer shorter than an absolute clock ulp.
        let observations = &self.layout.game_observations;
        let bridge = observations.sine_rectifier
            || (observations.magnetic_bridge
                && self.branches.iter().all(|b| {
                    matches!(
                        b.element,
                        Element::Windings(_)
                            | Element::AcShaft { .. }
                            | Element::Meter { .. }
                            | Element::Capacitor { .. }
                            | Element::Rectifier(_)
                            | Element::ThermalResistor(_)
                            | Element::Resistor { .. }
                            | Element::Inductor { .. }
                    )
                }));
        // After a protection edit the choke can excite a fast electrical
        // transient even in a network with nonlinear loads. Keep phase-based
        // sources on the local clock. Arcs retain the paired-step path.
        let choke = self
            .layout
            .chokes
            .modes
            .iter()
            .any(|mode| self.underdamped_choke(mode))
            && !self
                .branches
                .iter()
                .any(|b| matches!(b.element, Element::Arc(_)));
        // At an interrupted winding the algebraic junction voltage may jump
        // even though the flux is continuous. Compare two full Radau trajectories
        // instead of extrapolating the old voltage through the discontinuity.
        let magnetic = observations.magnetic_bridge && bridge;
        if !magnetic && (bridge || choke) && accuracy.gameplay() && self.supports_game_stage() {
            if let Some(trial) = self.local_collocation_floor(end, accuracy).await? {
                return Ok(trial);
            }
        }
        let collocation = (magnetic || radau::reference_replay())
            && self.supports_game_stage()
            && self.layout.size <= radau::stage_limit()
            && !self
                .branches
                .iter()
                .any(|b| matches!(b.element, Element::Arc(_)));
        let method = if collocation {
            "Radau pair"
        } else {
            "backward Euler"
        };
        let time_at = |offset: f64| {
            if offset == duration {
                end
            } else {
                origin + offset
            }
        };
        let mut previous = None;
        let mut bracket = Vec::new();
        let mut unresolved = Vec::new();
        let paired_window = collocation && radau::reference_replay();
        let mut retries = 0;
        let mut left = 0.0;
        let mut step = duration;
        let mut peak_error = 0.0_f64;
        // Bound retries at one local offset independently of successful substeps.
        // Retain only the first protection bracket and the running integral.
        for _ in 0..4096 {
            if retries == 128 {
                break;
            }
            let right = (left + step).min(duration);
            let middle = left + (right - left) * 0.5;
            if middle <= left || middle >= right {
                break;
            }
            let seed = previous.as_ref().unwrap_or(&self.accepted);
            // At sub-clock resolution subtracting two accumulated moments
            // loses the entire increment. Compare fresh integrals and merge
            // only the accepted pair into the physical window.
            let mut local;
            let prefix = &seed.measurements;
            let seed = if left > 0. && collocation {
                local = seed.clone();
                local.measurements.reset_window(seed.time_seconds);
                &local
            } else {
                seed
            };
            let pair = async {
                let last_sample = if right == duration { sample } else { None };
                let (mut coarse, (half, mut fine)) = super::cooperative::trajectories(
                    true,
                    self.floor_substep(
                        seed,
                        time_at(right),
                        right - left,
                        last_sample,
                        collocation,
                    ),
                    async {
                        let half = self
                            .floor_substep(seed, time_at(middle), middle - left, None, collocation)
                            .await?;
                        let fine = self
                            .floor_substep(
                                &half,
                                time_at(right),
                                right - middle,
                                last_sample,
                                collocation,
                            )
                            .await?;
                        Ok((half, fine))
                    },
                )
                .await?;
                // The reference reads moments over a physical window, not over
                // each local offset that rounds to the same world timestamp.
                // Compare both accumulated quadratures from the same origin.
                // State, charge, flux and ledger checks still use the local seed.
                // Both trajectories start at the same accepted fine prefix.
                // Carrying a discarded coarse prefix would reintroduce its
                // old error on every retry, even as the next step tends to zero.
                if paired_window && left > 0. {
                    coarse.measurements.prepend_window(prefix)?;
                    fine.measurements.prepend_window(prefix)?;
                }
                let observed_seconds = if paired_window { right } else { right - left };
                let error = self
                    .refinement_error(
                        seed,
                        &coarse,
                        &fine,
                        accuracy,
                        collocation,
                        observed_seconds,
                    )
                    .await?;
                Ok::<_, super::SolveError>((half, fine, error))
            }
            .await;
            let (mut half, mut fine, error) = match pair {
                Ok(pair) => pair,
                Err(e) if e.retryable() => {
                    super::progress::rejected_step(
                        method,
                        seed.time_seconds,
                        right - left,
                        f64::NAN,
                        Some(&e.diagnostic().reason),
                    );
                    retries += 1;
                    step = (right - left) * 0.5;
                    continue;
                }
                Err(e) => return Err(e),
            };
            let factor = if error == 0.0 {
                2.0
            } else {
                (0.9 / error.sqrt()).clamp(0.2, 2.0)
            };
            step = (right - left) * factor;
            if error > 1.0 {
                super::progress::rejected_step(
                    method,
                    seed.time_seconds,
                    right - left,
                    error,
                    None,
                );
                retries += 1;
                continue;
            }
            retries = 0;
            if left > 0. && collocation {
                half.measurements.prepend_window(prefix)?;
                if !paired_window {
                    fine.measurements.prepend_window(prefix)?;
                }
            }
            let seed = previous.as_ref().unwrap_or(&self.accepted);
            for (before, after, offset) in [(seed, &half, middle), (&half, &fine, right)] {
                if !bracket.is_empty() {
                    break;
                }
                let mut triggered = self
                    .layout
                    .region
                    .protection_branches
                    .iter()
                    .copied()
                    .filter(|&i| self.protection_triggered(i, &after.operating_point.branches[i]));
                if !unresolved.is_empty()
                    || after.time_seconds <= before.time_seconds
                    || (offset < duration && after.time_seconds >= end)
                {
                    // Never publish a partial state under a rounded timestamp.
                    // Every affected branch must still trip at the actual endpoint.
                    for i in triggered {
                        if !unresolved.contains(&i) {
                            unresolved.push(i);
                        }
                    }
                } else if triggered.next().is_some() {
                    if before.time_seconds > origin {
                        bracket.push(before.clone());
                    }
                    if offset < duration {
                        bracket.push(after.clone());
                    }
                }
            }
            peak_error = peak_error.max(error);
            if right == duration {
                for i in unresolved {
                    if !self.protection_triggered(i, &fine.operating_point.branches[i]) {
                        let reason = format!(
                            "Cannot verify sub-clock protection boundary for {:?} at {end} s",
                            self.branches[i].id
                        );
                        return Err(super::permanent(&super::progress::accuracy_failure(
                            &reason,
                            &self.branches,
                        )));
                    }
                }
                return Ok(Trial {
                    end: fine,
                    intermediate: bracket,
                    error: peak_error,
                    recovered_with_quarters: false,
                    retry_boundary: None,
                    game_stage: false,
                });
            }
            previous = Some(fine);
            left = right;
        }
        Err(super::permanent(&super::progress::accuracy_failure(
            "Accuracy cannot be met within bounded minimum-step refinement",
            &self.branches,
        )))
    }

    async fn floor_substep(
        &self,
        seed: &AcceptedState,
        end: f64,
        h: f64,
        sample: Option<f64>,
        collocation: bool,
    ) -> Result<AcceptedState, super::SolveError> {
        if !collocation {
            return self.trial_for_duration(seed, end, h, sample).await;
        }
        let stage_time = seed.time_seconds + h / 3.0;
        let phases = [
            self.phases_after(seed, h / 3.0).await?,
            self.phases_after(seed, h).await?,
        ];
        let [a, b] = self
            .full_radau_stages(seed, h, [stage_time, end], &phases)
            .await?;
        let [pa, pb] = phases;
        let (crossing, result) = self
            .settle_radau(
                seed,
                end,
                h,
                a,
                b,
                pa,
                pb,
                sample,
                false,
                true,
                Collocation::Radau,
            )
            .await?;
        if crossing {
            // A stage can round onto the endpoint on an absolute world
            // clock. An endpoint that also trips is still a valid upper bound.
            if !result
                .operating_point
                .branches
                .iter()
                .enumerate()
                .any(|(i, p)| self.protection_triggered(i, p))
            {
                return Err(super::SolveError::Subdivide(rejected(
                    "Resolve interior Radau protection crossing",
                )));
            }
        }
        Ok(result)
    }

    // Compare the contribution of this interval even when both trajectories inherit
    // the same lifetime counters. Torque tolerances use the actual field current.
    fn gameplay_window_error(
        &self,
        seed: &AcceptedState,
        coarse: &AcceptedState,
        fine: &AcceptedState,
        energy_floor: f64,
        seconds: f64,
    ) -> f64 {
        let mut error = 0.0_f64;
        let mut observe = |a: f64, b: f64, absolute: f64, relative: f64| {
            let difference = (a - b).abs();
            let tolerance = absolute + relative * b.abs();
            if !difference.is_finite() || !tolerance.is_finite() {
                error = f64::INFINITY;
            } else if difference > 0.0 {
                error = error.max(difference / tolerance);
            }
        };
        for (i, branch) in self.branches.iter().enumerate() {
            let old = &seed.measurements.branches[i];
            let a = &coarse.measurements.branches[i];
            let b = &fine.measurements.branches[i];
            for (a, b, old, floor) in [
                (
                    a.voltage_seconds,
                    b.voltage_seconds,
                    old.voltage_seconds,
                    0.01,
                ),
                (
                    a.current_seconds,
                    b.current_seconds,
                    old.current_seconds,
                    1e-6,
                ),
            ] {
                observe((a - old) / seconds, (b - old) / seconds, floor, 0.01);
            }
            for (a, b, old, floor) in [
                (
                    a.voltage_squared_seconds,
                    b.voltage_squared_seconds,
                    old.voltage_squared_seconds,
                    0.01,
                ),
                (
                    a.current_squared_seconds,
                    b.current_squared_seconds,
                    old.current_squared_seconds,
                    1e-6,
                ),
            ] {
                observe(
                    ((a - old) / seconds).sqrt(),
                    ((b - old) / seconds).sqrt(),
                    floor,
                    0.01,
                );
            }
            observe(a.peak_voltage, b.peak_voltage, 0.01, 0.05);
            observe(a.peak_current, b.peak_current, 1e-6, 0.05);
            for (a, b, old) in [
                (a.absorbed_joules, b.absorbed_joules, old.absorbed_joules),
                (a.returned_joules, b.returned_joules, old.returned_joules),
                (
                    a.dissipated_joules,
                    b.dissipated_joules,
                    old.dissipated_joules,
                ),
            ] {
                observe(a - old, b - old, energy_floor, 0.01);
            }
            let torque_scale = match branch.element {
                Element::AcShaft { k, .. } => k.abs(),
                Element::FieldShaft { k, .. } | Element::FieldAcShaft { k, .. } => {
                    let x = &fine.operating_point.branches[i].local_values;
                    k.abs() * (x[4].abs() + x[2].abs() + 1e-6)
                }
                _ => continue,
            };
            observe(
                (a.torque_seconds - old.torque_seconds) / seconds,
                (b.torque_seconds - old.torque_seconds) / seconds,
                1e-6 * torque_scale,
                0.01,
            );
        }
        error
    }

    async fn refinement_error(
        &self,
        initial: &AcceptedState,
        full: &AcceptedState,
        refined: &AcceptedState,
        accuracy: Accuracy,
        radau: bool,
        step_seconds: f64,
    ) -> Result<f64, Diagnostic> {
        let mut error = 0.0_f64;
        let mut limiter = (None, "none");
        let mut limiting_comparison = (0.0, 0.0);
        let mut record = |branch, quantity, score: f64, comparison| {
            if score > error {
                error = score;
                limiter = (branch, quantity);
                limiting_comparison = comparison;
            }
        };
        let mut electrical_storage_joules = 0.0;
        const SECONDARY_COMMON_MODE_VOLTS: f64 = 2e-6;
        let split_secondary = self.game_interval
            && accuracy.gameplay()
            && accuracy.voltage < SECONDARY_COMMON_MODE_VOLTS;
        let game_inductor_voltage =
            self.game_interval && self.accepted.sampler.channels.is_empty() && accuracy.gameplay();
        let inductor_ports = &self.layout.game_observations.inductor_ports;
        // Use the same full and half steps for both estimates. If a guard fires,
        // normal step rejection retries from the accepted state with strict limits.
        let factor = super::experiment::options().electrical;
        let mut relaxation = 1.0;
        if factor > 1 && accuracy.gameplay() {
            let continued = initial
                .integration_budget
                .credits()
                .first()
                .is_some_and(|c| c.initialized);
            let safe = initial.sampler.channels.is_empty()
                && self.branches.iter().enumerate().all(|(i, branch)| {
                    let points = [
                        &initial.operating_point.branches[i],
                        &full.operating_point.branches[i],
                        &refined.operating_point.branches[i],
                    ];
                    if !continued {
                        // Uncredited full/half steps must already be smooth on both trajectories.
                        for point in &points[1..] {
                            if (point.voltage - points[0].voltage).abs()
                                > accuracy.voltage + 0.01 * points[0].voltage.abs()
                                || (point.current - points[0].current).abs()
                                    > accuracy.current + 0.01 * points[0].current.abs()
                            {
                                return false;
                            }
                        }
                    }
                    if matches!(
                        branch.element,
                        Element::Relay { .. } | Element::Arc(_) | Element::Impulse { .. }
                    ) {
                        return false;
                    }
                    if matches!(
                        branch.element,
                        Element::Rectifier(_) | Element::Diode { .. }
                    ) {
                        // Endpoint signs alone cannot exclude two commutations in one step.
                        return false;
                    }
                    if let Some((model, row)) = branch.element.thermal_node()
                        && let Some(trip) = model.trip_kelvin
                    {
                        let margin = trip - model.ambient_kelvin;
                        let rise =
                            (points[2].local_values[row] - points[0].local_values[row]).abs();
                        let uncertainty =
                            (points[2].local_values[row] - points[1].local_values[row]).abs();
                        return points.iter().all(|p| {
                            p.local_values[row]
                                + 2.0 * rise
                                + f64::from(factor)
                                    * (uncertainty
                                        + accuracy.energy / model.heat_capacity_joules_per_kelvin)
                                < margin
                        });
                    }
                    true
                });
            if safe {
                relaxation = f64::from(factor);
                super::experiment::count(&super::experiment::RELAXED);
            } else {
                super::experiment::count(&super::experiment::GUARDED);
            }
        }
        let norm = |a: f64, b: f64, old: f64, absolute: f64| {
            let difference = (a - b).abs();
            let scale = absolute + accuracy.relative * a.abs().max(old.abs());
            let score = if !difference.is_finite() || !scale.is_finite() {
                f64::INFINITY
            } else {
                difference / scale
            };
            (score, (a - b, scale))
        };
        for (((branch, old), coarse), fine) in self
            .branches
            .iter()
            .zip(&initial.operating_point.branches)
            .zip(&full.operating_point.branches)
            .zip(&refined.operating_point.branches)
        {
            super::cooperative::checkpoint().await;
            if branch.element.thermal_node().is_none() {
                electrical_storage_joules += old.stored_joules.max(fine.stored_joules);
            }
            let mut electrical =
                |quantity, (value, comparison): (f64, (f64, f64)), multiplier: f64| {
                    let value = value / multiplier;
                    let comparison = (comparison.0, comparison.1 * multiplier);
                    let score = if radau { (value / 7.0).sqrt() } else { value };
                    record(Some(branch.id), quantity, score, comparison);
                };
            let mut state_error = |quantity, pair| electrical(quantity, pair, relaxation);
            // Parallel leakage and inductance share a voltage. Bound voltage error by Ohm's law,
            // check current and heat separately, and restore full precision near a trip.
            let voltage_floor = match branch.element {
                Element::Inductor { .. } if game_inductor_voltage => 1e-3,
                Element::ThermalResistor(model)
                    if game_inductor_voltage
                        && inductor_ports.contains(&(branch.positive, branch.negative)) =>
                {
                    let clear_of_trip = model.trip_kelvin.is_none_or(|trip| {
                        let limit = trip - model.ambient_kelvin;
                        [old, coarse, fine].iter().all(|point| {
                            point.local_values[3] * (1.0 + accuracy.relative)
                                + accuracy.energy / model.heat_capacity_joules_per_kelvin
                                < limit
                                && (point.voltage.abs() + 1e-3).powi(2)
                                    < limit
                                        * model.conductance_watts_per_kelvin
                                        * model.ambient_ohms
                        })
                    });
                    if clear_of_trip {
                        (accuracy.current * model.ambient_ohms).min(1e-3)
                    } else {
                        0.0
                    }
                }
                _ => 0.0,
            };
            state_error(
                "voltage (V)",
                norm(
                    fine.voltage,
                    coarse.voltage,
                    old.voltage,
                    accuracy.voltage.max(voltage_floor),
                ),
            );
            state_error(
                "current (A)",
                norm(fine.current, coarse.current, old.current, accuracy.current),
            );
            match branch.element {
                Element::Regulator(_) => {
                    let row = branch
                        .element
                        .detector_row()
                        .expect("regulator detector row");
                    if [
                        fine.local_values[row],
                        coarse.local_values[row],
                        old.local_values[row],
                    ]
                    .iter()
                    .any(|value| *value < 0.0)
                    {
                        return Err(rejected("Negative RMS detector squared voltage"));
                    }
                    state_error(
                        "detector voltage (V)",
                        norm(
                            fine.local_values[row].sqrt(),
                            coarse.local_values[row].sqrt(),
                            old.local_values[row].sqrt(),
                            accuracy.voltage,
                        ),
                    );
                }
                Element::ThermalResistor(_)
                | Element::Rectifier(_)
                | Element::TappedWire(_)
                | Element::Insulation(_)
                | Element::Arc(_) => {
                    let (model, row) = branch.element.thermal_node().unwrap();
                    electrical(
                        "thermal energy (J)",
                        norm(
                            model.heat_capacity_joules_per_kelvin * fine.local_values[row],
                            model.heat_capacity_joules_per_kelvin * coarse.local_values[row],
                            model.heat_capacity_joules_per_kelvin * old.local_values[row],
                            accuracy.energy,
                        ),
                        1.0,
                    );
                }
                Element::Windings(model) => {
                    let (f, c, o) = (&fine.local_values, &coarse.local_values, &old.local_values);
                    let unobserved = split_secondary
                        && self
                            .layout
                            .passive_secondary_components
                            .get(&branch.id)
                            .is_some_and(|component| {
                                initial.sampler.channels.iter().all(|s| {
                                    [s.channel.positive, s.channel.negative].iter().all(|port| {
                                        self.layout.components.get(port) != Some(component)
                                    })
                                })
                            });
                    if unobserved {
                        let common = |x: &[f64]| 0.5 * x[3] + 0.5 * x[5];
                        state_error(
                            "secondary differential voltage (V)",
                            norm(f[3] - f[5], c[3] - c[5], o[3] - o[5], accuracy.voltage),
                        );
                        state_error(
                            "secondary common voltage (V)",
                            norm(common(f), common(c), common(o), SECONDARY_COMMON_MODE_VOLTS),
                        );
                    } else {
                        state_error(
                            "secondary dot potential (V)",
                            norm(f[3], c[3], o[3], accuracy.voltage),
                        );
                        state_error(
                            "secondary return potential (V)",
                            norm(f[5], c[5], o[5], accuracy.voltage),
                        );
                    }
                    state_error(
                        "secondary dot current (A)",
                        norm(f[4], c[4], o[4], accuracy.current),
                    );
                    state_error(
                        "secondary return current (A)",
                        norm(f[6], c[6], o[6], accuracy.current),
                    );
                    let (fp, fs) = model.fluxes(f[2], f[4]);
                    let (cp, cs) = model.fluxes(c[2], c[4]);
                    let (op, os) = model.fluxes(o[2], o[4]);
                    state_error("primary flux (Wb)", norm(fp, cp, op, accuracy.flux));
                    state_error("secondary flux (Wb)", norm(fs, cs, os, accuracy.flux));
                }
                Element::Bipolar(_) | Element::Mosfet(_) => {
                    let (potential, current) = match branch.element {
                        Element::Mosfet(_) => ("gate potential (V)", "gate current (A)"),
                        _ => ("base potential (V)", "base current (A)"),
                    };
                    for (j, quantity, tolerance) in [
                        (3, potential, accuracy.voltage),
                        (4, current, accuracy.current),
                    ] {
                        state_error(
                            quantity,
                            norm(
                                fine.local_values[j],
                                coarse.local_values[j],
                                old.local_values[j],
                                tolerance,
                            ),
                        );
                    }
                    let old_q = branch
                        .element
                        .evaluate(&old.local_values, 0.0)?
                        .into_charge();
                    let fine_q = branch
                        .element
                        .evaluate(&fine.local_values, 0.0)?
                        .into_charge();
                    let coarse_q = branch
                        .element
                        .evaluate(&coarse.local_values, 0.0)?
                        .into_charge();
                    for j in [2, 4] {
                        state_error(
                            "control charge (C)",
                            norm(fine_q[j], coarse_q[j], old_q[j], accuracy.charge),
                        );
                    }
                }
                Element::Capacitor { farads }
                | Element::Diode {
                    junction_farads: farads,
                    ..
                } => state_error(
                    "charge (C)",
                    norm(
                        farads * fine.voltage,
                        farads * coarse.voltage,
                        farads * old.voltage,
                        accuracy.charge,
                    ),
                ),
                Element::Inductor { henries } => state_error(
                    "flux (Wb)",
                    norm(
                        henries * fine.current,
                        henries * coarse.current,
                        henries * old.current,
                        accuracy.flux,
                    ),
                ),
                _ => {}
            }
        }

        // Compare full-step and refined input ramps to bound interpolation error within the
        // filter.
        for ((old, coarse), fine) in initial
            .sampler
            .channels
            .iter()
            .zip(&full.sampler.channels)
            .zip(&refined.sampler.channels)
        {
            for i in 0..4 {
                let (filter, comparison) = norm(
                    fine.poles[i],
                    coarse.poles[i],
                    old.poles[i],
                    accuracy.voltage,
                );
                record(
                    None,
                    "filter voltage (V)",
                    if radau {
                        (filter / 3.0).powf(2.0 / 3.0)
                    } else {
                        filter
                    },
                    comparison,
                );
            }
        }
        // Reversible work can cross zero while substantial electrical or magnetic energy remains.
        // Include that storage in the step's error scale. Accumulated heat and lifetime work can
        // grow independently and must not relax this tolerance.
        let before = initial.energy;
        // Integrate absorbed and supplied work separately. A power zero crossing inside the
        // interval lowers the local quadrature order.
        let crosses_zero = |state: &AcceptedState| {
            state
                .measurements
                .branches
                .iter()
                .zip(&initial.measurements.branches)
                .any(|(v, old)| {
                    v.absorbed_joules > old.absorbed_joules
                        && v.returned_joules > old.returned_joules
                })
        };
        let clipped = radau && (crosses_zero(refined) || crosses_zero(full));
        for (quantity, clipped, coarse, fine, old) in [
            (
                "source supply (J)",
                clipped,
                full.energy.source_supplied_joules,
                refined.energy.source_supplied_joules,
                before.source_supplied_joules,
            ),
            (
                "source absorption (J)",
                clipped,
                full.energy.source_absorbed_joules,
                refined.energy.source_absorbed_joules,
                before.source_absorbed_joules,
            ),
            (
                "dissipation (J)",
                false,
                full.energy.dissipated_joules,
                refined.energy.dissipated_joules,
                before.dissipated_joules,
            ),
        ] {
            let (ledger, comparison) = norm(
                fine - old,
                coarse - old,
                electrical_storage_joules,
                accuracy.energy,
            );
            record(
                None,
                quantity,
                if radau && !clipped {
                    (ledger / 7.0).sqrt()
                } else {
                    ledger
                },
                comparison,
            );
        }
        if radau {
            let h = step_seconds;
            for (index, (((a, b), old), point)) in refined
                .measurements
                .branches
                .iter()
                .zip(&full.measurements.branches)
                .zip(&initial.measurements.branches)
                .zip(&initial.operating_point.branches)
                .enumerate()
            {
                super::cooperative::checkpoint().await;
                for (quantity, fine, coarse, previous, clipped) in [
                    (
                        "absorbed work (J)",
                        a.absorbed_joules,
                        b.absorbed_joules,
                        old.absorbed_joules,
                        clipped,
                    ),
                    (
                        "returned work (J)",
                        a.returned_joules,
                        b.returned_joules,
                        old.returned_joules,
                        clipped,
                    ),
                    (
                        "dissipated work (J)",
                        a.dissipated_joules,
                        b.dissipated_joules,
                        old.dissipated_joules,
                        false,
                    ),
                ] {
                    let (work, comparison) = norm(
                        fine - previous,
                        coarse - previous,
                        electrical_storage_joules,
                        accuracy.energy,
                    );
                    record(
                        Some(point.id),
                        quantity,
                        if clipped { work } else { (work / 7.0).sqrt() },
                        comparison,
                    );
                }
                let torque_per_ampere = match self.branches[index].element {
                    Element::AcShaft { k, .. } => k.abs(),
                    Element::FieldAcShaft { k, .. } | Element::FieldShaft { k, .. } => {
                        k.abs()
                            * (point.local_values[4].abs() + point.current.abs() + accuracy.current)
                    }
                    _ => 0.0,
                };
                if torque_per_ampere > 0.0 {
                    let (torque, comparison) = norm(
                        (a.torque_seconds - old.torque_seconds) / h,
                        (b.torque_seconds - old.torque_seconds) / h,
                        torque_per_ampere * point.current,
                        torque_per_ampere * accuracy.current,
                    );
                    record(
                        Some(point.id),
                        "mean torque (N m)",
                        (torque / 7.0).powf(2.0 / 3.0),
                        comparison,
                    );
                }
                for (quantity, fine, coarse, previous, old_value, tolerance) in [
                    (
                        "mean voltage (V)",
                        a.voltage_seconds,
                        b.voltage_seconds,
                        old.voltage_seconds,
                        point.voltage,
                        accuracy.voltage,
                    ),
                    (
                        "mean current (A)",
                        a.current_seconds,
                        b.current_seconds,
                        old.current_seconds,
                        point.current,
                        accuracy.current,
                    ),
                ] {
                    let (moment, comparison) = norm(
                        (fine - previous) / h,
                        (coarse - previous) / h,
                        old_value,
                        tolerance,
                    );
                    record(
                        Some(point.id),
                        quantity,
                        (moment / 7.0).powf(2.0 / 3.0),
                        comparison,
                    );
                }
                for (quantity, fine, coarse, previous, old_value, tolerance) in [
                    (
                        "RMS voltage (V)",
                        a.voltage_squared_seconds,
                        b.voltage_squared_seconds,
                        old.voltage_squared_seconds,
                        point.voltage,
                        accuracy.voltage,
                    ),
                    (
                        "RMS current (A)",
                        a.current_squared_seconds,
                        b.current_squared_seconds,
                        old.current_squared_seconds,
                        point.current,
                        accuracy.current,
                    ),
                ] {
                    let (rms, comparison) = norm(
                        ((fine - previous) / h).sqrt(),
                        ((coarse - previous) / h).sqrt(),
                        old_value,
                        tolerance,
                    );
                    record(
                        Some(point.id),
                        quantity,
                        (rms / 7.0).powf(2.0 / 3.0),
                        comparison,
                    );
                }
            }
        }
        // Interior floor refinements can occupy the same representable output time.
        // Compare their state and conservation above. Window moments are observed at
        // ordered boundaries, with a physical interval for both quadratures.
        if accuracy.gameplay()
            && (radau
                || step_seconds > accuracy.minimum_step
                    && initial.time_seconds < refined.time_seconds)
        {
            let observations =
                self.gameplay_window_error(initial, full, refined, accuracy.energy, step_seconds);
            record(None, "gameplay observations", observations, (0.0, 0.0));
        }
        if !error.is_finite() {
            return Err(rejected("Non-finite adaptive error estimate"));
        }
        if let (
            Some(id),
            "secondary dot potential (V)"
            | "secondary return potential (V)"
            | "secondary differential voltage (V)"
            | "secondary common voltage (V)",
        ) = limiter
        {
            super::progress::winding_error(id, error, || {
                let i = self.layout.branch_indices[&id];
                let coarse = &full.operating_point.branches[i];
                let fine = &refined.operating_point.branches[i];
                let (a, b) = (&coarse.local_values, &fine.local_values);
                let Element::Windings(model) = &self.branches[i].element else {
                    unreachable!()
                };
                let (fp, fs) = model.fluxes(a[2], a[4]);
                let (gp, gs) = model.fluxes(b[2], b[4]);
                let dot = a[3] - b[3];
                let ret = a[5] - b[5];
                [
                    dot,
                    ret,
                    dot - ret,
                    0.5 * (dot + ret),
                    a[4] - b[4],
                    fp - gp,
                    fs - gs,
                    coarse.stored_joules - fine.stored_joules,
                ]
            });
        }
        let physical = limiter.0.map(|id| {
            let old = &initial.operating_point.branches[self.layout.branch_indices[&id]];
            (
                limiting_comparison.0,
                limiting_comparison.1,
                old.voltage,
                old.current,
            )
        });
        super::progress::physical_error(
            if radau {
                "Radau pair"
            } else {
                "backward Euler"
            },
            initial.time_seconds,
            step_seconds,
            limiter.0,
            limiter.1,
            error,
            physical,
        );
        Ok(error)
    }

    /// Callers can inspect or discard the candidate. Only a commit updates accepted history.
    pub fn trial(&self, end: f64) -> Result<AcceptedState, Diagnostic> {
        super::cooperative::complete(self.trial_async(end)).map_err(Into::into)
    }

    /// Estimate event margins with one implicit solve. This probe selects a time and carries no
    /// integrated observations.
    pub(crate) async fn protection_probe(mut self, end: f64) -> Result<Trial, super::SolveError> {
        if self.constant_electrical() {
            return self.constant_trial(end, false).await;
        }
        let h = end - self.accepted.time_seconds;
        if !h.is_finite() || h <= 0.0 {
            return Err(super::permanent("Invalid protection probe duration"));
        }
        let phases = self.phases_after(&self.accepted, h).await?;
        let point = self
            .backward_euler_point(&self.accepted, end, h, &phases)
            .await?;
        self.accepted.operating_point = point.into();
        self.accepted.time_seconds = end;
        Ok(Trial::single(self.accepted, 0.0))
    }

    pub(crate) async fn trial_async(&self, end: f64) -> Result<AcceptedState, super::SolveError> {
        self.trial_from(&self.accepted, end).await
    }

    async fn trial_from(
        &self,
        accepted: &AcceptedState,
        end: f64,
    ) -> Result<AcceptedState, super::SolveError> {
        let start = accepted.time_seconds;
        let sample = accepted.sampler.sample_at_end(start, end)?;
        self.trial_for_duration(accepted, end, end - start, sample)
            .await
    }

    async fn trial_for_duration(
        &self,
        accepted: &AcceptedState,
        end: f64,
        h: f64,
        sample: Option<f64>,
    ) -> Result<AcceptedState, super::SolveError> {
        if !end.is_finite() || !h.is_finite() || h <= 0.0 {
            return Err(super::permanent(
                "Step end must advance finite physical time",
            ));
        }
        let source_phases = self.phases_after(accepted, h).await?;
        let point = self
            .backward_euler_point(accepted, end, h, &source_phases)
            .await?;
        let mut totals = StageTotals::from_seed(accepted);
        self.observe_stage(
            &mut totals,
            &accepted.operating_point,
            h,
            h,
            sample,
            &point,
            &source_phases,
            true,
            false,
            false,
        )
        .await?;
        let mut candidate = totals.finish(end, point, source_phases);
        self.integrate_storage_work(accepted, None, &mut candidate, Collocation::Radau)?;
        Ok(candidate)
    }

    fn integrate_storage_work(
        &self,
        seed: &AcceptedState,
        stage: Option<&dc::DcOperatingPoint>,
        end: &mut AcceptedState,
        rule: Collocation,
    ) -> Result<(), Diagnostic> {
        for (i, branch) in self.branches.iter().enumerate() {
            let start = &seed.operating_point.branches[i];
            let finish = &end.operating_point.branches[i];
            let middle = stage.map(|point| &point.branches[i]);
            let (absorbed, returned) = match branch.element {
                Element::Capacitor { farads } => storage_work(
                    farads,
                    start.voltage,
                    middle.map(|p| p.voltage),
                    finish.voltage,
                    rule,
                )?,
                Element::Inductor { henries } => storage_work(
                    henries,
                    start.current,
                    middle.map(|p| p.current),
                    finish.current,
                    rule,
                )?,
                _ => continue,
            };
            let prefix = &seed.measurements.branches[i];
            let m = &mut end.measurements.branches[i];
            m.absorbed_joules = prefix.absorbed_joules + absorbed;
            m.returned_joules = prefix.returned_joules + returned;
            m.total_absorbed_joules = prefix.total_absorbed_joules + absorbed;
            m.total_returned_joules = prefix.total_returned_joules + returned;
            if !m.fields().iter().all(|v| v.is_finite()) {
                return Err(rejected("Non-finite storage work"));
            }
        }
        Ok(())
    }

    async fn phases_after(
        &self,
        accepted: &AcceptedState,
        h: f64,
    ) -> Result<Phases, super::SolveError> {
        let mut source_phases = accepted.source_phases.clone();
        self.advance_phases(&mut source_phases, h).await?;
        Ok(source_phases)
    }

    async fn advance_phases(
        &self,
        source_phases: &mut Phases,
        h: f64,
    ) -> Result<(), super::SolveError> {
        for &index in &self.layout.clock_branches {
            super::cooperative::checkpoint().await;
            let branch = &self.branches[index];
            if let Some((hertz, _)) = branch.element.source_clock() {
                let cycles = hertz * h;
                if !cycles.is_finite() {
                    return Err(rejected("Non-finite source phase interval").into());
                }
                let phase = source_phases
                    .get_mut(&branch.clock_id())
                    .ok_or_else(|| super::permanent("Missing accepted source phase"))?;
                *phase = (*phase + std::f64::consts::TAU * cycles.fract())
                    .rem_euclid(std::f64::consts::TAU);
            }
        }
        Ok(())
    }

    fn cached_winding_rows(&self) -> Option<std::sync::Arc<Vec<super::newton::InitialVoltageRow>>> {
        self.layout
            .winding_rows
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(branches, _)| std::sync::Arc::ptr_eq(branches, &self.branches))
            .map(|(_, rows)| rows.clone())
    }

    fn short_step_cutsets(
        &self,
        history_charge: &StorageHistory,
        stiff: bool,
    ) -> Result<Option<std::sync::Arc<Vec<super::newton::InitialVoltageRow>>>, super::SolveError>
    {
        if stiff {
            let cached = self.cached_winding_rows();
            let rows = if let Some(rows) = cached {
                rows
            } else {
                use crate::state::InitialStorage;
                let mut storage = InitialConditions::new();
                for (branch, q) in self.branches.iter().zip(history_charge.rows()) {
                    match branch.element {
                        Element::Inductor { .. } => {
                            storage.insert(branch.id, InitialStorage::FluxWebers(-q[2]));
                        }
                        Element::Windings(_) => {
                            storage.insert(
                                branch.id,
                                InitialStorage::WindingFluxes {
                                    primary: -q[2],
                                    secondary: -q[4],
                                },
                            );
                        }
                        _ => {}
                    }
                }
                let cuts =
                    inductor_cutsets::prepare(&self.branches, &self.layout, &storage, false)?;
                let rows = std::sync::Arc::new(cuts.voltage_rows);
                *self.layout.winding_rows.lock().unwrap() =
                    Some((self.branches.clone(), rows.clone()));
                rows
            };
            return Ok((!rows.is_empty()).then_some(rows));
        }
        Ok(None)
    }

    async fn storage_history(
        &self,
        accepted: &AcceptedState,
    ) -> Result<StorageHistory, super::SolveError> {
        self.point_storage(
            &accepted.operating_point,
            accepted.time_seconds,
            &accepted.source_phases,
        )
        .await
    }

    async fn point_storage(
        &self,
        point: &dc::DcOperatingPoint,
        time: f64,
        phases: &Phases,
    ) -> Result<StorageHistory, super::SolveError> {
        let mut offsets = Vec::with_capacity(self.branches.len() + 1);
        let mut values = Vec::with_capacity(self.layout.size);
        offsets.push(0);
        for (i, (branch, previous)) in self.branches.iter().zip(&point.branches).enumerate() {
            if i % 16 == 0 || previous.local_values.len() > 16 {
                super::cooperative::checkpoint().await;
            }
            match branch.element {
                Element::DcVoltageSource { .. }
                | Element::SineVoltageSource { .. }
                | Element::Resistor { .. }
                | Element::AcShaft { .. }
                | Element::FieldShaft { .. }
                | Element::FieldAcShaft { .. }
                | Element::ShaftBoundary { .. }
                | Element::Meter { .. }
                | Element::ControlledGain { .. }
                | Element::Mixer { .. }
                | Element::AntennaPair { .. } => {}
                Element::Diode {
                    junction_farads: farads,
                    ..
                }
                | Element::Capacitor { farads } => {
                    values.extend([0.0, 0.0, -farads * previous.voltage])
                }
                Element::Inductor { henries } => {
                    values.extend([0.0, 0.0, -henries * previous.current])
                }
                Element::Windings(model) => {
                    let x = &previous.local_values;
                    let (primary, secondary) = model.fluxes(x[2], x[4]);
                    values.extend([0.0, 0.0, -primary, 0.0, -secondary, 0.0, 0.0]);
                }
                _ => {
                    if let Some((_, thermal_row)) = branch.element.thermal_node() {
                        let start = values.len();
                        values.resize(start + previous.local_values.len(), 0.0);
                        values[start + thermal_row] = previous.stored_joules;
                    } else {
                        values.extend(
                            evaluate_at_phase(branch, &previous.local_values, time, phases)?
                                .into_charge(),
                        );
                    }
                }
            }
            offsets.push(values.len());
        }
        Ok(StorageHistory { offsets, values })
    }

    async fn backward_euler_point(
        &self,
        accepted: &AcceptedState,
        end: f64,
        h: f64,
        source_phases: &Phases,
    ) -> Result<dc::DcOperatingPoint, super::SolveError> {
        if !self.has_radio()
            && let Some(point) = self
                .component_point(accepted, end, h, source_phases)
                .await?
        {
            return Ok(point);
        }
        self.local_backward_euler_point(accepted, end, h, source_phases)
            .await
    }

    async fn local_backward_euler_point(
        &self,
        accepted: &AcceptedState,
        end: f64,
        h: f64,
        source_phases: &Phases,
    ) -> Result<dc::DcOperatingPoint, super::SolveError> {
        ringing::network_solve(accepted.time_seconds);
        if self.branches.iter().any(|b| {
            matches!(
                b.element,
                Element::Mixer { .. } | Element::RadioTransmitter { .. }
            )
        }) {
            super::progress::carrier_step(false);
        }
        let radio = self.has_radio().then(|| self.held_radio_drives());
        let old = &accepted.operating_point;
        let constant_electrical = self.constant_electrical();
        let history_charge = if constant_electrical {
            StorageHistory::default()
        } else {
            self.storage_history(accepted).await?
        };
        let step_divisor = super::Divisor::new(h);
        let evaluate = |branch: &DcBranch, values: &[f64]| {
            let history = &history_charge[self.layout.branch_indices[&branch.id]];
            let mut e = evaluate_at_phase(branch, values, end, source_phases)?;
            if let Some(drives) = &radio {
                e.residual[2] -= drives[self.layout.branch_indices[&branch.id]];
            }
            for ((residual, charge), previous) in e.residual.iter_mut().zip(&e.charge).zip(history)
            {
                *residual += step_divisor.divide(charge - previous);
            }
            for j in 0..e.residual_jacobian.len() {
                e.residual_jacobian[j] += step_divisor.divide(e.charge_jacobian[j]);
            }
            Ok(e)
        };
        // At short steps, eliminating prescribed flux derivatives can turn a
        // magnetic cutset into numerically dependent KCL rows. Its differentiated
        // KCL is equivalent over a BE step from the consistent accepted state.
        if let Some(rows) = self.short_step_cutsets(
            &history_charge,
            history_charge.stiff_magnetic(&self.branches, h),
        )? {
            let point = super::newton::solve_compiled_async(
                &self.branches,
                end,
                Some(old),
                &self.layout,
                &rows,
                None,
                evaluate,
            )
            .await?;
            let mut balances = vec![(0.0, 0.0); self.layout.node_count];
            for (i, (b, p)) in self.branches.iter().zip(&point.branches).enumerate() {
                let eq = evaluate(b, &p.local_values)?;
                for (r, &row) in self.layout.mappings[i].iter().enumerate() {
                    if let Some(row) = row
                        && row < balances.len()
                    {
                        balances[row].0 += eq.residual[r];
                        balances[row].1 += eq.residual[r].abs();
                    }
                }
            }
            if rows.iter().any(|r| {
                let (amps, magnitude) = balances[r.row];
                !amps.is_finite() || amps.abs() > 1e-12 + 1e-9 * magnitude
            }) {
                return Err(super::SolveError::Subdivide(rejected(
                    "Original winding cutset KCL failed after backward Euler",
                )));
            }
            return Ok(point);
        }
        let point =
            if constant_electrical {
                super::progress::fast_trial();
                let mut point = old.as_ref().clone();
                for (branch, value) in self.branches.iter().zip(&mut point.branches) {
                    super::cooperative::checkpoint().await;
                    if let Some((model, thermal_row)) = branch.element.thermal_node() {
                        // With zero temperature coefficient, solve electrical equilibrium first, then
                        // solve the same backward Euler heat equation locally.
                        let c = model.heat_capacity_joules_per_kelvin;
                        // Sum heating over segments because current can vary along a tapped conductor.
                        let heat = fixed_heating_watts(&branch.element, value);
                        value.local_values[thermal_row] = (c * value.local_values[thermal_row]
                            + h * heat)
                            / (c + h * model.conductance_watts_per_kelvin);
                        let evaluation = branch.element.evaluate(&value.local_values, end)?;
                        value.stored_joules = evaluation.stored_joules;
                        value.dissipated_watts = evaluation.dissipated_watts;
                    }
                }
                point
            } else if self.branches.iter().any(|b| {
                b.element.is_nonlinear() && b.element.fixed_resistance_thermal_row().is_none()
            }) {
                super::progress::newton_trial();
                if self.newton_plan.get().is_none() {
                    let compiled =
                        super::newton::StepPlan::compile(&self.branches, &self.layout).await?;
                    let _ = self.newton_plan.set(compiled);
                }
                let plan = self
                    .newton_plan
                    .get()
                    .expect("compiled backward Euler plan");
                super::newton::solve_compiled_async(
                    &self.branches,
                    end,
                    Some(old),
                    &self.layout,
                    &[],
                    Some((plan, h)),
                    evaluate,
                )
                .await?
            } else {
                // Mixer gains and field-excited AC shaft coupling vary with phase.
                let invariant = self.branches.iter().all(|b| {
                    !matches!(
                        b.element,
                        Element::Mixer { .. }
                            | Element::RadioTransmitter { .. }
                            | Element::FieldAcShaft { .. }
                    )
                });
                let step_key = if self.branches.iter().any(|b| b.element.is_dynamic()) {
                    h.to_bits()
                } else {
                    0
                };
                let key = invariant.then_some((&self.branches, step_key));
                let stamp_rhs = |i: usize, branch: &DcBranch, rhs: &mut [f64]| {
                    let mapping = &self.layout.mappings[i];
                    if let Some(row) = branch.element.fixed_resistance_thermal_row() {
                        rhs[mapping[row].expect("thermal equation")] +=
                            step_divisor.divide(history_charge[i][row]);
                        return Ok(true);
                    }
                    let value = match branch.element {
                        Element::Resistor { .. } | Element::Meter { .. } => return Ok(true),
                        Element::Broadcast(_) => radio.as_ref().map_or(0.0, |v| v[i]),
                        Element::DcVoltageSource { volts } => volts,
                        Element::SineVoltageSource { .. } | Element::AcShaft { .. } => branch
                            .element
                            .source_voltage(source_phases[&branch.clock_id()])
                            .expect("voltage source clock"),
                        Element::ShaftBoundary {
                            newton_metres_per_ampere,
                            radians_per_second,
                        } => newton_metres_per_ampere * radians_per_second,
                        Element::Capacitor { .. } | Element::Inductor { .. } => {
                            step_divisor.divide(history_charge[i][2])
                        }
                        Element::Windings(_) => {
                            rhs[mapping[4].expect("secondary equation")] +=
                                step_divisor.divide(history_charge[i][4]);
                            step_divisor.divide(history_charge[i][2])
                        }
                        _ => return Ok(false),
                    };
                    rhs[mapping[2].expect("branch equation")] += value;
                    Ok(true)
                };
                let mut values = dc::solve_compiled_values_async(
                    &self.branches,
                    &self.layout,
                    key,
                    stamp_rhs,
                    |b| evaluate(b, &vec![0.0; b.element.unknown_count()]),
                )
                .await?;
                // The zero-current linear assembly omits Joule heating. Rebuild the backward Euler
                // heat equation from the electrical solution.
                for (i, branch) in self.branches.iter().enumerate() {
                    super::cooperative::checkpoint().await;
                    if let Some(row) = branch.element.fixed_resistance_thermal_row() {
                        let mut local = self.layout.local(i, &values);
                        local[row] = 0.0;
                        let e = evaluate(branch, &local)?;
                        let column = self.layout.mappings[i][row].expect("thermal unknown");
                        values[column] =
                            -e.residual[row] / e.residual_jacobian[row * local.len() + row];
                    }
                }
                dc::point(&self.branches, end, &self.layout, &values).await?
            };
        Ok(point)
    }

    async fn observe_stage(
        &self,
        totals: &mut StageTotals,
        old: &dc::DcOperatingPoint,
        quadrature_seconds: f64,
        physical_seconds: f64,
        sample: Option<f64>,
        point: &dc::DcOperatingPoint,
        source_phases: &Phases,
        backward_euler: bool,
        dense: bool,
        window_energy: bool,
    ) -> Result<(), super::SolveError> {
        let count = self.branches.len();
        if count != totals.measurements.branches.len()
            || count != old.branches.len()
            || count != point.branches.len()
            || !quadrature_seconds.is_finite()
            || quadrature_seconds <= 0.
        {
            return Err(rejected("Observation topology or interval mismatch").into());
        }
        // Sum branch work at the scale of this stage before adding it to lifetime totals.
        let mut energy = EnergyLedger {
            initial_stored_joules: totals.energy.stored_joules,
            ..Default::default()
        };
        for (index, (branch, (before, after))) in self
            .branches
            .iter()
            .zip(old.branches.iter().zip(&point.branches))
            .enumerate()
        {
            if index % 16 == 0 {
                super::cooperative::checkpoint().await;
            }
            energy.stored_joules += after.stored_joules;
            energy.dissipated_joules += quadrature_seconds * after.dissipated_watts;
            match branch.element {
                Element::Windings(model) if backward_euler => {
                    energy.numerical_damping_joules += model.energy(
                        after.local_values[2] - before.local_values[2],
                        after.local_values[4] - before.local_values[4],
                    );
                }
                Element::Bipolar(_) | Element::Mosfet(_) if backward_euler => {
                    let (return_cap, output_cap) = branch.element.control_capacitances().unwrap();
                    let a = &before.local_values;
                    let b = &after.local_values;
                    energy.numerical_damping_joules +=
                        0.5 * return_cap * ((b[3] - b[1]) - (a[3] - a[1])).powi(2)
                            + 0.5 * output_cap * ((b[3] - b[0]) - (a[3] - a[0])).powi(2);
                }
                Element::DcVoltageSource { .. }
                | Element::SineVoltageSource { .. }
                | Element::ShaftBoundary { .. }
                | Element::AcShaft { .. }
                | Element::FieldShaft { .. }
                | Element::FieldAcShaft { .. } => {
                    energy.integrate_external_power(after.absorbed_watts, quadrature_seconds);
                }
                Element::Impulse { .. } | Element::Audio(_) | Element::Broadcast(_) => {
                    let external = after.absorbed_watts - after.dissipated_watts;
                    energy.integrate_external_power(external, quadrature_seconds);
                }
                Element::Capacitor { farads }
                | Element::Diode {
                    junction_farads: farads,
                    ..
                } if backward_euler => {
                    energy.numerical_damping_joules +=
                        0.5 * farads * (after.voltage - before.voltage).powi(2)
                }
                Element::Inductor { henries } if backward_euler => {
                    energy.numerical_damping_joules +=
                        0.5 * henries * (after.current - before.current).powi(2)
                }
                _ => {}
            }
            if before.id != after.id {
                return Err(
                    rejected("Observation branch identity changed inside an interval").into(),
                );
            }
            let moments = &mut totals.measurements.branches[index];
            moments.integrate_stage(before, after, quadrature_seconds, physical_seconds, None)?;
            let phase = match branch.element {
                Element::AcShaft { .. } | Element::FieldAcShaft { .. } => {
                    source_phases[&branch.clock_id()]
                }
                _ => 0.0,
            };
            let torque = branch.element.shaft_torque(
                phase,
                after.current,
                after.local_values.get(4).copied().unwrap_or(0.0),
            );
            moments.torque_seconds += torque * quadrature_seconds;
            if !moments.torque_seconds.is_finite() {
                return Err(rejected("Non-finite accepted shaft torque integral").into());
            }
        }
        let integration_budget = &mut totals.integration_budget;
        if window_energy {
            integration_budget.work_roundoff = Default::default();
        } else {
            let mut lifetime = totals.energy;
            lifetime.stored_joules = energy.stored_joules;
            integration_budget
                .work_roundoff
                .add_transfers(&mut lifetime, &energy);
            energy = lifetime;
        }
        if !energy.is_finite() {
            return Err(rejected("Non-finite candidate energy ledger").into());
        }
        if !dense {
            totals
                .sampler
                .integrate_step(physical_seconds, sample, old, point)?;
        }
        totals.energy = energy;
        Ok(())
    }

    /// Commit only after the candidate has been successfully recomputed.
    pub fn step(&mut self, end: f64) -> Result<&AcceptedState, Diagnostic> {
        let candidate = self.trial(end)?;
        self.commit_owned_candidate(candidate);
        Ok(&self.accepted)
    }

    pub(crate) fn commit_owned_candidate(&mut self, mut candidate: AcceptedState) {
        self.qualify_harmonic_step(&candidate);
        candidate.sampler.aligned_time = None;
        candidate.sampler.commit_samples(&mut self.accepted.sampler);
        self.accepted = candidate;
    }
}

pub(crate) fn evaluate_at_phase(
    branch: &DcBranch,
    values: &[f64],
    time: f64,
    phases: &std::collections::HashMap<em_protocol::contract::Id, f64>,
) -> Result<crate::model::Evaluation, Diagnostic> {
    if matches!(branch.element, Element::Broadcast(_)) {
        return branch.element.evaluate(values, time);
    }
    if branch.element.source_clock().is_some() {
        let phase = *phases
            .get(&branch.clock_id())
            .ok_or_else(|| rejected("Missing accepted source clock"))?;
        if let Element::FieldAcShaft {
            k,
            omega,
            phase: offset,
            ..
        } = branch.element
        {
            return Element::FieldShaft {
                k: k * crate::model::catalog::sin_cos(phase + offset).0,
                omega,
            }
            .evaluate(values, time);
        }
        if let Element::Mixer { ratio, .. } = branch.element {
            return Element::Mixer {
                hertz: 0.0,
                phase,
                ratio,
            }
            .evaluate(values, 0.0);
        }
        if let Element::RadioTransmitter { ref audio, .. } = branch.element {
            return Element::Mixer {
                hertz: 0.0,
                phase,
                ratio: 0.5 * (1.0 + audio.voltage(time).clamp(-1.0, 1.0)),
            }
            .evaluate(values, 0.0);
        }
        Element::DcVoltageSource {
            volts: branch.element.source_voltage(phase).unwrap(),
        }
        .evaluate(values, 0.0)
    } else {
        branch.element.evaluate(values, time)
    }
}

/// Compare representable endpoints when deciding whether another reduction is possible. Near t=1,
/// adding 1e−12 can produce a step slightly larger than the floor.
pub(crate) fn reduced_step(start: f64, end: f64, proposed: f64, minimum: f64) -> Option<f64> {
    let next = proposed.max(minimum);
    let next_end = start + next;
    if next_end > start && next_end < end {
        return Some(next);
    }
    // If a shorter duration rounds to the same rejected endpoint, try the preceding representable
    // time and check the step floor.
    let previous = end.next_down();
    let previous_step = (previous - start).max(minimum);
    (next.is_finite() && next_end == end && previous > start && start + previous_step < end)
        .then_some(previous_step)
}
