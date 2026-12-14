mod carrier;
mod scalar;
use super::*;
use crate::solver::{SolveError, cooperative::checkpoint, progress, sparse::Matrix};

// A⁻¹ converts stage charge increments to time derivatives.
pub(super) const INVERSE: [[f64; 2]; 2] = [[1.5, 0.5], [-4.5, 2.5]];

#[derive(Clone, Copy)]
pub(super) enum StageAssembly<'a> {
    Full,
    Lobatto(Option<&'a crate::state::RadioPrediction>),
    Automatic,
    Ripple(&'a bridge::Ripple),
    Choke(&'a choke_mode::FittedStep),
    Magnetic(&'a magnetic::Step),
    Winding { forced: bool, endpoint: bool },
    RequirePorts,
    PolishBridge(&'a [Vec<f64>; 2]),
    Partition(ringing::Partition<'a>),
}

// The layout owns the row maps, while parameter edits can change which
// devices are affine. Keep one immutable plan per equation mode and owner.
#[derive(Default)]
pub(crate) struct StageAssemblyCache {
    buffers: std::sync::Mutex<SolverWorkspace>,
    matrix: std::sync::Mutex<Matrix>,
    slots: [std::sync::Mutex<Option<std::sync::Arc<StageDevices>>>; 2],
}

// A future takes the buffers out of the cache before its first suspension.
// Concurrent or nested solves get independent storage. No guard crosses await.
#[derive(Default)]
struct SolverWorkspace {
    peaks: Vec<(f64, f64)>,
    readings: Vec<dc::BranchOperatingPoint>,
    recovery: crate::solver::sparse::reduction::RecoveryWorkspace,
    ports: stage_ports::PortWorkspace,
    rhs: Vec<f64>,
    anchor: Vec<f64>,
    delta: Vec<f64>,
    base_residual: Vec<f64>,
    base_tolerance: Vec<f64>,
    candidate: Vec<f64>,
    residual: Vec<f64>,
    tolerance: Vec<f64>,
}

struct StageLease<'a> {
    owner: &'a std::sync::Mutex<SolverWorkspace>,
    buffers: SolverWorkspace,
}

impl Drop for StageLease<'_> {
    fn drop(&mut self) {
        *self.owner.lock().unwrap() = std::mem::take(&mut self.buffers);
    }
}

impl StageAssemblyCache {
    pub(super) fn take_peaks(&self) -> Vec<(f64, f64)> {
        std::mem::take(&mut self.buffers.lock().unwrap().peaks)
    }

    pub(super) fn recycle_peaks(&self, mut peaks: Vec<(f64, f64)>) {
        peaks.clear();
        self.buffers.lock().unwrap().peaks = peaks;
    }

    pub(super) fn feed_forward(&self, c: &TransientCircuit) -> bool {
        let plan = self.slots[0].lock().unwrap().clone();
        plan.is_some_and(|plan| {
            std::sync::Arc::ptr_eq(&plan.branches, &c.branches) && plan.carrier.feed_forward()
        })
    }

    fn lease(&self, len: usize) -> StageLease<'_> {
        let mut buffers = std::mem::take(&mut *self.buffers.lock().unwrap());
        let SolverWorkspace {
            peaks: _,
            readings: _,
            recovery: _,
            ports: _,
            rhs,
            anchor,
            delta,
            base_residual,
            base_tolerance,
            candidate,
            residual,
            tolerance,
        } = &mut buffers;
        for row in [
            rhs,
            anchor,
            delta,
            base_residual,
            base_tolerance,
            candidate,
            residual,
            tolerance,
        ] {
            row.resize(len, 0.);
        }
        buffers.anchor.fill(0.);
        buffers.delta.fill(0.);
        buffers.base_residual.fill(0.);
        buffers.base_tolerance.fill(1e-12);
        StageLease {
            owner: &self.buffers,
            buffers,
        }
    }
}

struct StageDevices {
    branches: std::sync::Arc<Vec<DcBranch>>,
    scalar: Vec<Option<scalar::Scalar>>,
    affine_storage: Option<scalar::AffineStorage>,
    affine: Vec<usize>,
    nonlinear: Vec<usize>,
    junctions: Vec<crate::solver::newton::Junction>,
    changing_rows: Vec<usize>,
    split_current_rows: Vec<usize>,
    reusable_jacobian: bool,
    ports: Option<stage_ports::PortPlan>,
    radio_rows: Vec<usize>,
    high_impedance: Vec<(usize, f64)>,
    radio_cache: crate::solver::sparse::row_update::Cache,
    carrier: carrier::Cache,
}

fn radio_stamp(
    branch: &DcBranch,
    values: &[f64],
    phases: &Phases,
) -> Result<crate::model::radio_ports::Stamp, Diagnostic> {
    use crate::model::radio_ports;
    Ok(match branch.element {
        Element::Mixer { ratio, .. } => {
            let phase = phases
                .get(&branch.clock_id())
                .ok_or_else(|| rejected("Missing accepted source clock"))?;
            radio_ports::turns(values, ratio * crate::model::catalog::sin_cos(*phase).1)
        }
        Element::ControlledGain {
            full_scale,
            bias,
            span,
        } => radio_ports::controlled_gain(values, full_scale, bias, span),
        Element::AntennaPair { siemens, coupling } => {
            radio_ports::antenna_pair(values, siemens, coupling)
        }
        _ => unreachable!(),
    })
}

fn variable_stage_branch(branch: &DcBranch, full: bool) -> bool {
    (branch.element.is_nonlinear()
        && (full || branch.element.fixed_resistance_thermal_row().is_none()))
        || (!full
            && matches!(
                branch.element,
                Element::FieldAcShaft { .. } | Element::Mixer { .. }
            ))
}

impl StageAssemblyCache {
    async fn devices(
        &self,
        circuit: &TransientCircuit,
        full: bool,
    ) -> std::sync::Arc<StageDevices> {
        let slot = &self.slots[usize::from(full)];
        if let Some(plan) = slot
            .lock()
            .unwrap()
            .as_ref()
            .filter(|plan| std::sync::Arc::ptr_eq(&plan.branches, &circuit.branches))
            .cloned()
        {
            return plan;
        }
        let mut plan = StageDevices {
            branches: circuit.branches.clone(),
            scalar: Vec::with_capacity(circuit.branches.len()),
            affine_storage: None,
            affine: Vec::new(),
            nonlinear: Vec::new(),
            junctions: Vec::new(),
            changing_rows: Vec::new(),
            split_current_rows: Vec::new(),
            reusable_jacobian: !full,
            ports: None,
            radio_rows: Vec::new(),
            high_impedance: Vec::new(),
            radio_cache: Default::default(),
            carrier: Default::default(),
        };
        let n = circuit.layout.size;
        let mut changing = vec![false; n];
        for (i, branch) in circuit.branches.iter().enumerate() {
            checkpoint().await;
            plan.scalar.push(if full {
                None
            } else {
                scalar::Scalar::compile(&branch.element, &circuit.layout.mappings[i])
            });
            // Other linear models can depend on time or phase.
            plan.reusable_jacobian &= branch.element.is_nonlinear()
                || matches!(
                    branch.element,
                    Element::DcVoltageSource { .. }
                        | Element::SineVoltageSource { .. }
                        | Element::ShaftBoundary { .. }
                        | Element::AcShaft { .. }
                        | Element::FieldShaft { .. }
                        | Element::FieldAcShaft { .. }
                        | Element::IdealTransformer { .. }
                        | Element::Mixer { .. }
                        | Element::AntennaPair { .. }
                        | Element::Resistor { .. }
                        | Element::Meter { .. }
                        | Element::Capacitor { .. }
                        | Element::Inductor { .. }
                        | Element::Windings(_)
                        | Element::Relay { .. }
                );
            if !variable_stage_branch(branch, full) {
                plan.affine.push(i);
                continue;
            }
            plan.nonlinear.push(i);
            let map = &circuit.layout.mappings[i];
            crate::solver::newton::Junction::collect(branch, map, &mut plan.junctions);
            let ports = if !full
                && matches!(
                    branch.element,
                    Element::Rectifier(_) | Element::Insulation(_)
                ) {
                plan.split_current_rows
                    .extend(map[2..].iter().flatten().copied());
                &map[..2]
            } else {
                &map[..]
            };
            for &row in ports.iter().flatten() {
                changing[row] = true;
            }
        }
        if !full {
            plan.ports = stage_ports::PortPlan::compile(circuit, &plan.nonlinear);
            if plan.ports.is_some() {
                plan.affine_storage = scalar::AffineStorage::compile(&circuit.branches);
            }
        }
        plan.changing_rows
            .extend((0..2 * n).filter(|&row| changing[row % n]));
        if plan.reusable_jacobian
            && n <= 256
            && plan
                .nonlinear
                .iter()
                .any(|&i| matches!(circuit.branches[i].element, Element::Mixer { .. }))
        {
            for &i in &plan.nonlinear {
                let map = &circuit.layout.mappings[i];
                let locals: &[usize] = match circuit.branches[i].element {
                    Element::Mixer { .. } | Element::ControlledGain { .. } => &[2, 4],
                    Element::Diode { .. } => &[2],
                    Element::Rectifier(_) | Element::Insulation(_) => &[0, 1],
                    _ => {
                        plan.radio_rows.clear();
                        break;
                    }
                };
                for &local in locals {
                    if let Some(r) = map[local] {
                        plan.radio_rows.extend([r, n + r]);
                    }
                }
            }
            plan.radio_rows.sort_unstable();
            plan.radio_rows.dedup();
            if plan.radio_rows.len() > 24 {
                plan.radio_rows.clear();
            }
            if !full && !plan.radio_rows.is_empty() && !reference_replay() {
                // Converter laws are algebraic. A detector's conduction is
                // nonlinear, but its stored charge is linear in voltage.
                plan.affine_storage = scalar::AffineStorage::compile(&circuit.branches);
                use crate::model::ResidualUnit::{Ampere, Volt};
                use crate::solver::newton::residual_tolerance;
                let crossover_ohms = residual_tolerance(&Volt) / residual_tolerance(&Ampere);
                for &i in &plan.affine {
                    let ohms = match circuit.branches[i].element {
                        Element::Resistor { ohms } => ohms,
                        Element::ThermalResistor(m) if m.coefficient_per_kelvin == 0.0 => {
                            m.ambient_ohms
                        }
                        _ => continue,
                    };
                    if ohms > crossover_ohms {
                        plan.high_impedance.push((i, ohms));
                    }
                }
            }
        }
        let plan = std::sync::Arc::new(plan);
        *slot.lock().unwrap() = Some(plan.clone());
        plan
    }
}

// Bind both heap-backed models and fixed-size electrothermal stamps to the
// same stage assembly loop. Both evaluations live through the coupled stamp.
enum StageEvaluation {
    General(crate::model::Evaluation),
    Passive {
        residual: [f64; 3],
        jacobian: [f64; 9],
        charge: [f64; 3],
        qjac: [f64; 9],
        current_constraint: bool,
    },
    Thermal {
        balance: crate::model::thermal::ThermalBalance,
        charge: [f64; 4],
        qjac: [f64; 16],
        current_constraint: bool,
    },
}

struct StageView<'a> {
    residual: &'a [f64],
    residual_units: &'a [crate::model::ResidualUnit],
    residual_jacobian: &'a [f64],
    charge: &'a [f64],
    charge_jacobian: &'a [f64],
}

impl StageEvaluation {
    fn view(&self) -> StageView<'_> {
        use crate::model::ResidualUnit::{Ampere, Volt, Watt};
        match self {
            Self::General(e) => StageView {
                residual: &e.residual,
                residual_units: &e.residual_units,
                residual_jacobian: &e.residual_jacobian,
                charge: &e.charge,
                charge_jacobian: &e.charge_jacobian,
            },
            Self::Passive {
                residual,
                jacobian,
                charge,
                qjac,
                current_constraint,
            } => StageView {
                residual,
                residual_units: if *current_constraint {
                    &[Ampere, Ampere, Ampere]
                } else {
                    &[Ampere, Ampere, Volt]
                },
                residual_jacobian: jacobian,
                charge,
                charge_jacobian: qjac,
            },
            Self::Thermal {
                balance,
                charge,
                qjac,
                current_constraint,
            } => StageView {
                residual: &balance.residual,
                residual_units: if *current_constraint {
                    &[Ampere, Ampere, Ampere, Watt]
                } else {
                    &[Ampere, Ampere, Volt, Watt]
                },
                residual_jacobian: &balance.jacobian,
                charge,
                charge_jacobian: qjac,
            },
        }
    }
}

struct StageMatrix<'a>(Matrix, &'a std::sync::Mutex<Matrix>);

impl StageAssemblyCache {
    fn matrix_from(&self, fixed: &Matrix) -> StageMatrix<'_> {
        let mut rows = std::mem::take(&mut *self.matrix.lock().unwrap());
        rows.clone_from(fixed);
        StageMatrix(rows, &self.matrix)
    }
}

impl Drop for StageMatrix<'_> {
    fn drop(&mut self) {
        *self.1.lock().unwrap() = std::mem::take(&mut self.0);
    }
}

// Standalone replays hold the integration and error-control policy fixed across tolerances.
pub(crate) fn reference_replay() -> bool {
    static REFERENCE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *REFERENCE.get_or_init(|| {
        ["EM_GAME_REFERENCE", "EM_BRIDGE_REFERENCE"]
            .iter()
            .any(|key| std::env::var(key).as_deref() == Ok("1"))
    })
}

pub(super) fn enabled(open_bridge: bool) -> bool {
    static OVERRIDE: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    OVERRIDE
        .get_or_init(|| std::env::var_os("EM_RADAU").map(|s| s == "1"))
        .unwrap_or(open_bridge)
}

/// Ordinary and sub-clock steps must apply the same matrix bound. A reference
/// that explicitly requests full Radau can use the general sparse solver for
/// both stages even when their combined size exceeds the bitset capacity.
pub(super) fn stage_limit() -> usize {
    if reference_replay() && enabled(false) {
        4 * em_protocol::contract::MAX_BRANCHES
    } else {
        crate::solver::sparse::BITSET_MAX_ROWS / 2
    }
}

pub(super) fn reduced_bridge_enabled() -> bool {
    static REDUCED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    !reference_replay()
        && *REDUCED.get_or_init(|| std::env::var("EM_BRIDGE_REDUCED").as_deref() == Ok("1"))
}

/// Match an unloaded six-pulse bridge after collapsing its winding and wire impedances.
/// Only capacitances across the six junctions are part of this topology.
pub(super) fn is_open_bridge(branches: &[DcBranch]) -> bool {
    use em_protocol::contract::PortId;
    use std::collections::{HashMap, HashSet};
    let shafts: Vec<_> = branches
        .iter()
        .filter(|b| matches!(b.element, Element::AcShaft { .. }))
        .collect();
    if shafts.len() != 3
        || shafts
            .iter()
            .any(|s| s.clock_id() != shafts[0].clock_id() || s.negative != shafts[0].negative)
    {
        return false;
    }
    let mut links = HashMap::<PortId, Vec<PortId>>::new();
    let mut junctions = Vec::new();
    let mut capacitances = Vec::new();
    for b in branches {
        let (a, z) = (b.positive, b.negative);
        links.entry(a).or_default();
        links.entry(z).or_default();
        match b.element {
            Element::AcShaft { .. } => {}
            Element::Rectifier(_) => junctions.push((a, z)),
            Element::Capacitor { .. } => capacitances.push((a, z)),
            Element::Inductor { .. } | Element::Resistor { .. } | Element::ThermalResistor(_) => {
                links.get_mut(&a).unwrap().push(z);
                links.get_mut(&z).unwrap().push(a);
            }
            _ => return false,
        }
    }
    if junctions.len() != 6
        || capacitances
            .iter()
            .any(|&(a, z)| !junctions.contains(&(a, z)) && !junctions.contains(&(z, a)))
    {
        return false;
    }
    let mut group = HashMap::new();
    for &root in links.keys() {
        if group.contains_key(&root) {
            continue;
        }
        group.insert(root, root);
        let mut pending = vec![root];
        while let Some(port) = pending.pop() {
            for &next in &links[&port] {
                if group.insert(next, root).is_none() {
                    pending.push(next);
                }
            }
        }
    }
    let edges: Vec<_> = junctions
        .into_iter()
        .map(|(a, z)| (group[&a], group[&z]))
        .collect();
    let phases: Vec<_> = shafts.iter().map(|s| group[&s.positive]).collect();
    let Some(&(_, positive)) = edges.iter().find(|(a, _)| *a == phases[0]) else {
        return false;
    };
    let Some(&(negative, _)) = edges.iter().find(|(_, z)| *z == phases[0]) else {
        return false;
    };
    let neutral = group[&shafts[0].negative];
    let distinct: HashSet<_> = phases
        .iter()
        .copied()
        .chain([positive, negative, neutral])
        .collect();
    distinct.len() == 6
        && phases
            .iter()
            .all(|&phase| edges.contains(&(phase, positive)) && edges.contains(&(negative, phase)))
}

#[derive(Clone, Default)]
struct CurrentBalance {
    seed_amperes: f64,
    absolute_amperes: f64,
    currents: smallvec::SmallVec<[(usize, f64); 4]>,
}

impl TransientCircuit {
    fn evaluate_stage(
        &self,
        i: usize,
        x: &[f64],
        time: f64,
        phases: &Phases,
        full_equations: bool,
        local_values: &mut Vec<f64>,
    ) -> Result<StageEvaluation, Diagnostic> {
        let branch = &self.branches[i];
        let map = &self.layout.mappings[i];
        if !full_equations
            && matches!(
                branch.element,
                Element::AcShaft { .. } | Element::SineVoltageSource { .. }
            )
        {
            let phase = *phases
                .get(&branch.clock_id())
                .ok_or_else(|| rejected("Missing accepted source clock"))?;
            let volts = branch.element.source_voltage(phase).unwrap();
            let [a, b, amps] = std::array::from_fn(|k| map[k].map_or(0.0, |row| x[row]));
            if ![a, b, amps, volts, time].iter().all(|v| v.is_finite()) || time < 0.0 {
                return Err(rejected("Invalid source stage"));
            }
            return Ok(StageEvaluation::Passive {
                residual: [amps, -amps, a - b - volts],
                jacobian: [0.0, 0.0, 1.0, 0.0, 0.0, -1.0, 1.0, -1.0, 0.0],
                charge: [0.0; 3],
                qjac: [0.0; 9],
                current_constraint: false,
            });
        }
        Self::stage_stamp(
            branch,
            full_equations,
            |k| map[k].map_or(0.0, |row| x[row]),
            || {
                local_values.clear();
                local_values.extend(self.layout.local_values(i, x));
                evaluate_at_phase(branch, local_values, time, phases)
            },
        )
    }

    fn stage_stamp(
        branch: &DcBranch,
        full_equations: bool,
        get: impl Fn(usize) -> f64,
        general: impl FnOnce() -> Result<crate::model::Evaluation, Diagnostic>,
    ) -> Result<StageEvaluation, Diagnostic> {
        if !full_equations
            && matches!(
                branch.element,
                Element::Resistor { .. }
                    | Element::Inductor { .. }
                    | Element::Capacitor { .. }
                    | Element::Diode { .. }
            )
        {
            let amps = get(2);
            branch.element.validate()?;
            let stamp = branch
                .element
                .passive_stamp(get(0) - get(1), amps)
                .expect("scalar passive element")?;
            let [da, db, di] = stamp.derivatives;
            let [qa, qb, qi] = stamp.charge_derivatives;
            return Ok(StageEvaluation::Passive {
                residual: [amps, -amps, stamp.constraint],
                jacobian: [0.0, 0.0, 1.0, 0.0, 0.0, -1.0, da, db, di],
                charge: [0.0, 0.0, stamp.charge],
                qjac: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, qa, qb, qi],
                current_constraint: branch.element.constraint_is_current(),
            });
        }
        if !full_equations
            && matches!(
                branch.element,
                Element::ThermalResistor(_) | Element::Rectifier(_)
            )
        {
            let values = std::array::from_fn::<_, 4, _>(get);
            let (balance, capacity) = match branch.element {
                Element::ThermalResistor(m) => {
                    (m.balance(&values)?, m.heat_capacity_joules_per_kelvin)
                }
                Element::Rectifier(m) => (
                    m.balance(&values)?,
                    m.thermal().heat_capacity_joules_per_kelvin,
                ),
                _ => unreachable!(),
            };
            let mut qjac = [0.0; 16];
            qjac[15] = capacity;
            return Ok(StageEvaluation::Thermal {
                charge: [0.0, 0.0, 0.0, balance.heat_joules],
                balance,
                qjac,
                current_constraint: branch.element.constraint_is_current(),
            });
        }
        general().map(StageEvaluation::General)
    }

    pub(super) async fn verify_stage_residual(
        &self,
        seed: &AcceptedState,
        x: [&[f64]; 2],
        times: [f64; 2],
        phases: &[Phases; 2],
        h: f64,
        threshold: f64,
    ) -> Result<bool, SolveError> {
        let n = self.layout.size;
        let mut lease = self.layout.stage_assembly.lease(2 * n);
        let residual = &mut lease.buffers.base_residual;
        let tolerance = &mut lease.buffers.tolerance;
        tolerance.fill(0.);
        let history = self.storage_history(seed).await?;
        let mut local = Vec::new();
        for i in 0..self.branches.len() {
            checkpoint().await;
            let mut eval =
                |s: usize| self.evaluate_stage(i, x[s], times[s], &phases[s], false, &mut local);
            let evaluations = [eval(0)?, eval(1)?];
            let stages = evaluations.each_ref().map(StageEvaluation::view);
            for s in 0..2 {
                for (r, row) in self.layout.mappings[i].iter().enumerate() {
                    let Some(row) = row else { continue };
                    let j = s * n + row;
                    let mut v = stages[s].residual[r];
                    if let Some(old) = history[i].get(r) {
                        for (stage, weight) in stages.iter().zip(radau::INVERSE[s]) {
                            v += weight * (stage.charge[r] - old) / h;
                        }
                    }
                    residual[j] += v;
                    tolerance[j] =
                        crate::solver::newton::residual_tolerance(&stages[s].residual_units[r]);
                }
            }
        }
        Ok(residual
            .iter()
            .zip(tolerance.iter())
            .all(|(v, t)| v.is_finite() && v.abs() <= threshold * t))
    }

    pub(super) async fn radau_pair(
        &self,
        end: f64,
        middle: f64,
        accuracy: Accuracy,
    ) -> Result<Trial, SolveError> {
        if reduced_bridge_enabled()
            && let Some(bridge) = self
                .plans
                .get()
                .and_then(|p| p.bridge.as_ref())
                .filter(|b| !b.loaded())
        {
            match self
                .radau_trajectories(end, middle, accuracy, Some(bridge))
                .await
            {
                Ok(trial) => return Ok(trial),
                Err(error) if error.retryable() => progress::radau_fallback(),
                Err(error) => return Err(error),
            }
        }
        // Discard both candidate trajectories on fallback, including any completed half step.
        self.radau_trajectories(end, middle, accuracy, None).await
    }

    async fn radau_trajectories(
        &self,
        end: f64,
        middle: f64,
        accuracy: Accuracy,
        bridge: Option<&bridge::Binding>,
    ) -> Result<Trial, SolveError> {
        let (full, (first, half, third, fine)) = crate::solver::cooperative::trajectories(
            true,
            self.radau_step(&self.accepted, end, bridge),
            async {
                let (first, half) = self
                    .radau_protected_step(&self.accepted, middle, bridge)
                    .await?;
                let (third, fine) = self.radau_protected_step(&half, end, bridge).await?;
                Ok((first, half, third, fine))
            },
        )
        .await?;
        let error = self
            .refinement_error(
                &self.accepted,
                &full.1,
                &fine,
                accuracy,
                true,
                end - self.accepted.time_seconds,
            )
            .await?;
        let intermediate = first.into_iter().chain([half]).chain(third).collect();
        Ok(Trial {
            end: fine,
            intermediate,
            error,
            recovered_with_quarters: false,
            game_stage: false,
            retry_boundary: None,
        })
    }

    async fn radau_protected_step(
        &self,
        seed: &AcceptedState,
        end: f64,
        bridge: Option<&bridge::Binding>,
    ) -> Result<(Option<AcceptedState>, AcceptedState), SolveError> {
        let (stage_crossing, endpoint) = self.radau_step(seed, end, bridge).await?;
        let end_crossing = endpoint
            .operating_point
            .branches
            .iter()
            .enumerate()
            .any(|(i, p)| self.protection_triggered(i, p));
        let prefix = if stage_crossing || end_crossing {
            // Only a completed step has a consistent energy and observation ledger for the upper
            // protection bracket.
            let stage_time = seed.time_seconds + (end - seed.time_seconds) / 3.0;
            let (_, prefix) = self.radau_step(seed, stage_time, bridge).await?;
            if stage_crossing
                && !prefix
                    .operating_point
                    .branches
                    .iter()
                    .enumerate()
                    .any(|(i, p)| self.protection_triggered(i, p))
            {
                return Err(SolveError::Subdivide(rejected(
                    "Radau interior crossing requires subdivision",
                )));
            }
            Some(prefix)
        } else {
            None
        };
        Ok((prefix, endpoint))
    }

    async fn radau_step(
        &self,
        seed: &AcceptedState,
        end: f64,
        bridge: Option<&bridge::Binding>,
    ) -> Result<(bool, AcceptedState), SolveError> {
        let h = end - seed.time_seconds;
        let t = [seed.time_seconds + h / 3.0, end];
        if !(seed.time_seconds < t[0] && t[0] < end) {
            return Err(rejected("Radau stages cannot be separated at this time").into());
        }
        let phases = [
            self.phases_after(seed, h / 3.0).await?,
            self.phases_after(seed, h).await?,
        ];
        let [a, b] = match bridge {
            Some(binding) => binding
                .stages(self, seed, end, &phases)
                .await
                .ok_or_else(|| rejected("Reduced Radau bridge requires full equations"))?,
            None => self.full_radau_stages(seed, h, t, &phases).await?,
        };
        let sample = seed.sampler.sample_at_end(seed.time_seconds, end)?;
        let [pa, pb] = phases;
        self.settle_radau(
            seed,
            end,
            h,
            a,
            b,
            pa,
            pb,
            sample,
            false,
            bridge.is_none(),
            Collocation::Radau,
        )
        .await
    }

    pub(super) async fn winding_substep(
        &self,
        seed: &AcceptedState,
        end: f64,
        h: f64,
        near_periodic: bool,
        endpoint: bool,
    ) -> Result<Option<(AcceptedState, Vec<f64>)>, SolveError> {
        let t = [seed.time_seconds + h / 3.0, end];
        let phases = [
            self.phases_after(seed, h / 3.0).await?,
            self.phases_after(seed, h).await?,
        ];
        let mode = StageAssembly::Winding {
            forced: near_periodic,
            endpoint,
        };
        let [a, b] = self.radau_stages(seed, h, t, &phases, mode).await?;
        for (i, branch) in self.branches.iter().enumerate() {
            if let Some((m, r)) = branch.element.thermal_node()
                && let Some(trip) = m.trip_kelvin
            {
                let old = &seed.operating_point.branches[i];
                let (_, upper) = super::game::dense_bounds(
                    old.local_values[r],
                    a.branches[i].local_values[r],
                    b.branches[i].local_values[r],
                );
                let (low_i, high_i) = super::game::dense_bounds(
                    old.current,
                    a.branches[i].current,
                    b.branches[i].current,
                );
                let max_amps = low_i.abs().max(high_i.abs());
                if matches!(
                    branch.element,
                    Element::Rectifier(_) | Element::Insulation(_)
                ) {
                    let (low_v, high_v) = super::game::dense_bounds(
                        old.voltage,
                        a.branches[i].voltage,
                        b.branches[i].voltage,
                    );
                    if branch
                        .element
                        .surge_margin(low_v.abs().max(high_v.abs()), max_amps)
                        .is_some_and(|margin| margin >= 0.0)
                    {
                        return Ok(None);
                    }
                }
                let upper_without_cooling = old.local_values[r]
                    + h * m.ambient_ohms * max_amps.powi(2) / m.heat_capacity_joules_per_kelvin;
                if m.ambient_kelvin + upper.max(upper_without_cooling) >= trip {
                    return Ok(None);
                }
            }
        }
        let [pa, pb] = phases;
        let first_watts = a.branches.iter().map(|p| p.observed_watts).collect();
        let (_, point) = self
            .settle_radau(
                seed,
                end,
                h,
                a,
                b,
                pa,
                pb,
                None,
                false,
                near_periodic,
                Collocation::Radau,
            )
            .await?;
        Ok(Some((point, first_watts)))
    }

    pub(crate) async fn bridge_stage_pair(
        &self,
        seconds: f64,
    ) -> Result<[[dc::DcOperatingPoint; 2]; 2], SolveError> {
        let seed = &self.accepted;
        let end = seed.time_seconds + seconds;
        let h = end - seed.time_seconds;
        let times = [seed.time_seconds + h / 3.0, end];
        if !(seed.time_seconds < times[0] && times[0] < end && end.is_finite()) {
            return Err(rejected("Expected representable bridge stage times").into());
        }
        let phases = [
            self.phases_after(seed, h / 3.0).await?,
            self.phases_after(seed, h).await?,
        ];
        let binding = bridge::Binding::compile(self)
            .or_else(|| bridge::Binding::compile_loaded(self))
            .ok_or_else(|| rejected("Unsupported bridge topology"))?;
        let full = self
            .radau_stages(seed, h, times, &phases, StageAssembly::Full)
            .await?;
        let reduced = binding
            .stages(self, seed, end, &phases)
            .await
            .ok_or_else(|| rejected("Fixed-step reduced bridge requires fallback"))?;
        Ok([full, reduced])
    }

    pub(super) async fn full_radau_stages(
        &self,
        seed: &AcceptedState,
        h: f64,
        t: [f64; 2],
        phases: &[Phases; 2],
    ) -> Result<[dc::DcOperatingPoint; 2], SolveError> {
        if !reference_replay()
            && let Some(bridge) = self.plans.get().and_then(|p| p.bridge.as_ref())
            && (!bridge.loaded() || reduced_bridge_enabled())
        {
            if let Some(stages) = bridge.stages(self, seed, t[1], phases).await {
                return Ok(stages);
            }
            crate::solver::experiment::count(&crate::solver::experiment::FULL_RETRY);
            progress::radau_fallback();
        }
        let mode = if reference_replay() {
            StageAssembly::Full
        } else {
            StageAssembly::Automatic
        };
        self.radau_stages(seed, h, t, phases, mode).await
    }

    pub(crate) async fn compare_port_stages(
        &self,
        seconds: f64,
    ) -> Result<[[dc::DcOperatingPoint; 2]; 2], SolveError> {
        let seed = &self.accepted;
        let end = seed.time_seconds + seconds;
        let h = end - seed.time_seconds;
        let times = [seed.time_seconds + h / 3.0, end];
        if !(seed.time_seconds < times[0] && times[0] < end && end.is_finite()) {
            return Err(rejected("Expected representable stage times").into());
        }
        let phases = [
            self.phases_after(seed, h / 3.0).await?,
            self.phases_after(seed, h).await?,
        ];
        let full = self
            .radau_stages(seed, h, times, &phases, StageAssembly::Full)
            .await?;
        let ports = self
            .radau_stages(seed, h, times, &phases, StageAssembly::RequirePorts)
            .await?;
        Ok([full, ports])
    }

    pub(super) async fn polish_bridge_stages(
        &self,
        seed: &AcceptedState,
        h: f64,
        t: [f64; 2],
        phases: &[Phases; 2],
        candidate: &[Vec<f64>; 2],
    ) -> Option<[dc::DcOperatingPoint; 2]> {
        self.radau_stages(seed, h, t, phases, StageAssembly::PolishBridge(candidate))
            .await
            .ok()
    }

    pub(super) async fn lobatto_stages(
        &self,
        seed: &AcceptedState,
        h: f64,
        t: [f64; 2],
        phases: &[Phases; 2],
    ) -> Result<[dc::DcOperatingPoint; 2], SolveError> {
        let prediction = seed
            .integration_budget
            .radio_prediction
            .as_deref()
            .filter(|p| {
                p.end == seed.time_seconds
                    && p.coefficients.len() == self.layout.size
                    && (0.25..=2.0).contains(&(h / p.step))
            });
        let result = self
            .radau_stages(seed, h, t, phases, StageAssembly::Lobatto(prediction))
            .await;
        // A poor extrapolation must not force a change of integration method.
        if prediction.is_some() && result.as_ref().is_err_and(|e| e.retryable()) {
            return self
                .radau_stages(seed, h, t, phases, StageAssembly::Lobatto(None))
                .await;
        }
        result
    }

    pub(super) async fn radau_stages(
        &self,
        seed: &AcceptedState,
        h: f64,
        t: [f64; 2],
        phases: &[Phases; 2],
        mode: StageAssembly<'_>,
    ) -> Result<[dc::DcOperatingPoint; 2], SolveError> {
        if !matches!(mode, StageAssembly::Partition(_)) {
            ringing::network_solve(seed.time_seconds);
        }
        let rule = if matches!(mode, StageAssembly::Lobatto(_) | StageAssembly::Choke(_)) {
            Collocation::Lobatto
        } else {
            Collocation::Radau
        };
        let full_equations = matches!(
            mode,
            StageAssembly::Full | StageAssembly::PolishBridge(_) | StageAssembly::Partition(_)
        );
        progress::game_stage();
        if self.branches.iter().any(|b| {
            matches!(
                b.element,
                Element::Mixer { .. } | Element::RadioTransmitter { .. }
            )
        }) {
            progress::carrier_step(false);
        }
        let end = t[1];
        // Lobatto's interior point is private to the collocation trial.
        // Waveform probes can read its local coordinates directly.
        let index_stage = (!seed.sampler.channels.is_empty() && rule != Collocation::Lobatto)
            || !matches!(
                mode,
                StageAssembly::Automatic
                    | StageAssembly::Lobatto(_)
                    | StageAssembly::Ripple(_)
                    | StageAssembly::Magnetic(_)
            );
        if !full_equations
            && rule == Collocation::Radau
            && let Some(plan) = self.linear_storage_plan().await?
            && (!matches!(mode, StageAssembly::RequirePorts)
                || self
                    .layout
                    .series
                    .as_ref()
                    .is_some_and(|p| p.reduces_linear_stages()))
        {
            let n = self.layout.size;
            let forcing = matches!(
                mode,
                StageAssembly::Automatic | StageAssembly::Winding { forced: true, .. }
            )
            .then(|| self.radau_forcing(seed, h))
            .flatten()
            .map(|f| f.storage_rows(&self.branches));
            match plan.stages(self, seed, h, phases, forcing.as_deref()).await {
                Ok((x, verified))
                    if match verified {
                        Some(result) => result,
                        None => {
                            self.verify_stage_residual(seed, [&x[..n], &x[n..]], t, phases, h, 1.0)
                                .await?
                        }
                    } =>
                {
                    let (index_first, index_last) = match mode {
                        StageAssembly::Winding { endpoint, .. }
                            if seed.sampler.channels.is_empty() =>
                        {
                            (false, endpoint)
                        }
                        _ => (index_stage, true),
                    };
                    let a =
                        dc::stage_point(&self.branches, t[0], &self.layout, &x[..n], index_first)
                            .await?;
                    let b = dc::stage_point(&self.branches, end, &self.layout, &x[n..], index_last)
                        .await?;
                    return Ok([a, b]);
                }
                Ok(_) => {}
                Err(e)
                    if (self.layout.series.is_some()
                        || plan.has_parallel_storage()
                        || plan.relay_mode)
                        && e.retryable() => {}
                Err(e) => return Err(e),
            }
        }
        let devices = self
            .layout
            .stage_assembly
            .devices(self, full_equations)
            .await;
        let (history, stiff_magnetic, cutsets) = if let Some(plan) = &devices.affine_storage {
            let stiff = plan.stiff(seed, &self.branches, h);
            let rows = if !stiff {
                None
            } else if let Some(rows) = self.cached_winding_rows() {
                (!rows.is_empty()).then_some(rows)
            } else {
                self.short_step_cutsets(&self.storage_history(seed).await?, stiff)?
            };
            (None, stiff, rows)
        } else {
            let history = self.storage_history(seed).await?;
            let stiff_magnetic = history.stiff_magnetic(&self.branches, h);
            let rows = self.short_step_cutsets(&history, stiff_magnetic)?;
            (Some(history), stiff_magnetic, rows)
        };
        let n = self.layout.size;
        let mut lease = self.layout.stage_assembly.lease(2 * n);
        let x = &mut lease.buffers.anchor;
        for (map, point) in self
            .layout
            .mappings
            .iter()
            .zip(&seed.operating_point.branches)
        {
            for (row, value) in map.iter().zip(&point.local_values) {
                if let Some(row) = row {
                    x[*row] = *value;
                    x[n + row] = *value;
                }
            }
        }

        // Lobatto retains the left derivative in both differential stage equations.
        // Algebraic rows still impose the instantaneous constitutive laws.
        let mut initial_residual = StorageHistory::default();
        if rule == Collocation::Lobatto {
            // Include terminal KCL rows, even for pins without a global unknown.
            initial_residual.offsets.reserve(self.branches.len() + 1);
            initial_residual.values.reserve(self.branches.len() * 4);
            initial_residual.offsets.push(0);
            let mut algebraic = vec![0.0; n];
            let mut scale = vec![0.0; n];
            let mut tolerance = vec![0.0; n];
            let mut differential = vec![false; n];
            for (i, (branch, point)) in self
                .branches
                .iter()
                .zip(&seed.operating_point.branches)
                .enumerate()
            {
                // Most receiver branches have a single electrical law. At
                // the left endpoint, only the terminal currents and that
                // law need a consistency check. Fixed-resistance heat has a
                // differential row and is recovered after the stage solve.
                let values = &point.local_values;
                let amps = values[2];
                let volts_ab = values[0] - values[1];
                let scalar = match branch.element {
                    Element::Inductor { .. } => Some((volts_ab, None)),
                    Element::Capacitor { .. } => Some((amps, None)),
                    Element::Resistor { ohms } => Some((volts_ab - ohms * amps, Some(ohms))),
                    Element::ThermalResistor(m) if m.coefficient_per_kelvin == 0.0 => {
                        Some((volts_ab - m.ambient_ohms * amps, Some(m.ambient_ohms)))
                    }
                    Element::DcVoltageSource { volts } => Some((volts_ab - volts, Some(0.0))),
                    Element::SineVoltageSource { .. } | Element::AcShaft { .. } => {
                        let angle = *seed
                            .source_phases
                            .get(&branch.clock_id())
                            .ok_or_else(|| rejected("Missing accepted source clock"))?;
                        Some((
                            volts_ab - branch.element.source_voltage(angle).unwrap(),
                            Some(0.0),
                        ))
                    }
                    _ => None,
                };
                if let Some((constraint, resistance)) = scalar {
                    use crate::model::ResidualUnit::{Ampere, Volt};
                    use crate::solver::newton::residual_tolerance;
                    if !amps.is_finite() || !constraint.is_finite() {
                        return Err(rejected("Invalid scalar endpoint").into());
                    }
                    let pins = &self.layout.mappings[i];
                    for (pin, current) in [(0, amps), (1, -amps)] {
                        if let Some(row) = pins[pin] {
                            algebraic[row] += current;
                            scale[row] += amps.abs();
                            tolerance[row] = residual_tolerance(&Ampere);
                        }
                    }
                    if let Some(row) = pins[2] {
                        if let Some(ohms) = resistance {
                            algebraic[row] += constraint;
                            scale[row] += values[0].abs() + values[1].abs() + (ohms * amps).abs();
                            tolerance[row] = residual_tolerance(&Volt);
                        } else {
                            differential[row] = true;
                        }
                    }
                    initial_residual.values.extend([amps, -amps, constraint]);
                    if matches!(branch.element, Element::ThermalResistor(_)) {
                        differential[pins[3].unwrap()] = true;
                        initial_residual.values.push(0.0);
                    }
                    initial_residual.offsets.push(initial_residual.values.len());
                    continue;
                }
                let initial;
                let radio;
                let stamp = if matches!(
                    branch.element,
                    Element::Mixer { .. }
                        | Element::ControlledGain { .. }
                        | Element::AntennaPair { .. }
                ) {
                    branch.element.validate()?;
                    let values = &point.local_values;
                    if values.len() != branch.element.unknown_count()
                        || !values.iter().all(|v| v.is_finite())
                    {
                        return Err(rejected("Invalid radio endpoint").into());
                    }
                    radio = radio_stamp(branch, values, &seed.source_phases)?;
                    let width = values.len();
                    StageView {
                        residual: &radio.residual[..width],
                        residual_units: &radio.units[..width],
                        residual_jacobian: &radio.jacobian[..width * width],
                        charge: &[0.0; 11][..width],
                        charge_jacobian: &[0.0; 121][..width * width],
                    }
                } else {
                    initial = Self::stage_stamp(
                        branch,
                        false,
                        |k| point.local_values[k],
                        || {
                            evaluate_at_phase(
                                branch,
                                &point.local_values,
                                seed.time_seconds,
                                &seed.source_phases,
                            )
                        },
                    )?;
                    initial.view()
                };
                let pins = &self.layout.mappings[i];
                for (r, &row) in pins.iter().enumerate() {
                    let Some(row) = row else { continue };
                    algebraic[row] += stamp.residual[r];
                    scale[row] += stamp.residual_jacobian[r * pins.len()..(r + 1) * pins.len()]
                        .iter()
                        .zip(&point.local_values)
                        .map(|(j, x)| (j * x).abs())
                        .sum::<f64>();
                    tolerance[row] =
                        crate::solver::newton::residual_tolerance(&stamp.residual_units[r]);
                    differential[row] |= stamp.charge_jacobian
                        [r * pins.len()..(r + 1) * pins.len()]
                        .iter()
                        .any(|&v| v != 0.0);
                }
                initial_residual.values.extend_from_slice(stamp.residual);
                initial_residual.offsets.push(initial_residual.values.len());
            }
            if (0..n).any(|r| {
                !differential[r]
                    && algebraic[r].abs() > tolerance[r] + 32.0 * f64::EPSILON * scale[r]
            }) {
                return Err(SolveError::Subdivide(rejected(
                    "Lobatto requires a consistent left endpoint",
                )));
            }
        }
        let weights = rule
            .weights()
            .map(|row| row.map(|coefficient| coefficient / h));
        let symbolic = self.layout.coupled_pattern();
        progress::newton_trial();
        let assembly = progress::timer();
        let mut forcing_rows = matches!(
            mode,
            StageAssembly::Automatic | StageAssembly::Winding { forced: true, .. }
        )
        .then(|| self.radau_forcing(seed, h))
        .flatten()
        .map(|forcing| forcing.storage_rows(&self.branches));
        if let StageAssembly::Ripple(ripple) = mode {
            let rows = forcing_rows.get_or_insert_with(|| vec![[[0.0; 2]; 2]; self.branches.len()]);
            for item in &ripple.storage {
                for s in 0..2 {
                    rows[item.branch][s][0] += item.derivative[s];
                }
            }
        }
        let forcing_rows = match mode {
            StageAssembly::Magnetic(step) => Some(step.rows.as_slice()),
            StageAssembly::Choke(step) => Some(step.rows.as_slice()),
            _ => forcing_rows.as_deref(),
        };
        let mut local_values = Vec::new();
        let anchor = &*x;
        let scalar_stamp = |i: usize,
                            x: &[f64],
                            increments: &[f64],
                            at_anchor: bool,
                            residual: &mut [f64],
                            tolerance: &mut [f64]|
         -> Result<bool, SolveError> {
            if let Some(row) = &devices.scalar[i] {
                let branch = &self.branches[i];
                row.stamp(
                    x,
                    increments,
                    at_anchor,
                    weights,
                    residual,
                    tolerance,
                    &seed.operating_point.branches[i],
                    || (rule == Collocation::Lobatto).then(|| initial_residual[i][2]),
                    || forcing_rows.as_ref().map(|rows| rows[i]),
                    |s| {
                        let phase = *phases[s]
                            .get(&branch.clock_id())
                            .ok_or_else(|| rejected("Missing accepted source clock"))?;
                        let volts = branch.element.source_voltage(phase).unwrap();
                        if !volts.is_finite() || !t[s].is_finite() || t[s] < 0.0 {
                            return Err(rejected("Invalid source stage").into());
                        }
                        Ok(volts)
                    },
                )?;
                return Ok(true);
            }
            Ok(false)
        };
        let mut stamp = |i: usize,
                         x: &[f64],
                         increments: &[f64],
                         mut jacobian: Option<&mut Matrix>,
                         residual: &mut [f64],
                         tolerance: &mut [f64]|
         -> Result<(), SolveError> {
            let branch = &self.branches[i];
            let thermal = (!full_equations)
                .then(|| branch.element.fixed_resistance_thermal_row())
                .flatten();
            let map = &self.layout.mappings[i];
            // Only the initial stamp passes the immutable anchor itself.
            // Both nodes then share local values and have zero increments.
            let at_anchor = std::ptr::eq(x, anchor.as_slice());
            // With a fixed matrix, only the original equations are needed.
            // Keep the storage increments separate from the node voltages:
            // small changes in winding flux can disappear on a rounded sum.
            if !full_equations
                && jacobian.is_none()
                && rule == Collocation::Radau
                && matches!(branch.element, Element::Windings(_) | Element::Meter { .. })
            {
                use crate::model::ResidualUnit::{Ampere, Volt};
                use crate::solver::newton::residual_tolerance;
                let flux = match branch.element {
                    Element::Windings(model) if !at_anchor => [0, n].map(|offset| {
                        let d = |k: usize| map[k].map_or(0.0, |r| increments[offset + r]);
                        let (primary, secondary) = model.fluxes(d(2), d(4));
                        [-primary, -secondary]
                    }),
                    _ => [[0.0; 2]; 2],
                };
                let mut equations = [0.0; 7];
                for (s, offset) in [0, n].into_iter().enumerate() {
                    if s == 0 || !at_anchor {
                        let get = |k: usize| map[k].map_or(0.0, |row| x[offset + row]);
                        match branch.element {
                            Element::Windings(model) => {
                                equations = model.residual(&std::array::from_fn::<_, 7, _>(get));
                                if !equations.iter().all(|v| v.is_finite()) {
                                    return Err(rejected("Non-finite winding stage").into());
                                }
                            }
                            Element::Meter { ohms } => {
                                let values = std::array::from_fn::<_, 5, _>(get);
                                branch.element.validate()?;
                                if !values.iter().all(|v| v.is_finite()) {
                                    return Err(rejected("Invalid meter stage").into());
                                }
                                equations[..5].copy_from_slice(
                                    &crate::model::element::meter_residual(ohms, &values),
                                );
                            }
                            _ => unreachable!(),
                        }
                    }
                    for equation in &self.layout.assembly[i] {
                        let r = equation.local;
                        let row = offset + equation.global;
                        let voltage =
                            r == 2 || r == 4 && matches!(branch.element, Element::Windings(_));
                        tolerance[row] = residual_tolerance(if voltage { &Volt } else { &Ampere });
                        residual[row] += equations[r];
                        if r == 2 || r == 4 {
                            let port = r / 2 - 1;
                            if let Some(forcing) = &forcing_rows {
                                residual[row] += forcing[i][s][port];
                            }
                            if !at_anchor && matches!(branch.element, Element::Windings(_)) {
                                for j in 0..2 {
                                    residual[row] += weights[s][j] * flux[j][port];
                                }
                            }
                        }
                    }
                }
                return Ok(());
            }
            // A port prediction only needs the original hot-wire residual.
            // Apply the heat capacity to increments before multiplying by 1/h.
            if !full_equations
                && jacobian.is_none()
                && rule == Collocation::Radau
                && let Element::ThermalResistor(m) = branch.element
                && m.coefficient_per_kelvin != 0.0
            {
                use crate::model::ResidualUnit::{Ampere, Volt, Watt};
                use crate::solver::newton::residual_tolerance;
                let temp = map[3].unwrap();
                let heat = [0, n]
                    .map(|offset| m.heat_capacity_joules_per_kelvin * increments[offset + temp]);
                for (s, offset) in [0, n].into_iter().enumerate() {
                    let values = std::array::from_fn::<_, 4, _>(|k| {
                        map[k].map_or(0.0, |row| x[offset + row])
                    });
                    let balance = m.balance(&values)?;
                    for (k, unit) in [Ampere, Ampere, Volt, Watt].iter().enumerate() {
                        if let Some(row) = map[k] {
                            residual[offset + row] += balance.residual[k];
                            tolerance[offset + row] = residual_tolerance(unit);
                        }
                    }
                    for j in 0..2 {
                        residual[offset + temp] += weights[s][j] * heat[j];
                    }
                }
                return Ok(());
            }
            if !full_equations
                && matches!(
                    branch.element,
                    Element::Mixer { .. }
                        | Element::ControlledGain { .. }
                        | Element::AntennaPair { .. }
                )
            {
                branch.element.validate()?;
                for s in 0..2 {
                    let mut local = [0.0; 11];
                    for (v, &row) in local.iter_mut().zip(map) {
                        *v = row.map_or(0.0, |r| x[s * n + r]);
                    }
                    let values = &local[..map.len()];
                    if values.iter().any(|v| !v.is_finite()) {
                        return Err(rejected("Non-finite radio stage").into());
                    }
                    let port = radio_stamp(branch, values, &phases[s])?;
                    for eq in &self.layout.assembly[i] {
                        let row = s * n + eq.global;
                        tolerance[row] =
                            crate::solver::newton::residual_tolerance(&port.units[eq.local]);
                        residual[row] += port.residual[eq.local];
                        if let Some(matrix) = jacobian.as_deref_mut() {
                            for d in &eq.derivatives {
                                let v = port.jacobian[d.local];
                                if v != 0.0 {
                                    matrix.add_bound(
                                        row,
                                        s * n + d.column,
                                        s * eq.width + d.slot,
                                        v,
                                    )?;
                                }
                            }
                        }
                    }
                }
                return Ok(());
            }
            let mut eval = |stage: usize| {
                self.evaluate_stage(
                    i,
                    &x[stage * n..],
                    t[stage],
                    &phases[stage],
                    full_equations,
                    &mut local_values,
                )
            };
            let evaluations = [eval(0)?, eval(1)?];
            let stages = evaluations.each_ref().map(StageEvaluation::view);
            for (s, stage) in stages.iter().enumerate() {
                for equation in &self.layout.assembly[i] {
                    let r = equation.local;
                    let row = s * n + equation.global;
                    // Fixed resistance makes this heat balance downstream of all electrical rows.
                    // Carry seed temperature in the stage vector until the currents converge.
                    if thermal == Some(r) {
                        residual[row] += x[row] - seed.operating_point.branches[i].local_values[r];
                        tolerance[row] = 1e-8;
                        if let Some(matrix) = jacobian.as_deref_mut() {
                            matrix.add_solver(row, row, 1.0)?;
                        }
                        continue;
                    }
                    tolerance[row] =
                        crate::solver::newton::residual_tolerance(&stage.residual_units[r]);
                    residual[row] += stage.residual[r];
                    if rule == Collocation::Lobatto
                        && stage.charge_jacobian[r * map.len()..(r + 1) * map.len()]
                            .iter()
                            .any(|&entry| entry != 0.0)
                    {
                        residual[row] += [0.5, -1.0][s] * initial_residual[i][r];
                    }
                    if let Some(forcing) = &forcing_rows
                        && (r == 2 || r == 4)
                    {
                        residual[row] += forcing[i][s][r / 2 - 1];
                    }
                    for (j, other) in stages.iter().enumerate() {
                        let weight = weights[s][j];
                        if history.as_ref().is_none_or(|q| r < q[i].len()) {
                            // For affine storage, apply the exact charge law to the
                            // Newton increment. Subtracting two rounded fluxes and
                            // dividing by a short step can erase a converged voltage.
                            let d = |c: usize| map[c].map_or(0.0, |col| increments[j * n + col]);
                            let change = match branch.element {
                                Element::Windings(m) if r == 2 => -m.fluxes(d(2), d(4)).0,
                                Element::Windings(m) if r == 4 => -m.fluxes(d(2), d(4)).1,
                                Element::Inductor { henries } if r == 2 => -henries * d(2),
                                Element::Capacitor { farads } if r == 2 => -farads * (d(0) - d(1)),
                                Element::Diode {
                                    junction_farads, ..
                                } if history.is_none() && r == 2 => {
                                    -junction_farads * (d(0) - d(1))
                                }
                                _ if branch
                                    .element
                                    .thermal_node()
                                    .is_some_and(|(_, row)| row == r) =>
                                {
                                    other.charge_jacobian[r * map.len() + r] * d(r)
                                }
                                _ => history.as_ref().map_or(0.0, |q| other.charge[r] - q[i][r]),
                            };
                            residual[row] += weight * change;
                        }
                        let Some(jacobian) = jacobian.as_deref_mut() else {
                            continue;
                        };
                        for d in &equation.derivatives {
                            let k = d.local;
                            let v = weight * other.charge_jacobian[k]
                                + if s == j {
                                    stage.residual_jacobian[k]
                                } else {
                                    0.0
                                };
                            if v != 0.0 {
                                jacobian.add_bound(
                                    row,
                                    j * n + d.column,
                                    j * equation.width + d.slot,
                                    v,
                                )?;
                            }
                        }
                    }
                }
            }
            Ok(())
        };

        if let StageAssembly::Partition(block) = mode {
            let stages = block
                .solve(
                    self,
                    anchor.clone(),
                    cutsets.as_deref().map_or(&[][..], Vec::as_slice),
                    |x, delta, jac, residual, tolerance| {
                        for i in 0..self.branches.len() {
                            stamp(i, x, delta, Some(&mut *jac), residual, tolerance)?;
                        }
                        Ok(())
                    },
                )
                .await?;
            return Ok([
                dc::point(&self.branches, t[0], &self.layout, &stages[..n]).await?,
                dc::point(&self.branches, t[1], &self.layout, &stages[n..]).await?,
            ]);
        }

        // Eliminate i = I(v) from terminal KCL. Neither the junction law nor its
        // differential conductance depends on temperature. Recover current and the
        // two linear thermal stages after the terminal voltages converge.
        let junction_stamp = |i: usize,
                              x: &[f64],
                              mut matrix: Option<&mut Matrix>,
                              residual: &mut [f64]|
         -> Result<(), SolveError> {
            let map = &self.layout.mappings[i];
            for offset in [0, n] {
                let volts =
                    map[0].map_or(0.0, |r| x[offset + r]) - map[1].map_or(0.0, |r| x[offset + r]);
                let (amps, slope) = self.branches[i].element.junction_current(volts).unwrap();
                for (terminal, sign) in [(0, 1.0), (1, -1.0)] {
                    let Some(row) = map[terminal] else { continue };
                    residual[offset + row] += sign * amps;
                    let Some(matrix) = matrix.as_deref_mut() else {
                        continue;
                    };
                    for (pin, orientation) in [(0, 1.0), (1, -1.0)] {
                        if let Some(col) = map[pin] {
                            matrix.add_solver(
                                offset + row,
                                offset + col,
                                sign * orientation * slope,
                            )?;
                        }
                    }
                }
            }
            Ok(())
        };
        let split_rectifier = |i: usize| {
            !full_equations
                && matches!(
                    self.branches[i].element,
                    Element::Rectifier(_) | Element::Insulation(_)
                )
        };
        let mut delta = &mut lease.buffers.delta;
        let reusable = devices.reusable_jacobian;
        // The Arc keeps these exact coefficients immutable across parameter edits.
        let cached = if reusable {
            self.layout
                .fixed_stage
                .lock()
                .unwrap()
                .iter()
                .find(|(cached_rule, step, branches, _)| {
                    *cached_rule == rule
                        && *step == h.to_bits()
                        && std::sync::Arc::ptr_eq(branches, &self.branches)
                })
                .map(|(_, _, _, matrix)| matrix.clone())
        } else {
            None
        };
        let mut assembly_matrix = if cached.is_none() {
            Some(Matrix::new(2 * n)?)
        } else {
            None
        };
        let mut base_residual = &mut lease.buffers.base_residual;
        let mut base_tolerance = &mut lease.buffers.base_tolerance;
        let nonlinear = devices.nonlinear.as_slice();
        let variable = |branch: &DcBranch| variable_stage_branch(branch, full_equations);
        if let Some(matrix) = assembly_matrix.as_mut() {
            for &row in &devices.split_current_rows {
                for offset in [0, n] {
                    matrix.add_solver(offset + row, offset + row, 1.0)?;
                }
            }
        }
        for (index, &i) in devices.affine.iter().enumerate() {
            if index % 16 == 0 || self.layout.mappings[i].len() > 16 {
                checkpoint().await;
            }
            // The Lobatto consistency check already evaluated these affine
            // laws at the anchor. Only the left derivative term differs
            // between the stages. Fixed-wire temperature is recovered later.
            let element = &self.branches[i].element;
            if rule == Collocation::Lobatto
                && !full_equations
                && assembly_matrix.is_none()
                && forcing_rows.is_none()
                && (matches!(
                    element,
                    Element::Capacitor { .. }
                        | Element::Inductor { .. }
                        | Element::Resistor { .. }
                        | Element::DcVoltageSource { .. }
                ) || matches!(element,Element::ThermalResistor(m) if m.coefficient_per_kelvin==0.0))
            {
                use crate::model::ResidualUnit::{Ampere, Volt};
                use crate::solver::newton::residual_tolerance;
                for (r, &row) in self.layout.mappings[i].iter().enumerate() {
                    let Some(row) = row else {
                        continue;
                    };
                    let differential = r == 2
                        && matches!(
                            element,
                            Element::Capacitor { .. } | Element::Inductor { .. }
                        );
                    let tol = if r == 3 {
                        1e-8
                    } else if r == 2 && !element.constraint_is_current() {
                        residual_tolerance(&Volt)
                    } else {
                        residual_tolerance(&Ampere)
                    };
                    let value = if r == 3 { 0.0 } else { initial_residual[i][r] };
                    base_tolerance[row] = tol;
                    base_tolerance[n + row] = tol;
                    base_residual[row] += if differential {
                        value + 0.5 * value
                    } else {
                        value
                    };
                    if !differential {
                        base_residual[n + row] += value;
                    }
                }
                continue;
            }
            if assembly_matrix.is_none()
                && scalar_stamp(
                    i,
                    &anchor,
                    &delta,
                    true,
                    &mut base_residual,
                    &mut base_tolerance,
                )?
            {
                continue;
            }
            stamp(
                i,
                &anchor,
                &delta,
                assembly_matrix.as_mut(),
                &mut base_residual,
                &mut base_tolerance,
            )?;
        }
        progress::fixed_block(assembly, cached.is_some());
        let fixed = cached.unwrap_or_else(|| {
            let matrix = std::sync::Arc::new(assembly_matrix.unwrap());
            if reusable {
                let mut cache = self.layout.fixed_stage.lock().unwrap();
                let capacity = if devices.radio_rows.is_empty() {
                    self.stage_cache_capacity()
                } else {
                    crate::solver::sparse::row_update::CAPACITY
                };
                if cache.len() >= capacity {
                    cache.remove(0);
                }
                cache.push((rule, h.to_bits(), self.branches.clone(), matrix.clone()));
            }
            matrix
        });
        let cutsets = cutsets.as_deref().map_or(&[][..], Vec::as_slice);
        let restore_ohms = |x: &mut [f64], delta: &mut [f64]| {
            // In a high-impedance branch even sub-tolerance current
            // roundoff can leave a large V - RI residual. Restore Ohm's
            // law only for corrections within the KCL absolute floor.
            let floor_a =
                crate::solver::newton::residual_tolerance(&crate::model::ResidualUnit::Ampere);
            for &(i, ohms) in &devices.high_impedance {
                let map = &self.layout.mappings[i];
                let Some(row) = map[2] else {
                    continue;
                };
                for offset in [0, n] {
                    let r = offset + row;
                    let volts = |j: usize| map[j].map_or(0.0, |k| x[offset + k]);
                    let current = (volts(0) - volts(1)) / ohms;
                    if (x[r] - current).abs() <= floor_a {
                        x[r] = current;
                        delta[r] = current - anchor[r];
                    }
                }
            }
        };
        let radio = !devices.radio_rows.is_empty()
            && cutsets.is_empty()
            && !reference_replay()
            && matches!(mode, StageAssembly::Lobatto(_));
        if devices.ports.is_some() || radio {
            // A six-pulse bridge can reuse the conducting pair over longer steps
            // when the idle phase is reconstructed or windings limit the
            // current change. Otherwise cap the predictor
            // horizon to limit wasted work on commutations. These empirical
            // cutoffs affect only the first attempt, never stage acceptance.
            const RINGING_STEP_SECONDS: f64 = 2e-6;
            const LOADED_BRIDGE_STEP_SECONDS: f64 = 16e-6;
            let mut selected = devices
                .ports
                .as_ref()
                .filter(|_| {
                    if rule != Collocation::Radau {
                        return false;
                    }
                    // Winding cutsets are included in the cached port response.
                    // Verify their voltage constraints again after recovery.
                    if self.layout.game_observations.magnetic_bridge {
                        return true;
                    }
                    cutsets.is_empty()
                        && ((self.solve_budget.path == game::SolvePath::Ports
                            && crate::solver::experiment::options().predictors
                            && h <= LOADED_BRIDGE_STEP_SECONDS)
                            || h <= RINGING_STEP_SECONDS
                            || matches!(mode, StageAssembly::Ripple(_))
                            || (h <= LOADED_BRIDGE_STEP_SECONDS
                                && self
                                    .plans
                                    .get()
                                    .and_then(|p| p.bridge.as_ref())
                                    .is_some_and(|b| b.loaded())))
                })
                .and_then(|ports| ports.active(self, nonlinear, &anchor));
            loop {
                let attempt = if let Some(ports) = &devices.ports {
                    self.junction_increments(
                        &fixed,
                        ports,
                        nonlinear,
                        h,
                        cutsets,
                        &anchor,
                        &base_residual,
                        selected.as_deref(),
                        &mut lease.buffers.ports,
                    )
                    .await
                    .ok()
                    .flatten()
                    .map(|(d, c)| (d, Some(c)))
                } else if let StageAssembly::Lobatto(prediction) = mode {
                    devices
                        .radio_increments(
                            self,
                            &fixed,
                            &base_residual,
                            &anchor,
                            phases,
                            h,
                            prediction,
                            &mut lease.buffers.rhs,
                        )
                        .await
                        .map(|d| (d, None))
                } else {
                    None
                };
                if let Some((mut increment, port_correction)) = attempt {
                    // Keep the full residual through the roundoff check and the
                    // first correction. Build the Jacobian only for bounds on
                    // nonlinear rows, replacement constraints or a full solve.
                    let mut candidate = &mut lease.buffers.candidate;
                    let mut residual = &mut lease.buffers.residual;
                    residual.fill(0.);
                    let mut tolerance = &mut lease.buffers.tolerance;
                    tolerance.copy_from_slice(base_tolerance);
                    for pass in 0..=2 {
                        for ((v, x), d) in candidate.iter_mut().zip(anchor).zip(&increment) {
                            *v = x + d;
                        }
                        if let (Some(active), Some(ports)) = (&selected, &devices.ports)
                            && (!active.valid(&candidate)
                                || !ports.recover_heat(h, &anchor, &mut candidate, &mut increment))
                        {
                            break;
                        }
                        if radio {
                            restore_ohms(&mut candidate, &mut increment);
                        }
                        if pass > 0 {
                            residual.fill(0.0);
                            tolerance.copy_from_slice(base_tolerance);
                        }
                        for i in 0..self.branches.len() {
                            if scalar_stamp(
                                i,
                                &candidate,
                                &increment,
                                false,
                                &mut residual,
                                &mut tolerance,
                            )? {
                                continue;
                            }
                            if split_rectifier(i) {
                                junction_stamp(i, &candidate, None, &mut residual)?;
                            } else {
                                stamp(
                                    i,
                                    &candidate,
                                    &increment,
                                    None,
                                    &mut residual,
                                    &mut tolerance,
                                )?;
                            }
                        }
                        let constraints_balanced = [0, n].into_iter().all(|offset| {
                            cutsets.iter().all(|c| {
                                let (residual, scale) = c.coefficients.iter().fold(
                                    (0.0, 0.0),
                                    |(sum, magnitude), &(col, w)| {
                                        let term = w * candidate[offset + col];
                                        (sum + term, magnitude + term.abs())
                                    },
                                );
                                residual.abs()
                                    <= crate::solver::newton::residual_tolerance(
                                        &crate::model::ResidualUnit::Volt,
                                    ) + 32.0 * f64::EPSILON * scale
                            })
                        });
                        let mut assemble = |values: &[f64]| -> Result<StageMatrix<'_>, SolveError> {
                            let mut workspace = self.layout.stage_assembly.matrix_from(&fixed);
                            let mut scratch = vec![0.0; 2 * n];
                            let mut units = base_tolerance.clone();
                            for &i in nonlinear {
                                if split_rectifier(i) {
                                    junction_stamp(
                                        i,
                                        values,
                                        Some(&mut workspace.0),
                                        &mut scratch,
                                    )?;
                                } else {
                                    stamp(
                                        i,
                                        values,
                                        &increment,
                                        Some(&mut workspace.0),
                                        &mut scratch,
                                        &mut units,
                                    )?;
                                }
                            }
                            Ok(workspace)
                        };
                        // The constraint dot products were checked directly above.
                        // Assemble replacement rows only if a correction needs them.
                        let mut workspace = None;
                        let mut balanced = constraints_balanced;
                        for (i, r) in residual.iter().enumerate() {
                            if r.abs() <= tolerance[i] {
                                continue;
                            }
                            if workspace.is_none()
                                && devices.changing_rows.binary_search(&i).is_ok()
                            {
                                workspace = Some(assemble(&candidate)?);
                            }
                            let matrix = workspace.as_ref().map_or(fixed.as_ref(), |w| &w.0);
                            if !(r.abs()
                                <= tolerance[i]
                                    + 32.0 * f64::EPSILON * matrix.row_magnitude(i, &candidate))
                            {
                                balanced = false;
                                break;
                            }
                        }
                        if balanced {
                            if self
                                .recover_collocation_heat(seed, h, &mut candidate, rule, |_, _| {})
                                .is_err()
                            {
                                break;
                            }
                            let first = dc::stage_readings(
                                &self.branches,
                                t[0],
                                &self.layout,
                                &candidate[..n],
                                index_stage,
                                true,
                                std::mem::take(&mut lease.buffers.readings),
                            )
                            .await?;
                            let last = dc::stage_readings(
                                &self.branches,
                                end,
                                &self.layout,
                                &candidate[n..],
                                true,
                                true,
                                Vec::new(),
                            )
                            .await?;
                            if selected.is_some() {
                                crate::solver::experiment::count(
                                    &crate::solver::experiment::ACTIVE_PORTS,
                                );
                            }
                            return Ok([first, last]);
                        }
                        if pass == 2 || radio {
                            break;
                        }
                        if !cutsets.is_empty() && workspace.is_none() {
                            workspace = Some(assemble(&candidate)?);
                        }
                        if let Some(matrix) = workspace.as_mut() {
                            for offset in [0, n] {
                                for c in cutsets {
                                    let row = offset + c.row;
                                    matrix.0.clear_row(row);
                                    for &(col, w) in &c.coefficients {
                                        matrix.0.add_solver(row, offset + col, w)?;
                                    }
                                    residual[row] = matrix.0.row_product(row, &candidate);
                                }
                            }
                        }
                        for r in residual.iter_mut() {
                            *r = -*r;
                        }
                        let correction = if pass == 0
                            && let Some(port_correction) = &port_correction
                        {
                            port_correction.solve(&residual, symbolic).await.ok()
                        } else {
                            None
                        };
                        let dx = if let Some(dx) = correction {
                            dx
                        } else {
                            let matrix = match workspace {
                                Some(w) => w,
                                None => assemble(&candidate)?,
                            };
                            match matrix.0.solve_newton_async(&residual, symbolic).await {
                                Ok(dx) => dx,
                                Err(_) => break,
                            }
                        };
                        for (d, correction) in increment.iter_mut().zip(dx) {
                            *d += correction;
                        }
                    }
                }
                // Retry with every port on commutation or a failed reduction.
                if selected.take().is_none() {
                    break;
                }
                crate::solver::experiment::count(&crate::solver::experiment::PORT_RETRY);
            }
            crate::solver::experiment::count(&crate::solver::experiment::FULL_RETRY);
            progress::radau_fallback();
        }
        let mut x = &mut lease.buffers.candidate;
        x.copy_from_slice(anchor);
        let mut changing = std::borrow::Cow::Borrowed(devices.changing_rows.as_slice());
        if !cutsets.is_empty() {
            let rows = changing.to_mut();
            for cut in cutsets {
                rows.extend([cut.row, n + cut.row]);
            }
            rows.sort_unstable();
            rows.dedup();
        }
        // A radio row update and a converged predictor both bypass the Schur
        // reduction. Defer its preparation until a correction needs it.
        let mut reduction = None;
        let mut prepare_reduction = !full_equations && cutsets.is_empty();
        let fixed_matrix = &fixed;
        let radio_fixed = (!devices.radio_rows.is_empty() && cutsets.is_empty()).then_some(&fixed);
        let fixed = fixed.as_ref();
        let affine = if nonlinear.is_empty() && cutsets.is_empty() && !full_equations {
            Some(
                symbolic
                    .affine_stage(&fixed, h)
                    .await
                    .map_err(SolveError::radau_newton)?,
            )
        } else {
            None
        };
        let mut direct = nonlinear.len() == self.branches.len();
        if let StageAssembly::PolishBridge(candidate) = mode {
            for ((v, d), (&old, &guess)) in x
                .iter_mut()
                .zip(delta.iter_mut())
                .zip(anchor.iter().zip(candidate.iter().flatten()))
            {
                *v = guess;
                *d = guess - old;
            }
            direct = true;
        }
        let mut workspace = self.layout.stage_assembly.matrix_from(fixed);
        let jacobian = &mut workspace.0;
        let mut residual = &mut lease.buffers.residual;
        residual.copy_from_slice(base_residual);
        let mut tolerance = &mut lease.buffers.tolerance;
        tolerance.copy_from_slice(base_tolerance);
        progress::assembled(assembly);

        let mut iterations = 0;
        let mut previous_norm = f64::INFINITY;
        let mut centered_kcl = if stiff_magnetic {
            Some(self.centered_current_balances(seed, full_equations)?)
        } else {
            None
        };
        direct |= centered_kcl.is_some();
        let mut limiting_correction = (0, 0.0, 0.0, 0.0);
        let iteration_limit = if matches!(mode, StageAssembly::PolishBridge(_)) {
            3
        } else {
            20
        };
        // A verification pass at the same iterate needs fresh original
        // residuals but can use exactly the derivatives assembled above it.
        let project_radio = radio_fixed.is_some() && !full_equations && !reference_replay();
        let mut predicted = false;
        if project_radio && let StageAssembly::Lobatto(Some(p)) = mode {
            for (part, r) in delta
                .chunks_exact_mut(n)
                .zip([0.5 * h / p.step, h / p.step])
            {
                let weights = p.weights(r);
                for (row, value) in part.iter_mut().enumerate() {
                    *value = p.increment(row, r, weights);
                }
            }
            if delta.iter().zip(anchor).all(|(v, a)| (v + a).is_finite())
                && devices.junctions.iter().all(|j| {
                    j.damping(&anchor[..n], &delta[..n]) == 1.0
                        && j.damping(&anchor[n..], &delta[n..]) == 1.0
                })
            {
                for (v, d) in x.iter_mut().zip(delta.iter()) {
                    *v += d;
                }
                predicted = true;
            } else {
                delta.fill(0.0);
            }
        }
        let mut undamped = false;
        let mut assembled_at = None;
        while iterations < iteration_limit {
            checkpoint().await;
            crate::solver::replay_profile::full_newton_iteration();
            let _iteration = progress::newton_iteration();
            let assembly = progress::timer();
            // After a full Newton step the remaining nonlinear defect is
            // confined to the device rows. Always exit prediction through
            // the direct pass, which checks every original equation.
            let projected = project_radio && undamped && !direct;
            let reuse = cutsets.is_empty() && assembled_at == Some(iterations);
            if assembled_at.is_some() {
                if !reuse {
                    jacobian.restore_rows(fixed, &changing);
                }
                tolerance.copy_from_slice(base_tolerance);
            }
            assembled_at = Some(iterations);
            if direct {
                residual.fill(0.0);
                for (i, branch) in self.branches.iter().enumerate() {
                    if i % 16 == 0 || self.layout.mappings[i].len() > 16 {
                        checkpoint().await;
                    }
                    // Re-evaluate every original residual. Affine derivatives are already in fixed.
                    if split_rectifier(i) {
                        junction_stamp(i, &x, (!reuse).then_some(&mut *jacobian), &mut residual)?;
                        continue;
                    }
                    if scalar_stamp(i, &x, &delta, false, &mut residual, &mut tolerance)? {
                        continue;
                    }
                    let matrix = (!reuse && variable(branch)).then_some(&mut *jacobian);
                    stamp(i, &x, &delta, matrix, &mut residual, &mut tolerance)?;
                }
            } else {
                // At the anchor the initial residual already holds the affine
                // part. An extrapolated first iterate also needs J * delta.
                if projected {
                    residual.fill(0.0);
                    for &row in &devices.radio_rows {
                        residual[row] = base_residual[row] + fixed.row_product(row, &delta);
                    }
                } else if iterations != 0 || predicted {
                    for (row, value) in residual.iter_mut().enumerate() {
                        if row % 32 == 0 {
                            checkpoint().await;
                        }
                        *value = base_residual[row] + fixed.row_product(row, &delta);
                    }
                }
                for &i in nonlinear {
                    checkpoint().await;
                    if split_rectifier(i) {
                        junction_stamp(i, &x, Some(jacobian), &mut residual)?;
                    } else {
                        stamp(
                            i,
                            &x,
                            &delta,
                            Some(&mut *jacobian),
                            &mut residual,
                            &mut tolerance,
                        )?;
                    }
                }
            }
            let mut original_balances = true;
            if let Some(rows) = &centered_kcl {
                for (r, eq) in rows.iter().enumerate() {
                    let Some(balance) = eq else { continue };
                    for offset in [0, n] {
                        let row = offset + r;
                        let allowance =
                            tolerance[row] + 32.0 * f64::EPSILON * jacobian.row_magnitude(row, &x);
                        original_balances &= residual[row].abs() <= allowance;
                        residual[row] = balance.seed_amperes
                            + balance
                                .currents
                                .iter()
                                .map(|&(col, sign)| sign * delta[offset + col])
                                .sum::<f64>();
                    }
                }
            }
            // Differentiate the regional current constraint at each stage when
            // finite flux makes L/h too large to recover the algebraic voltage.
            for offset in [0, n] {
                for constraint in cutsets {
                    let row = offset + constraint.row;
                    original_balances &= residual[row].abs()
                        <= tolerance[row] + 32.0 * f64::EPSILON * jacobian.row_magnitude(row, &x);
                    jacobian.clear_row(row);
                    for &(column, weight) in &constraint.coefficients {
                        jacobian.add_solver(row, offset + column, weight)?;
                    }
                    residual[row] = jacobian.row_product(row, &x);
                    tolerance[row] = crate::solver::newton::residual_tolerance(
                        &crate::model::ResidualUnit::Volt,
                    );
                }
            }
            progress::assembled(assembly);
            let within = |r: usize| {
                let value = residual[r].abs();
                value <= tolerance[r]
                    || value <= tolerance[r] + 32.0 * f64::EPSILON * jacobian.row_magnitude(r, &x)
            };
            let (balanced, residual_norm) = if projected {
                let rows = &devices.radio_rows;
                (
                    rows.iter().copied().all(within),
                    rows.iter()
                        .map(|&r| residual[r].abs() / tolerance[r])
                        .fold(0.0, f64::max),
                )
            } else {
                (
                    (0..residual.len()).all(within),
                    residual
                        .iter()
                        .zip(tolerance.iter())
                        .map(|(value, scale)| value.abs() / scale)
                        .fold(0.0, f64::max),
                )
            };
            let threshold = crate::solver::experiment::options().newton;
            let verify_early = threshold > 1 && residual_norm <= f64::from(threshold);
            if !direct && (balanced || residual_norm >= previous_norm || verify_early) {
                if verify_early && !balanced && residual_norm < previous_norm {
                    crate::solver::experiment::count(&crate::solver::experiment::DIRECT);
                }
                // Check the original stage equations and their undamped correction at this
                // iterate. Factoring the affine assembly first would discard that solve.
                direct = true;
                continue;
            }
            previous_norm = residual_norm;
            let rhs = &mut lease.buffers.rhs;
            if projected {
                rhs.fill(0.);
                for &r in &devices.radio_rows {
                    rhs[r] = -residual[r];
                }
            } else {
                for (out, &value) in rhs.iter_mut().zip(residual.iter()) {
                    *out = -value;
                }
            }
            let updated = if let Some(base) = radio_fixed {
                devices
                    .radio_cache
                    .solve(
                        base,
                        &devices.radio_rows,
                        jacobian,
                        &rhs,
                        symbolic,
                        projected,
                    )
                    .await
            } else {
                None
            };
            if projected && updated.is_none() {
                direct = true;
                continue;
            }
            if updated.is_none() && prepare_reduction {
                reduction = symbolic
                    .stage_reduction(fixed_matrix, &changing, h)
                    .await
                    .map_err(SolveError::radau_newton)?;
                prepare_reduction = false;
            }
            let reduced = match &reduction {
                _ if updated.is_some() => updated,
                Some(plan) => {
                    if plan.prefer_full_solve()
                        && let Ok(dx) = jacobian.solve_after_reduction(&rhs, symbolic).await
                    {
                        Some(dx)
                    } else {
                        plan.solve_stage(
                            &fixed,
                            jacobian,
                            &changing,
                            &rhs,
                            (!full_equations && !reference_replay() && cutsets.is_empty())
                                .then_some(tolerance.as_slice()),
                            !balanced,
                            &mut lease.buffers.recovery,
                        )
                        .await
                        .map_err(SolveError::radau_newton)?
                    }
                }
                None => None,
            };
            let dx = match reduced {
                Some(dx) => dx,
                None if matches!(mode, StageAssembly::RequirePorts) => {
                    return Err(rejected(
                        "Port stage comparison requires a successful reduced solve",
                    )
                    .into());
                }
                None if reduction.is_some() => {
                    let _timer = crate::solver::replay_profile::Timer::start(
                        crate::solver::replay_profile::Section::StageFallback,
                    );
                    jacobian
                        .solve_after_reduction(&rhs, symbolic)
                        .await
                        .map_err(SolveError::radau_newton)?
                }
                None if affine.is_some() => affine
                    .as_ref()
                    .unwrap()
                    .solve(&rhs, symbolic)
                    .await
                    .map_err(SolveError::radau_newton)?,
                None => jacobian
                    .solve_newton_async(&rhs, symbolic)
                    .await
                    .map_err(SolveError::radau_newton)?,
            };
            lease.buffers.recovery.solution = dx;
            let dx = &lease.buffers.recovery.solution;
            if balanced {
                limiting_correction = dx
                    .iter()
                    .enumerate()
                    .map(|(r, &d)| {
                        let allowance = self.layout.unknown_units[r % n].absolute_tolerance()
                            + 1e-9 * x[r].abs();
                        (r, d, allowance, d.abs() / allowance)
                    })
                    .max_by(|a, b| a.3.total_cmp(&b.3))
                    .unwrap_or((0, 0.0, 0.0, 0.0));
            }
            if balanced && limiting_correction.3 > 1.0 && direct && centered_kcl.is_none() {
                // A rounded ampere residual at a high impedance port can imply a
                // measurable voltage correction. Sum the signed MNA terminal currents
                // at the seed and then apply the independent stage increments.
                centered_kcl = Some(self.centered_current_balances(seed, full_equations)?);
                continue;
            }
            if balanced
                && original_balances
                && limiting_correction.3 <= 1.0
                && !(iterations == 0
                    && !predicted
                    && !matches!(mode, StageAssembly::PolishBridge(_))
                    && [0, n].into_iter().any(|offset| {
                        crate::solver::newton::storage_correction_needed(
                            &self.branches,
                            &self.layout,
                            &x[offset..offset + n],
                            &dx[offset..offset + n],
                        )
                    }))
            {
                if !full_equations {
                    self.recover_collocation_heat(seed, h, &mut x, rule, |_, _| {})?;
                }
                let a = dc::stage_readings(
                    &self.branches,
                    t[0],
                    &self.layout,
                    &x[..n],
                    index_stage,
                    false,
                    std::mem::take(&mut lease.buffers.readings),
                )
                .await?;
                let b = dc::point(&self.branches, end, &self.layout, &x[n..]).await?;
                return Ok([a, b]);
            }
            iterations += 1;
            let mut alpha = 1.0_f64;
            for junction in &devices.junctions {
                checkpoint().await;
                alpha = alpha.min(junction.damping(&x[..n], &dx[..n]));
                alpha = alpha.min(junction.damping(&x[n..], &dx[n..]));
            }
            undamped = alpha == 1.0;
            crate::solver::replay_profile::radau_update(alpha, residual_norm);
            for (r, correction) in dx.iter().copied().enumerate() {
                let change = alpha * correction;
                delta[r] += change;
                x[r] += change;
                if delta[r].abs() <= x[r].abs() {
                    x[r] = anchor[r] + delta[r];
                } else {
                    delta[r] = x[r] - anchor[r];
                }
            }
            if undamped && !direct && project_radio {
                restore_ohms(&mut x, &mut delta);
            }
        }
        residual.fill(0.0);
        for i in 0..self.branches.len() {
            if !scalar_stamp(i, &x, &delta, false, &mut residual, &mut tolerance)? {
                stamp(i, &x, &delta, None, &mut residual, &mut tolerance)?;
            }
        }
        let (r, change, allowance, _) = limiting_correction;
        let reason = format!(
            "Radau coupled Newton iteration failed; correction row={r} change={change:e} allowance={allowance:e} unit={:?}",
            self.layout.unknown_units[r % n]
        );
        Err(SolveError::RadauNewton(
            crate::solver::newton::residual_details(
                &reason,
                &self.branches,
                &self.layout,
                &residual,
                &tolerance,
            ),
        ))
    }

    fn centered_current_balances(
        &self,
        seed: &AcceptedState,
        full_equations: bool,
    ) -> Result<Vec<Option<CurrentBalance>>, SolveError> {
        let mut rows = vec![Some(CurrentBalance::default()); self.layout.node_count];
        for (index, branch) in self.branches.iter().enumerate() {
            let map = &self.layout.mappings[index];
            let old = &seed.operating_point.branches[index].local_values;
            // These two-terminal KCL rows consist solely of the branch current.
            // Storage and temperature enter separate constitutive equations.
            // Eliminated junctions inject I(v) directly at both nodes.
            if !full_equations
                && matches!(
                    branch.element,
                    Element::Rectifier(_) | Element::Insulation(_)
                )
            {
                for &row in map[..2].iter().flatten() {
                    rows[row] = None;
                }
                continue;
            }
            if !full_equations
                && matches!(
                    branch.element,
                    Element::Resistor { .. }
                        | Element::ThermalResistor(_)
                        | Element::Capacitor { .. }
                        | Element::Inductor { .. }
                        | Element::Diode { .. }
                        | Element::DcVoltageSource { .. }
                        | Element::SineVoltageSource { .. }
                        | Element::AcShaft { .. }
                )
                && let Some(current) = map[2]
            {
                for (pin, sign) in [(map[0], 1.0), (map[1], -1.0)] {
                    if let Some(row) = pin
                        && let Some(balance) = &mut rows[row]
                    {
                        balance.seed_amperes += sign * old[2];
                        balance.absolute_amperes += old[2].abs();
                        balance.currents.push((current, sign));
                    }
                }
                continue;
            }
            let equations = evaluate_at_phase(branch, old, seed.time_seconds, &seed.source_phases)?;
            for (r, &row) in map.iter().enumerate() {
                let Some(row) = row.filter(|&r| r < self.layout.node_count) else {
                    continue;
                };
                let Some(balance) = &mut rows[row] else {
                    continue;
                };
                let range = r * map.len()..(r + 1) * map.len();
                let jac = &equations.residual_jacobian[range.clone()];
                let signed_currents = jac.iter().enumerate().all(|(c, &weight)| {
                    weight == 0.0
                        || weight.abs() == 1.0
                            && map[c].is_some_and(|column| {
                                self.layout.unknown_units[column]
                                    == crate::model::UnknownUnit::Ampere
                            })
                });
                // Terminals with storage keep their full nonlinear stamp.
                if !signed_currents
                    || equations.charge_jacobian[range].iter().any(|&v| v != 0.0)
                    || jac.iter().zip(old).map(|(w, x)| w * x).sum::<f64>() != equations.residual[r]
                {
                    rows[row] = None;
                    continue;
                }
                balance.seed_amperes += equations.residual[r];
                balance.absolute_amperes += equations.residual[r].abs();
                for (column, &weight) in map.iter().zip(jac) {
                    if let Some(column) = *column
                        && weight != 0.0
                    {
                        balance.currents.push((column, weight));
                    }
                }
            }
        }
        for balance in rows.iter_mut().flatten() {
            // An accepted seed obeys KCL. A sum inside its own floating-point
            // rounding bound must not inject an impulse when multiplied by L/h.
            if balance.seed_amperes.abs()
                <= balance.currents.len() as f64 * f64::EPSILON * balance.absolute_amperes
            {
                balance.seed_amperes = 0.0;
            }
        }
        Ok(rows)
    }

    pub(super) fn recover_stage_heat(
        &self,
        seed: &AcceptedState,
        h: f64,
        x: &mut [f64],
    ) -> Result<(), SolveError> {
        self.recover_stage_heat_into(seed, h, x, |_, _| {})
    }

    pub(super) fn recover_stage_heat_into(
        &self,
        seed: &AcceptedState,
        h: f64,
        x: &mut [f64],
        record: impl FnMut(usize, [f64; 2]),
    ) -> Result<(), SolveError> {
        self.recover_collocation_heat(seed, h, x, Collocation::Radau, record)
    }

    pub(super) fn recover_collocation_heat(
        &self,
        seed: &AcceptedState,
        h: f64,
        x: &mut [f64],
        rule: Collocation,
        mut record: impl FnMut(usize, [f64; 2]),
    ) -> Result<(), SolveError> {
        let n = self.layout.size;
        for (i, branch) in self.branches.iter().enumerate() {
            let Some(local_row) = matches!(
                branch.element,
                Element::Rectifier(_) | Element::Insulation(_)
            )
            .then_some(3)
            .or_else(|| branch.element.fixed_resistance_thermal_row()) else {
                continue;
            };
            let (model, _) = branch.element.thermal_node().unwrap();
            let old = seed.operating_point.branches[i].local_values[local_row];
            let map = &self.layout.mappings[i];
            // Fixed-resistance heating is downstream of the electrical solve.
            // Only tapped wires need a variable number of local coordinates.
            let loss = [0, n].map(|offset| match branch.element {
                Element::TappedWire(wire) => {
                    wire.fixed_heating_watts(&self.layout.local(i, &x[offset..]))
                }
                Element::Rectifier(_) | Element::Insulation(_) => {
                    let volts = map[0].map_or(0.0, |r| x[offset + r])
                        - map[1].map_or(0.0, |r| x[offset + r]);
                    let amps = branch.element.junction_current(volts).unwrap().0;
                    x[offset + map[2].unwrap()] = amps;
                    volts * amps
                }
                _ => {
                    let amps = x[offset + map[2].unwrap()];
                    model.ambient_ohms * amps * amps
                }
            });
            let rate = h / model.heat_capacity_joules_per_kelvin;
            let cooling = model.conductance_watts_per_kelvin;
            let k = rate * cooling;
            let initial_rate = if rule == Collocation::Lobatto {
                let values = &seed.operating_point.branches[i].local_values;
                let watts = match branch.element {
                    Element::TappedWire(wire) => wire.fixed_heating_watts(values),
                    Element::Rectifier(_) | Element::Insulation(_) => {
                        (values[0] - values[1]) * values[2]
                    }
                    _ => model.ambient_ohms * values[2] * values[2],
                };
                rate * (watts - cooling * old)
            } else {
                0.0
            };
            let forcing = [
                rate * (loss[0] - cooling * old) + 0.5 * initial_rate,
                rate * (loss[1] - cooling * old) - initial_rate,
            ];
            let [[a11, a12], [a21, a22]] = rule.weights();
            let det = (a11 + k) * (a22 + k) - a12 * a21;
            let da = ((a22 + k) * forcing[0] - a12 * forcing[1]) / det;
            let db = (-a21 * forcing[0] + (a11 + k) * forcing[1]) / det;
            let a = old + da;
            let b = old + db;
            if !det.is_finite() || !a.is_finite() || !b.is_finite() {
                return Err(SolveError::Subdivide(rejected(
                    "Thermal stage exceeds coefficient range",
                )));
            }
            let row = self.layout.mappings[i][local_row].unwrap();
            x[row] = a;
            x[n + row] = b;
            record(i, [da, db]);
            if matches!(
                branch.element,
                Element::Rectifier(_) | Element::Insulation(_)
            ) {
                for (stage, offset) in [0, n].into_iter().enumerate() {
                    let values =
                        std::array::from_fn::<_, 4, _>(|j| map[j].map_or(0.0, |r| x[offset + r]));
                    let original = match branch.element {
                        Element::Rectifier(m) => m.balance(&values)?,
                        Element::Insulation(m) => m.balance(&values)?,
                        _ => unreachable!(),
                    };
                    let derivative = model.heat_capacity_joules_per_kelvin
                        * (rule.weights()[stage][0] * (a - old)
                            + rule.weights()[stage][1] * (b - old)
                            - [0.5, -1.0][stage] * initial_rate)
                        / h;
                    let roundoff = 32.0
                        * f64::EPSILON
                        * model.heat_capacity_joules_per_kelvin
                        * (rule.weights()[stage][0].abs() * (old.abs() + a.abs())
                            + rule.weights()[stage][1].abs() * (old.abs() + b.abs()))
                        / h;
                    if original.residual[2].abs()
                        > crate::solver::newton::residual_tolerance(
                            &crate::model::ResidualUnit::Ampere,
                        )
                        || (original.residual[3] + derivative).abs()
                            > roundoff
                                + crate::solver::newton::residual_tolerance(
                                    &crate::model::ResidualUnit::Watt,
                                )
                    {
                        return Err(SolveError::Subdivide(rejected(
                            "Recovered rectifier stage violates its constitutive equation",
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn settle_radau(
        &self,
        seed: &AcceptedState,
        end: f64,
        h: f64,
        a: dc::DcOperatingPoint,
        b: dc::DcOperatingPoint,
        pa: Phases,
        pb: Phases,
        sample: Option<f64>,
        dense: bool,
        collocation: bool,
        rule: Collocation,
    ) -> Result<(bool, AcceptedState), SolveError> {
        let forcing = (collocation && rule == Collocation::Radau)
            .then(|| self.radau_forcing(seed, h))
            .flatten();
        let damping = if rule == Collocation::Radau {
            self.radau_damping(&seed.operating_point, &a, &b, forcing.as_ref())
        } else {
            0.0
        };
        let stage_crossing = a
            .branches
            .iter()
            .enumerate()
            .any(|(i, p)| self.protection_triggered(i, p));
        let mut totals = StageTotals::from_seed(seed);
        let (stage_weight, end_weight, reset_work) = match rule {
            Collocation::Radau => (0.75, 0.25, dense),
            Collocation::Lobatto => {
                self.observe_stage(
                    &mut totals,
                    &seed.operating_point,
                    h / 6.0,
                    0.0,
                    None,
                    &seed.operating_point,
                    &seed.source_phases,
                    false,
                    dense,
                    dense,
                )
                .await?;
                (2.0 / 3.0, 1.0 / 6.0, false)
            }
        };
        self.observe_stage(
            &mut totals,
            &seed.operating_point,
            h * stage_weight,
            h * rule.node(),
            None,
            &a,
            &pa,
            false,
            dense,
            reset_work,
        )
        .await?;
        self.observe_stage(
            &mut totals,
            &a,
            end_weight * h,
            h - h * rule.node(),
            sample,
            &b,
            &pb,
            false,
            dense,
            false,
        )
        .await?;
        let mut endpoint = totals.finish(end, b, pb);
        self.integrate_storage_work(seed, Some(&a), &mut endpoint, rule)?;
        // Only the endpoint escapes the trial. Return private stage storage
        // after the final use, without holding a lock across a suspension.
        let mut readings = a.branches;
        readings.clear();
        self.layout.stage_assembly.buffers.lock().unwrap().readings = readings;
        if let Some(forcing) = forcing {
            forcing.correct_means(&mut endpoint)?;
        }
        endpoint
            .integration_budget
            .work_roundoff
            .add_damping(&mut endpoint.energy, damping);
        if !endpoint.energy.is_finite() {
            return Err(rejected("Non-finite Radau energy").into());
        }
        Ok((stage_crossing, endpoint))
    }

    fn radau_damping(
        &self,
        seed: &dc::DcOperatingPoint,
        first: &dc::DcOperatingPoint,
        end: &dc::DcOperatingPoint,
        forcing: Option<&harmonic::RadauForcing<'_>>,
    ) -> f64 {
        // For quadratic storage, the Runge–Kutta energy defect equals the energy of the increment
        // h·(k1−k2)/4.
        self.branches
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let delta = |j: usize| {
                    let old = seed.branches[i].local_values[j];
                    1.5 * (first.branches[i].local_values[j] - old)
                        - 0.5 * (end.branches[i].local_values[j] - old)
                        - forcing.map_or(0.0, |f| f.damping_increment(i, j))
                };
                match b.element {
                    Element::Capacitor { farads }
                    | Element::Diode {
                        junction_farads: farads,
                        ..
                    } => 0.5 * farads * (delta(0) - delta(1)).powi(2),
                    Element::Inductor { henries } => 0.5 * henries * delta(2).powi(2),
                    Element::Windings(m) => m.energy(delta(2), delta(4)),
                    Element::Bipolar(_) | Element::Mosfet(_) => {
                        let (a, b) = b.element.control_capacitances().unwrap();
                        0.5 * (a * (delta(3) - delta(1)).powi(2)
                            + b * (delta(3) - delta(0)).powi(2))
                    }
                    _ => 0.0,
                }
            })
            .sum()
    }
}
