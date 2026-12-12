use super::*;
use crate::solver::{SolveError, cooperative::checkpoint, progress, sparse::Matrix};

// A⁻¹ converts stage charge increments to time derivatives.
pub(super) const INVERSE: [[f64; 2]; 2] = [[1.5, 0.5], [-4.5, 2.5]];

#[derive(Clone, Copy)]
pub(super) enum StageAssembly<'a> { Full, Lobatto, Automatic, Unforced, RequirePorts, PolishBridge(&'a [Vec<f64>; 2]), Partition(ringing::Partition<'a>) }

// The layout owns the row maps, while parameter edits can change which
// devices are affine. Keep one immutable plan per equation mode and owner.
#[derive(Default)]
pub(crate) struct StageAssemblyCache {
    slots: [std::sync::Mutex<Option<std::sync::Arc<StageDevices>>>; 2],
}

struct StageDevices {
    branches: std::sync::Arc<Vec<DcBranch>>,
    affine: Vec<usize>,
    nonlinear: Vec<usize>,
    junctions: Vec<crate::solver::newton::Junction>,
    changing_rows: Vec<usize>,
    split_current_rows: Vec<usize>,
    reusable_jacobian: bool,
    port_count: Option<usize>,
}

fn variable_stage_branch(branch: &DcBranch, full: bool) -> bool {
    (branch.element.is_nonlinear() && (full || branch.element.fixed_resistance_thermal_row().is_none()))
        || (!full && matches!(branch.element, Element::FieldAcShaft { .. }))
}

impl StageAssemblyCache {
    async fn devices(&self, circuit: &TransientCircuit, full: bool) -> std::sync::Arc<StageDevices> {
        let slot = &self.slots[usize::from(full)];
        if let Some(plan) = slot.lock().unwrap().as_ref()
            .filter(|plan| std::sync::Arc::ptr_eq(&plan.branches, &circuit.branches)).cloned() {
            return plan;
        }
        let mut plan = StageDevices {
            branches: circuit.branches.clone(), affine: Vec::new(), nonlinear: Vec::new(),
            junctions: Vec::new(), changing_rows: Vec::new(), split_current_rows: Vec::new(),
            reusable_jacobian: !full, port_count: Some(0),
        };
        let n = circuit.layout.size;
        let mut changing = vec![false; n];
        for (i, branch) in circuit.branches.iter().enumerate() {
            checkpoint().await;
            // Other linear models can depend on time or phase.
            plan.reusable_jacobian &= branch.element.is_nonlinear() || matches!(branch.element,
                Element::DcVoltageSource { .. } | Element::SineVoltageSource { .. }
                | Element::ShaftBoundary { .. } | Element::AcShaft { .. } | Element::FieldShaft { .. }
                | Element::FieldAcShaft { .. } | Element::IdealTransformer { .. } | Element::Resistor { .. } | Element::Meter { .. }
                | Element::Capacitor { .. } | Element::Inductor { .. } | Element::Windings(_) | Element::Relay { .. });
            if !variable_stage_branch(branch, full) {
                plan.affine.push(i);
                continue;
            }
            plan.nonlinear.push(i);
            plan.port_count = plan.port_count.and_then(|ports| match branch.element {
                Element::Rectifier(_) if !full => Some(ports + 2),
                Element::ThermalResistor(_) if !full => Some(ports + 4),
                _ => None,
            });
            let map = &circuit.layout.mappings[i];
            crate::solver::newton::Junction::collect(branch, map, &mut plan.junctions);
            let ports = if !full && matches!(branch.element, Element::Rectifier(_)) {
                plan.split_current_rows.extend(map[2..].iter().flatten().copied());
                &map[..2]
            } else { &map[..] };
            for &row in ports.iter().flatten() { changing[row] = true; }
        }
        plan.changing_rows.extend((0..2*n).filter(|&row| changing[row % n]));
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
                residual: &e.residual, residual_units: &e.residual_units, residual_jacobian: &e.residual_jacobian,
                charge: &e.charge, charge_jacobian: &e.charge_jacobian,
            },
            Self::Passive { residual, jacobian, charge, qjac, current_constraint } => StageView {
                residual,
                residual_units: if *current_constraint { &[Ampere, Ampere, Ampere] } else { &[Ampere, Ampere, Volt] },
                residual_jacobian: jacobian,
                charge, charge_jacobian: qjac,
            },
            Self::Thermal { balance, charge, qjac } => StageView {
                residual: &balance.residual, residual_units: &[Ampere, Ampere, Volt, Watt],
                residual_jacobian: &balance.jacobian, charge, charge_jacobian: qjac,
            },
        }
    }
}

// A suspended stage owns its working matrix. Only idle row buffers return
// to the current worker, including after cancellation or numerical fallback.
thread_local! {
    static STAGE_MATRIX: std::cell::Cell<Matrix> = std::cell::Cell::default();
}

struct StageMatrix(Matrix);

impl StageMatrix {
    fn from_fixed(fixed: &Matrix) -> Self {
        let mut rows = STAGE_MATRIX.take();
        rows.clone_from(fixed);
        Self(rows)
    }
}

impl Drop for StageMatrix {
    fn drop(&mut self) {
        let _ = STAGE_MATRIX.try_with(|slot| slot.set(std::mem::take(&mut self.0)));
    }
}

// Standalone replays hold the integration and error-control policy fixed across tolerances.
pub(crate) fn reference_replay() -> bool {
    static REFERENCE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *REFERENCE.get_or_init(|| ["EM_GAME_REFERENCE","EM_BRIDGE_REFERENCE"].iter().any(|key|std::env::var(key).as_deref()==Ok("1")))
}

pub(super) fn enabled(open_bridge: bool) -> bool {
    static OVERRIDE: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    OVERRIDE.get_or_init(|| std::env::var_os("EM_RADAU").map(|s| s == "1")).unwrap_or(open_bridge)
}

pub(super) fn reduced_bridge_enabled() -> bool {
    static REDUCED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    !reference_replay() && *REDUCED.get_or_init(|| std::env::var("EM_BRIDGE_REDUCED").as_deref() == Ok("1"))
}

/// Match an unloaded six-pulse bridge after collapsing its winding and wire impedances.
/// Only capacitances across the six junctions are part of this topology.
pub(super) fn is_open_bridge(branches: &[DcBranch]) -> bool {
    use em_protocol::contract::PortId;
    use std::collections::{HashMap, HashSet};
    let shafts: Vec<_> = branches.iter().filter(|b| matches!(b.element, Element::AcShaft { .. })).collect();
    if shafts.len() != 3 ||
        shafts.iter().any(|s| s.clock_id() != shafts[0].clock_id() || s.negative != shafts[0].negative) {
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
    if junctions.len() != 6 || capacitances.iter().any(|&(a,z)|
        !junctions.contains(&(a,z)) && !junctions.contains(&(z,a))) {
        return false;
    }
    let mut group = HashMap::new();
    for &root in links.keys() {
        if group.contains_key(&root) { continue; }
        group.insert(root, root);
        let mut pending = vec![root];
        while let Some(port) = pending.pop() {
            for &next in &links[&port] {
                if group.insert(next, root).is_none() { pending.push(next); }
            }
        }
    }
    let edges: Vec<_> = junctions.into_iter().map(|(a,z)| (group[&a], group[&z])).collect();
    let phases: Vec<_> = shafts.iter().map(|s| group[&s.positive]).collect();
    let Some(&(_, positive)) = edges.iter().find(|(a,_)| *a == phases[0]) else { return false };
    let Some(&(negative, _)) = edges.iter().find(|(_,z)| *z == phases[0]) else { return false };
    let neutral = group[&shafts[0].negative];
    let distinct: HashSet<_> = phases.iter().copied().chain([positive, negative, neutral]).collect();
    distinct.len() == 6 && phases.iter().all(|&phase|
        edges.contains(&(phase, positive)) && edges.contains(&(negative, phase)))
}

#[derive(Clone, Default)]
struct CurrentBalance {
    seed_amperes: f64,
    absolute_amperes: f64,
    currents: Vec<(usize, f64)>,
}

impl TransientCircuit {
    pub(super) async fn radau_pair(
        &self,
        end: f64,
        middle: f64,
        accuracy: Accuracy,
    ) -> Result<Trial, SolveError> {
        if reduced_bridge_enabled()
            && let Some(bridge) = self.plans.get().and_then(|p| p.bridge.as_ref()).filter(|b| !b.loaded())
        {
            match self.radau_trajectories(end, middle, accuracy, Some(bridge)).await {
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
                let (first, half) = self.radau_protected_step(&self.accepted, middle, bridge).await?;
                let (third, fine) = self.radau_protected_step(&half, end, bridge).await?;
                Ok((first, half, third, fine))
            },
        )
        .await?;
        let error = self
            .refinement_error(&self.accepted, &full.1, &fine, accuracy, true, end-self.accepted.time_seconds)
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
            Some(binding) => binding.stages(self, seed, end, &phases).await
                .ok_or_else(|| rejected("Reduced Radau bridge requires full equations"))?,
            None => self.full_radau_stages(seed, h, t, &phases).await?,
        };
        let sample = seed.sampler.sample_at_end(seed.time_seconds, end)?;
        let [pa, pb] = phases;
        self.settle_radau(seed, end, h, a, b, pa, pb, sample, false, bridge.is_none(), Collocation::Radau).await
    }

    pub(super) async fn winding_substep(&self, seed: &AcceptedState, end: f64, near_periodic: bool)
        -> Result<Option<(AcceptedState, Vec<f64>)>, SolveError> {
        let h = end - seed.time_seconds;
        let t = [seed.time_seconds + h / 3.0, end];
        let phases = [self.phases_after(seed, h / 3.0).await?, self.phases_after(seed, h).await?];
        let mode = if near_periodic { StageAssembly::Automatic } else { StageAssembly::Unforced };
        let [a, b] = self.radau_stages(seed, h, t, &phases, mode).await?;
        for (i, branch) in self.branches.iter().enumerate() {
            if let Some((m, r)) = branch.element.thermal_node() && let Some(trip) = m.trip_kelvin {
                let old = &seed.operating_point.branches[i];
                let (_, upper) = super::game::dense_bounds(old.local_values[r],
                    a.branches[i].local_values[r], b.branches[i].local_values[r]);
                let (low_i, high_i) = super::game::dense_bounds(old.current, a.branches[i].current, b.branches[i].current);
                let max_amps = low_i.abs().max(high_i.abs());
                let upper_without_cooling = old.local_values[r]
                    + h * m.ambient_ohms * max_amps.powi(2) / m.heat_capacity_joules_per_kelvin;
                if m.ambient_kelvin + upper.max(upper_without_cooling) >= trip { return Ok(None); }
            }
        }
        let [pa, pb] = phases;
        let first_watts = a.branches.iter().map(|p| p.observed_watts).collect();
        let (_, point) = self.settle_radau(seed, end, h, a, b, pa, pb, None, false, near_periodic, Collocation::Radau).await?;
        Ok(Some((point, first_watts)))
    }

    pub(crate) async fn bridge_stage_pair(&self, seconds: f64)
        -> Result<[[dc::DcOperatingPoint; 2]; 2], SolveError> {
        let seed = &self.accepted;
        let end = seed.time_seconds + seconds;
        let h = end - seed.time_seconds;
        let times = [seed.time_seconds + h/3.0, end];
        if !(seed.time_seconds < times[0] && times[0] < end && end.is_finite()) {
            return Err(rejected("Expected representable bridge stage times").into());
        }
        let phases = [self.phases_after(seed, h/3.0).await?, self.phases_after(seed,h).await?];
        let binding = bridge::Binding::compile(self).or_else(|| bridge::Binding::compile_loaded(self))
            .ok_or_else(|| rejected("Unsupported bridge topology"))?;
        let full = self.radau_stages(seed, h, times, &phases, StageAssembly::Full).await?;
        let reduced = binding.stages(self, seed, end, &phases).await
            .ok_or_else(|| rejected("Fixed-step reduced bridge requires fallback"))?;
        Ok([full, reduced])
    }

    pub(super) async fn full_radau_stages(&self, seed: &AcceptedState, h: f64, t: [f64; 2], phases: &[Phases; 2])
        -> Result<[dc::DcOperatingPoint; 2], SolveError> {
        if !reference_replay()
            && let Some(bridge) = self.plans.get().and_then(|p| p.bridge.as_ref())
            && (!bridge.loaded() || reduced_bridge_enabled()) {
            if let Some(stages) = bridge.stages(self, seed, t[1], phases).await {
                return Ok(stages);
            }
            progress::radau_fallback();
        }
        let mode = if reference_replay() { StageAssembly::Full } else { StageAssembly::Automatic };
        self.radau_stages(seed, h, t, phases, mode).await
    }

    pub(crate) async fn compare_port_stages(&self, seconds: f64)
        -> Result<[[dc::DcOperatingPoint; 2]; 2], SolveError> {
        let seed = &self.accepted;
        let end = seed.time_seconds + seconds;
        let h = end - seed.time_seconds;
        let times = [seed.time_seconds + h / 3.0, end];
        if !(seed.time_seconds < times[0] && times[0] < end && end.is_finite()) {
            return Err(rejected("Expected representable stage times").into());
        }
        let phases = [self.phases_after(seed, h / 3.0).await?, self.phases_after(seed, h).await?];
        let full = self.radau_stages(seed, h, times, &phases, StageAssembly::Full).await?;
        let ports = self.radau_stages(seed, h, times, &phases, StageAssembly::RequirePorts).await?;
        Ok([full, ports])
    }

    pub(super) async fn polish_bridge_stages(&self, seed: &AcceptedState, h: f64, t: [f64; 2],
        phases: &[Phases; 2], candidate: &[Vec<f64>; 2]) -> Option<[dc::DcOperatingPoint; 2]> {
        self.radau_stages(seed, h, t, phases, StageAssembly::PolishBridge(candidate)).await.ok()
    }

    pub(super) async fn lobatto_stages(&self, seed: &AcceptedState, h: f64, t: [f64;2],
        phases: &[Phases;2]) -> Result<[dc::DcOperatingPoint;2],SolveError> {
        self.radau_stages(seed,h,t,phases,StageAssembly::Lobatto).await
    }

    pub(super) async fn radau_stages(&self, seed: &AcceptedState, h: f64, t: [f64; 2],
        phases: &[Phases; 2], mode: StageAssembly<'_>) -> Result<[dc::DcOperatingPoint; 2], SolveError> {
        if !matches!(mode, StageAssembly::Partition(_)) {
            ringing::network_solve(seed.time_seconds);
        }
        let rule = if matches!(mode, StageAssembly::Lobatto) { Collocation::Lobatto } else { Collocation::Radau };
        let full_equations = matches!(mode, StageAssembly::Full | StageAssembly::PolishBridge(_) | StageAssembly::Partition(_));
        progress::game_stage();
        if self.branches.iter().any(|b| matches!(b.element,Element::Mixer{..}|Element::RadioTransmitter{..})) {
            progress::carrier_step(false);
        }
        let end = t[1];
        if !full_equations && rule == Collocation::Radau && let Some(plan) = self.linear_storage_plan().await?
            && (!matches!(mode, StageAssembly::RequirePorts) || self.layout.series.as_ref()
                .is_some_and(|p| p.reduces_linear_stages())) {
            let n = self.layout.size;
            let forcing = matches!(mode, StageAssembly::Automatic).then(|| self.radau_forcing(seed, h))
                .flatten().map(|f| f.storage_rows(&self.branches));
            match plan.stages(self, seed, h, phases, forcing.as_deref()).await {
                Ok((x, verified)) if match verified {
                    Some(result) => result,
                    None => self.verify_stage_residual(seed, [&x[..n], &x[n..]], t, phases, h, 1.0).await?,
                } => {
                    let a = dc::point(&self.branches, t[0], &self.layout, &x[..n]).await?;
                    let b = dc::point(&self.branches, end, &self.layout, &x[n..]).await?;
                    return Ok([a, b]);
                }
                Ok(_) => {}
                Err(e) if (self.layout.series.is_some() || plan.has_parallel_storage() || plan.relay_mode) && e.retryable() => {}
                Err(e) => return Err(e),
            }
        }
        let history = self.storage_history(seed).await?;
        let n = self.layout.size;
        let mut x = vec![0.0; n * 2];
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
        let mut initial_residual = Vec::new();
        if rule == Collocation::Lobatto {
            let mut algebraic = vec![0.0; n];
            let mut scale = vec![0.0; n];
            let mut tolerance = vec![0.0; n];
            let mut differential = vec![false; n];
            for (i,(branch,point)) in self.branches.iter().zip(&seed.operating_point.branches).enumerate() {
                let stamp = evaluate_at_phase(branch,&point.local_values,seed.time_seconds,&seed.source_phases)?;
                let pins = &self.layout.mappings[i];
                for (r,&row) in pins.iter().enumerate() {
                    let Some(row) = row else { continue };
                    algebraic[row] += stamp.residual[r];
                    scale[row] += stamp.residual_jacobian[r*pins.len()..(r+1)*pins.len()].iter()
                        .zip(&point.local_values).map(|(j,x)| (j*x).abs()).sum::<f64>();
                    tolerance[row] = crate::solver::newton::residual_tolerance(&stamp.residual_units[r]);
                    differential[row] |= stamp.charge_jacobian[r*pins.len()..(r+1)*pins.len()].iter().any(|&v| v != 0.0);
                }
                initial_residual.push(stamp.residual.clone());
            }
            if (0..n).any(|r| !differential[r] && algebraic[r].abs() > tolerance[r] + 32.0*f64::EPSILON*scale[r]) {
                return Err(SolveError::Subdivide(rejected("Lobatto requires a consistent left endpoint")));
            }
        }
        let weights = rule.weights().map(|row| row.map(|coefficient| coefficient / h));
        let symbolic = self.layout.coupled_pattern();
        progress::newton_trial();
        let assembly = progress::timer();
        let forcing_rows = matches!(mode, StageAssembly::Automatic)
            .then(|| self.radau_forcing(seed, h)).flatten()
            .map(|forcing| forcing.storage_rows(&self.branches));
        let mut local_values = Vec::new();
        let mut stamp = |i: usize, x: &[f64], increments: &[f64], mut jacobian: Option<&mut Matrix>, residual: &mut [f64],
                     tolerance: &mut [f64]| -> Result<(), SolveError> {
            let branch = &self.branches[i];
            let thermal = (!full_equations).then(||branch.element.fixed_resistance_thermal_row()).flatten();
            let map = &self.layout.mappings[i];
            let mut eval = |stage: usize| -> Result<StageEvaluation, Diagnostic> {
                if !full_equations && matches!(branch.element,
                    Element::Resistor { .. } | Element::Inductor { .. } | Element::Capacitor { .. })
                {
                    let get = |k: usize| map[k].map_or(0.0, |row| x[stage * n + row]);
                    let amps = get(2);
                    branch.element.validate()?;
                    let stamp = branch.element.passive_stamp(get(0) - get(1), amps)
                        .expect("linear passive element")?;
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
                if !full_equations && let Element::ThermalResistor(model) = branch.element {
                    let values = std::array::from_fn::<_, 4, _>(|k| map[k].map_or(0.0, |r| x[stage*n+r]));
                    let balance = model.balance(&values)?;
                    let mut qjac = [0.0; 16];
                    qjac[15] = model.heat_capacity_joules_per_kelvin;
                    return Ok(StageEvaluation::Thermal {
                        charge: [0.0, 0.0, 0.0, balance.heat_joules],
                        balance,
                        qjac,
                    });
                }
                local_values.clear();
                local_values.extend(self.layout.local_values(i, &x[stage * n..]));
                evaluate_at_phase(branch, &local_values, t[stage], &phases[stage]).map(StageEvaluation::General)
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
                        if let Some(matrix)=jacobian.as_deref_mut() {matrix.add_solver(row,row,1.0)?;}
                        continue;
                    }
                    tolerance[row] =
                        crate::solver::newton::residual_tolerance(&stage.residual_units[r]);
                    residual[row] += stage.residual[r];
                    if rule == Collocation::Lobatto && stage.charge_jacobian[r*map.len()..(r+1)*map.len()]
                        .iter().any(|&entry| entry != 0.0) {
                        residual[row] += [0.5,-1.0][s] * initial_residual[i][r];
                    }
                    if let Some(forcing) = &forcing_rows && (r == 2 || r == 4) {
                        residual[row] += forcing[i][s][r / 2 - 1];
                    }
                    for (j, other) in stages.iter().enumerate() {
                        let weight = weights[s][j];
                        if let Some(old) = history[i].get(r) {
                            // For affine storage, apply the exact charge law to the
                            // Newton increment. Subtracting two rounded fluxes and
                            // dividing by a short step can erase a converged voltage.
                            let d = |c: usize| map[c].map_or(0.0, |col| increments[j*n + col]);
                            let change = match branch.element {
                                Element::Windings(m) if r == 2 => -m.fluxes(d(2), d(4)).0,
                                Element::Windings(m) if r == 4 => -m.fluxes(d(2), d(4)).1,
                                Element::Inductor { henries } if r == 2 => -henries*d(2),
                                Element::Capacitor { farads } if r == 2 => -farads*(d(0)-d(1)),
                                _ if branch.element.thermal_node().is_some_and(|(_,row)| row == r) =>
                                    other.charge_jacobian[r*map.len()+r]*d(r),
                                _ => other.charge[r] - old,
                            };
                            residual[row] += weight * change;
                        }
                        let Some(jacobian) = jacobian.as_deref_mut() else { continue };
                        for d in &equation.derivatives {
                            let k = d.local;
                            let v = weight * other.charge_jacobian[k]
                                + if s == j { stage.residual_jacobian[k] } else { 0.0 };
                            if v != 0.0 {
                                jacobian.add_bound(row, j * n + d.column, j * equation.width + d.slot, v)?;
                            }
                        }
                    }
                }
            }
            Ok(())
        };

        if let StageAssembly::Partition(block) = mode {
            let cutsets = self.short_step_cutsets(&history, h)?;
            let stages = block.solve(self, x, cutsets.as_deref().map_or(&[][..], Vec::as_slice),
                |x, delta, jac, residual, tolerance| {
                    for i in 0..self.branches.len() {
                        stamp(i, x, delta, Some(&mut *jac), residual, tolerance)?;
                    }
                    Ok(())
                }).await?;
            return Ok([
                dc::point(&self.branches, t[0], &self.layout, &stages[..n]).await?,
                dc::point(&self.branches, t[1], &self.layout, &stages[n..]).await?,
            ]);
        }

        // Eliminate i = I(v) from terminal KCL. Neither the junction law nor its
        // differential conductance depends on temperature. Recover current and the
        // two linear thermal stages after the terminal voltages converge.
        let junction_stamp = |i: usize, x: &[f64], matrix: &mut Matrix, residual: &mut [f64]| -> Result<(), SolveError> {
            let Element::Rectifier(model) = self.branches[i].element else { unreachable!() };
            let map = &self.layout.mappings[i];
            for offset in [0,n] {
                let volts = map[0].map_or(0.0, |r| x[offset+r]) - map[1].map_or(0.0, |r| x[offset+r]);
                let (amps, slope) = model.characteristic(volts);
                for (terminal, sign) in [(0,1.0),(1,-1.0)] {
                    let Some(row) = map[terminal] else { continue };
                    residual[offset+row] += sign*amps;
                    for (pin, orientation) in [(0,1.0),(1,-1.0)] {
                        if let Some(col) = map[pin] {
                            matrix.add_solver(offset+row, offset+col, sign*orientation*slope)?;
                        }
                    }
                }
            }
            Ok(())
        };
        let split_rectifier = |i: usize| !full_equations && matches!(self.branches[i].element, Element::Rectifier(_));
        let anchor = x.clone();
        let mut delta = vec![0.0; 2 * n];
        let devices = self.layout.stage_assembly.devices(self, full_equations).await;
        let reusable = devices.reusable_jacobian;
        // The Arc keeps these exact coefficients immutable across parameter edits.
        let cached = if reusable {
            self.layout.fixed_stage.lock().unwrap().iter().find(|(cached_rule, step, branches, _)|
                *cached_rule == rule && *step == h.to_bits() && std::sync::Arc::ptr_eq(branches, &self.branches)
            ).map(|(_, _, _, matrix)| matrix.clone())
        } else { None };
        let mut assembly_matrix=if cached.is_none(){Some(Matrix::new(2*n)?)}else{None};
        let mut base_residual = vec![0.0; 2 * n];
        let mut base_tolerance = vec![1e-12; 2 * n];
        let nonlinear = devices.nonlinear.as_slice();
        let variable = |branch: &DcBranch| variable_stage_branch(branch, full_equations);
        if let Some(matrix) = assembly_matrix.as_mut() {
            for &row in &devices.split_current_rows {
                for offset in [0,n] { matrix.add_solver(offset+row, offset+row, 1.0)?; }
            }
        }
        for &i in &devices.affine {
            checkpoint().await;
            stamp(i, &anchor, &delta, assembly_matrix.as_mut(), &mut base_residual, &mut base_tolerance)?;
        }
        progress::fixed_block(assembly,cached.is_some());
        let fixed=cached.unwrap_or_else(|| {
            let matrix=std::sync::Arc::new(assembly_matrix.unwrap());
            if reusable {
                let mut cache = self.layout.fixed_stage.lock().unwrap();
                if cache.len() == 4 { cache.remove(0); }
                cache.push((rule, h.to_bits(), self.branches.clone(), matrix.clone()));
            }
            matrix
        });
        let cutsets = self.short_step_cutsets(&history, h)?;
        let cutsets = cutsets.as_deref().map_or(&[][..], Vec::as_slice);
        // Dense port Newton solves for one junction voltage or two thermal
        // variables per stage. Bound the dense work independently of wiring.
        if devices.port_count.is_some_and(|ports| ports > 0 && ports <= 64 && ports < 2 * n)
        {
            if let Ok(Some((mut increment, port_correction))) = self.junction_increments(
                &fixed, nonlinear, h, cutsets, &anchor, &base_residual,
            ).await {
                let mut workspace = StageMatrix::from_fixed(&fixed);
                for polish in 0..3 {
                    let mut candidate: Vec<_> = anchor.iter().zip(&increment).map(|(x,d)| x+d).collect();
                    let mut residual = vec![0.0; 2*n];
                    let mut tolerance = base_tolerance.clone();
                    let jacobian = &mut workspace.0;
                    if polish > 0 { jacobian.clone_from(&fixed); }
                    for i in 0..self.branches.len() {
                        if split_rectifier(i) {
                            junction_stamp(i,&candidate,jacobian,&mut residual)?;
                        } else {
                            let matrix = variable(&self.branches[i]).then_some(&mut *jacobian);
                            stamp(i,&candidate,&increment,matrix,&mut residual,&mut tolerance)?;
                        }
                    }
                    let constraints_balanced = [0, n].into_iter().all(|offset|
                        cutsets.iter().all(|c| {
                            let (residual, scale) = c.coefficients.iter().fold((0.0, 0.0),
                                |(sum, magnitude), &(col, w)| {
                                    let term = w * candidate[offset + col];
                                    (sum + term, magnitude + term.abs())
                                });
                            residual.abs() <= crate::solver::newton::residual_tolerance(
                                &crate::model::ResidualUnit::Volt) + 32.0 * f64::EPSILON * scale
                        }));
                    if constraints_balanced && residual.iter().enumerate().all(|(i,r)| r.abs() <= tolerance[i]
                        + 32.0*f64::EPSILON*jacobian.row_magnitude(i,&candidate))
                        && self.recover_collocation_heat(seed,h,&mut candidate,rule,|_,_| {}).is_ok()
                    {
                        let first = dc::point(&self.branches,t[0],&self.layout,&candidate[..n]).await?;
                        let last = dc::point(&self.branches,end,&self.layout,&candidate[n..]).await?;
                        return Ok([first,last]);
                    }
                    if polish == 2 { break; }
                    // Correct recovery roundoff against the assembled stage equations.
                    for offset in [0,n] {
                        for c in cutsets {
                            let row = offset+c.row;
                            jacobian.clear_row(row);
                            for &(col,w) in &c.coefficients { jacobian.add_solver(row,offset+col,w)?; }
                            residual[row] = jacobian.row_product(row,&candidate);
                        }
                    }
                    for r in &mut residual { *r = -*r; }
                    let correction = if polish == 0 {
                        port_correction.solve(&residual, symbolic).await.ok()
                    } else { None };
                    let dx = match correction {
                        Some(dx) => dx,
                        None => match jacobian.solve_newton_async(&residual, symbolic).await {
                            Ok(dx) => dx,
                            Err(_) => break,
                        }
                    };
                    for (d,correction) in increment.iter_mut().zip(dx) { *d += correction; }
                }
            }
            progress::radau_fallback();
        }
        let mut changing = std::borrow::Cow::Borrowed(devices.changing_rows.as_slice());
        if !cutsets.is_empty() {
            let rows = changing.to_mut();
            for cut in cutsets { rows.extend([cut.row, n + cut.row]); }
            rows.sort_unstable();
            rows.dedup();
        }
        let reduction = if full_equations || !cutsets.is_empty() { None } else { symbolic.stage_reduction(&fixed, &changing, h).await.map_err(SolveError::radau_newton)? };
        let fixed = fixed.as_ref();
        let affine=if nonlinear.is_empty() && cutsets.is_empty() && !full_equations {
            Some(symbolic.affine_stage(&fixed,h).await.map_err(SolveError::radau_newton)?)
        } else {None};
        let mut direct = nonlinear.len() == self.branches.len();
        if let StageAssembly::PolishBridge(candidate) = mode {
            for ((v, d), (&old, &guess)) in x.iter_mut().zip(&mut delta)
                .zip(anchor.iter().zip(candidate.iter().flatten())) {
                *v = guess;
                *d = guess - old;
            }
            direct = true;
        }
        let mut workspace = StageMatrix::from_fixed(fixed);
        let jacobian = &mut workspace.0;
        let mut residual = base_residual.clone();
        let mut tolerance = base_tolerance.clone();
        progress::assembled(assembly);

        let mut iterations = 0;
        let mut previous_norm = f64::INFINITY;
        let stiff_magnetic = self.branches.iter().zip(history.rows()).any(|(branch, q)| {
            matches!(branch.element, Element::Inductor { .. } | Element::Windings(_))
                && q.iter().any(|flux| f64::EPSILON * flux.abs() > h * 1e-10)
        });
        let mut centered_kcl = if stiff_magnetic { Some(self.centered_current_balances(seed, full_equations)?) } else { None };
        direct |= centered_kcl.is_some();
        let mut limiting_correction = (0, 0.0, 0.0, 0.0);
        let iteration_limit = if matches!(mode, StageAssembly::PolishBridge(_)) { 3 } else { 20 };
        while iterations < iteration_limit {
            checkpoint().await;
            crate::solver::replay_profile::full_newton_iteration();
            let _iteration = progress::newton_iteration();
            let assembly = progress::timer();
            jacobian.restore_rows(&fixed, &changing);
            tolerance.clone_from(&base_tolerance);
            if direct {
                residual.fill(0.0);
                for (i, branch) in self.branches.iter().enumerate() {
                    checkpoint().await;
                    // Re-evaluate every original residual. Affine derivatives are already in fixed.
                    if split_rectifier(i) {
                        junction_stamp(i, &x, jacobian, &mut residual)?;
                        continue;
                    }
                    let matrix = variable(branch).then_some(&mut *jacobian);
                    stamp(i, &x, &delta, matrix, &mut residual, &mut tolerance)?;
                }
            } else {
                for (row, value) in residual.iter_mut().enumerate() {
                    checkpoint().await;
                    *value = base_residual[row] + fixed.row_product(row, &delta);
                }
                for &i in nonlinear {
                    checkpoint().await;
                    if split_rectifier(i) {
                        junction_stamp(i, &x, jacobian, &mut residual)?;
                    } else {
                        stamp(i, &x, &delta, Some(&mut *jacobian), &mut residual, &mut tolerance)?;
                    }
                }
            }
            let mut original_balances = true;
            if let Some(rows) = &centered_kcl {
                for (r, eq) in rows.iter().enumerate() {
                    let Some(balance) = eq else { continue };
                    for offset in [0,n] {
                        let row = offset+r;
                        let allowance = tolerance[row] + 32.0*f64::EPSILON*jacobian.row_magnitude(row, &x);
                        original_balances &= residual[row].abs() <= allowance;
                        residual[row] = balance.seed_amperes + balance.currents.iter()
                            .map(|&(col, sign)| sign * delta[offset + col]).sum::<f64>();
                    }
                }
            }
            // Differentiate the regional current constraint at each stage when
            // finite flux makes L/h too large to recover the algebraic voltage.
            for offset in [0, n] {
                for constraint in cutsets {
                    let row = offset + constraint.row;
                    original_balances &= residual[row].abs() <= tolerance[row]
                        + 32.0 * f64::EPSILON * jacobian.row_magnitude(row, &x);
                    jacobian.clear_row(row);
                    for &(column, weight) in &constraint.coefficients {
                        jacobian.add_solver(row, offset + column, weight)?;
                    }
                    residual[row] = jacobian.row_product(row, &x);
                    tolerance[row] = crate::solver::newton::residual_tolerance(&crate::model::ResidualUnit::Volt);
                }
            }
            progress::assembled(assembly);
            let balanced = residual.iter().enumerate().all(|(r, v)| {
                v.abs() <= tolerance[r] + 32.0 * f64::EPSILON * jacobian.row_magnitude(r, &x)
            });
            let residual_norm = residual.iter().zip(&tolerance)
                .map(|(value, scale)| value.abs() / scale).fold(0.0, f64::max);
            if !direct && (balanced || residual_norm >= previous_norm) {
                // Check the original stage equations and their undamped correction at this
                // iterate. Factoring the affine assembly first would discard that solve.
                direct = true;
                continue;
            }
            previous_norm = residual_norm;
            let rhs: Vec<_> = residual.iter().map(|v| -v).collect();
            let reduced = match &reduction {
                Some(plan) => {
                    if plan.prefer_full_solve()
                        && let Ok(dx) = jacobian.solve_after_reduction(&rhs, symbolic).await
                    {
                        Some(dx)
                    } else {
                        plan.solve_stage(&fixed, jacobian, &changing, &rhs).await.map_err(SolveError::radau_newton)?
                    }
                }
                None => None,
            };
            let dx = match reduced {
                Some(dx) => dx,
                None if matches!(mode, StageAssembly::RequirePorts) => {
                    return Err(rejected("Port stage comparison requires a successful reduced solve").into());
                }
                None if reduction.is_some() => {
                    let _timer = crate::solver::replay_profile::Timer::start(crate::solver::replay_profile::Section::StageFallback);
                    jacobian.solve_after_reduction(&rhs, symbolic).await.map_err(SolveError::radau_newton)?
                }
                None if affine.is_some() => affine.as_ref().unwrap().solve(&rhs,symbolic).await.map_err(SolveError::radau_newton)?,
                None => jacobian.solve_newton_async(&rhs, symbolic).await.map_err(SolveError::radau_newton)?,
            };
            if balanced {
                limiting_correction = dx.iter().enumerate().map(|(r, &d)| {
                    let allowance = self.layout.unknown_units[r % n].absolute_tolerance() + 1e-9 * x[r].abs();
                    (r, d, allowance, d.abs() / allowance)
                }).max_by(|a,b| a.3.total_cmp(&b.3)).unwrap_or((0, 0.0, 0.0, 0.0));
            }
            if balanced && limiting_correction.3 > 1.0 && direct && centered_kcl.is_none() {
                // A rounded ampere residual at a high impedance port can imply a
                // measurable voltage correction. Sum the signed MNA terminal currents
                // at the seed and then apply the independent stage increments.
                centered_kcl = Some(self.centered_current_balances(seed, full_equations)?);
                continue;
            }
            if balanced && original_balances && limiting_correction.3 <= 1.0 {
                if !full_equations {self.recover_collocation_heat(seed,h,&mut x,rule,|_,_| {})?;}
                let a = dc::point(&self.branches, t[0], &self.layout, &x[..n]).await?;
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
            crate::solver::replay_profile::radau_update(alpha, residual_norm);
            for (r, correction) in dx.into_iter().enumerate() {
                let change = alpha * correction;
                delta[r] += change;
                x[r] += change;
                if delta[r].abs() <= x[r].abs() {
                    x[r] = anchor[r] + delta[r];
                } else {
                    delta[r] = x[r] - anchor[r];
                }
            }
        }
        residual.fill(0.0);
        for i in 0..self.branches.len() {
            stamp(i,&x,&delta,None,&mut residual,&mut tolerance)?;
        }
        let (r, change, allowance, _) = limiting_correction;
        let reason = format!("Radau coupled Newton iteration failed; correction row={r} change={change:e} allowance={allowance:e} unit={:?}", self.layout.unknown_units[r % n]);
        Err(SolveError::RadauNewton(crate::solver::newton::residual_details(&reason,
            &self.branches,&self.layout,&residual,&tolerance)))
    }

    fn centered_current_balances(&self, seed: &AcceptedState, full_equations: bool) -> Result<Vec<Option<CurrentBalance>>, SolveError> {
        let mut rows = vec![Some(CurrentBalance::default()); self.layout.node_count];
        for (index, branch) in self.branches.iter().enumerate() {
            let map = &self.layout.mappings[index];
            let old = &seed.operating_point.branches[index].local_values;
            let equations = evaluate_at_phase(branch, old, seed.time_seconds, &seed.source_phases)?;
            for (r, &row) in map.iter().enumerate() {
                let Some(row) = row.filter(|&r| r < self.layout.node_count) else { continue };
                let Some(balance) = &mut rows[row] else { continue };
                let range = r * map.len()..(r + 1) * map.len();
                let jac = &equations.residual_jacobian[range.clone()];
                let signed_currents = jac.iter().enumerate().all(|(c, &weight)| {
                    weight == 0.0 || weight.abs() == 1.0 && map[c].is_some_and(|column| {
                        self.layout.unknown_units[column] == crate::model::UnknownUnit::Ampere
                    })
                });
                // An eliminated junction contributes I(v) directly to the node. Such
                // rows and any terminal with storage keep their full nonlinear stamp.
                if !full_equations && matches!(branch.element, Element::Rectifier(_))
                    || !signed_currents || equations.charge_jacobian[range].iter().any(|&v| v != 0.0)
                    || jac.iter().zip(old).map(|(w,x)| w*x).sum::<f64>() != equations.residual[r] {
                    rows[row] = None;
                    continue;
                }
                balance.seed_amperes += equations.residual[r];
                balance.absolute_amperes += equations.residual[r].abs();
                for (column, &weight) in map.iter().zip(jac) {
                    if let Some(column) = *column && weight != 0.0 {
                        balance.currents.push((column, weight));
                    }
                }
            }
        }
        for balance in rows.iter_mut().flatten() {
            // An accepted seed obeys KCL. A sum inside its own floating-point
            // rounding bound must not inject an impulse when multiplied by L/h.
            if balance.seed_amperes.abs() <= balance.currents.len() as f64 * f64::EPSILON * balance.absolute_amperes {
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
        &self, seed: &AcceptedState, h: f64, x: &mut [f64],
        record: impl FnMut(usize, [f64; 2]),
    ) -> Result<(), SolveError> {
        self.recover_collocation_heat(seed,h,x,Collocation::Radau,record)
    }

    fn recover_collocation_heat(
        &self, seed: &AcceptedState, h: f64, x: &mut [f64], rule: Collocation,
        mut record: impl FnMut(usize, [f64; 2]),
    ) -> Result<(), SolveError> {
        let n = self.layout.size;
        for (i, branch) in self.branches.iter().enumerate() {
            let rectifier = if let Element::Rectifier(m) = branch.element { Some(m) } else { None };
            let Some(local_row) = rectifier.map(|_| 3).or_else(|| branch.element.fixed_resistance_thermal_row()) else {
                continue;
            };
            let (model, _) = branch.element.thermal_node().unwrap();
            let old = seed.operating_point.branches[i].local_values[local_row];
            let map = &self.layout.mappings[i];
            if let Some(m) = rectifier {
                for offset in [0,n] {
                    let volts = map[0].map_or(0.0, |r| x[offset+r]) - map[1].map_or(0.0, |r| x[offset+r]);
                    x[offset+map[2].unwrap()] = m.characteristic(volts).0;
                }
            }
            let loss = |stage: usize| {
                let values = self.layout.local(i, &x[stage * n..]);
                match branch.element {
                    Element::TappedWire(wire) => wire.fixed_heating_watts(&values),
                    Element::Rectifier(_) => (values[0]-values[1])*values[2],
                    _ => model.ambient_ohms * values[2] * values[2],
                }
            };
            let rate = h / model.heat_capacity_joules_per_kelvin;
            let cooling = model.conductance_watts_per_kelvin;
            let k = rate * cooling;
            let initial_rate = if rule == Collocation::Lobatto {
                let values = &seed.operating_point.branches[i].local_values;
                let watts = match branch.element {
                    Element::TappedWire(wire) => wire.fixed_heating_watts(values),
                    Element::Rectifier(_) => (values[0] - values[1]) * values[2],
                    _ => model.ambient_ohms * values[2] * values[2],
                };
                rate * (watts - cooling * old)
            } else { 0.0 };
            let forcing = [
                rate * (loss(0) - cooling * old) + 0.5 * initial_rate,
                rate * (loss(1) - cooling * old) - initial_rate,
            ];
            let [[a11,a12],[a21,a22]] = rule.weights();
            let det = (a11 + k) * (a22 + k) - a12*a21;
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
            if let Some(m) = rectifier {
                for (stage, offset) in [0,n].into_iter().enumerate() {
                    let values = self.layout.local(i, &x[offset..]);
                    let original = m.evaluate(&values)?;
                    let derivative = model.heat_capacity_joules_per_kelvin *
                        (rule.weights()[stage][0]*(a-old) + rule.weights()[stage][1]*(b-old) - [0.5,-1.0][stage]*initial_rate) / h;
                    let roundoff = 32.0*f64::EPSILON*model.heat_capacity_joules_per_kelvin
                        * (rule.weights()[stage][0].abs()*(old.abs()+a.abs()) + rule.weights()[stage][1].abs()*(old.abs()+b.abs())) / h;
                    if original.residual[2].abs() > crate::solver::newton::residual_tolerance(&original.residual_units[2]) ||
                        (original.residual[3]+derivative).abs() > roundoff + crate::solver::newton::residual_tolerance(&original.residual_units[3]) {
                        return Err(SolveError::Subdivide(rejected("Recovered rectifier stage violates its constitutive equation")));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn settle_radau(&self, seed: &AcceptedState, end: f64, h: f64,
        a: dc::DcOperatingPoint, b: dc::DcOperatingPoint, pa: Phases, pb: Phases,
        sample: Option<f64>, dense: bool, collocation: bool, rule: Collocation)
        -> Result<(bool, AcceptedState), SolveError> {
        let stage_time = seed.time_seconds + h * rule.node();
        let forcing = (collocation && rule == Collocation::Radau).then(|| self.radau_forcing(seed, h)).flatten();
        let damping = if rule == Collocation::Radau { self.radau_damping(&seed.operating_point, &a, &b, forcing.as_ref()) } else { 0.0 };
        let stage_crossing = a
            .branches
            .iter()
            .enumerate()
            .any(|(i, p)| self.protection_triggered(i, p));
        let left;
        let (initial, stage_weight, end_weight, reset_work) = match rule {
            Collocation::Radau => (seed,0.75,0.25,dense),
            Collocation::Lobatto => {
                left = self.observe_stage(seed,seed.time_seconds,h/6.0,0.0,None,
                    seed.operating_point.clone(),seed.source_phases.clone(),false,dense,dense).await?;
                (&left,2.0/3.0,1.0/6.0,false)
            }
        };
        let weighted = self.observe_stage(initial,stage_time,h*stage_weight,h*rule.node(),None,
            a,pa,false,dense,reset_work).await?;
        let mut endpoint = self
            .observe_stage(&weighted, end, end_weight * h, h - h * rule.node(), sample, b, pb, false,dense,false)
            .await?;
        self.integrate_storage_work(seed, Some(&weighted.operating_point), &mut endpoint, rule)?;
        if let Some(forcing) = forcing { forcing.correct_means(&mut endpoint)?; }
        endpoint.integration_budget.work_roundoff.add_damping(&mut endpoint.energy, damping);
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
