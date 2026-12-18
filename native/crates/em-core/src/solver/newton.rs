//! Apply damped Newton to the original DAE, checking both residual and undamped correction.
use crate::model::DeviceModel;
use crate::{
    model::{Evaluation, ResidualUnit, element::rejected},
    solver::{
        dc::{self, DcBranch, DcOperatingPoint},
        sparse::Matrix,
    },
    topology::{Coordinates, Layout},
};
use em_protocol::contract::Diagnostic;

use super::experiment;

mod ports;
mod slots;

#[derive(Default)]
struct Scratch {
    anchor: Vec<f64>,
    fixed_residual: Vec<f64>,
    base_scales: Vec<f64>,
    local: Vec<f64>,
    delta: Vec<f64>,
    current_roundoff: Vec<f64>,
    local_jacobians: Vec<f64>,
    trial: Vec<f64>,
    rhs: Vec<f64>,
    filtered: Vec<f64>,
}

thread_local! {
    static SCRATCH: std::cell::Cell<Scratch> = Default::default();
}

const ITERATIONS: usize = 100;
const BACKTRACKS: usize = 32;
const RTOL: f64 = 1e-9;
const VOLT_TOL: f64 = 1e-10;
const AMP_TOL: f64 = 1e-12;

type AssembledSystem = (Vec<f64>, Matrix, Vec<f64>);

// Each future takes exclusive ownership while it may be suspended or moved to a helper.
thread_local! {
    static SYSTEMS: std::cell::Cell<(AssembledSystem, AssembledSystem, Matrix)> = Default::default();
}

/// Forward-oriented junction voltages use global Newton coordinates. A missing node is ground.
pub(super) struct Junction {
    kind: &'static str,
    anode: Option<usize>,
    cathode: Option<usize>,
    thermal_volts: f64,
    critical_volts: f64,
}

impl Junction {
    pub(super) fn collect(branch: &DcBranch, map: &[Option<usize>], out: &mut Vec<Self>) {
        use crate::model::element::Element;
        let mut add = |kind, a: usize, c: usize, reverse: bool, vt: f64, saturation: f64| {
            let (anode, cathode) = if reverse {
                (map[c], map[a])
            } else {
                (map[a], map[c])
            };
            let critical_volts = vt * (vt.ln() - saturation.ln() - std::f64::consts::LN_2 / 2.0);
            out.push(Self {
                kind,
                anode,
                cathode,
                thermal_volts: vt,
                critical_volts,
            });
        };
        match &branch.element {
            Element::Diode {
                saturation_amperes,
                thermal_volts,
                ..
            } => add("diode", 0, 1, false, *thermal_volts, *saturation_amperes),
            Element::Bipolar(m) => {
                add(
                    "bipolar",
                    3,
                    1,
                    m.pnp,
                    m.thermal_volts,
                    m.saturation_amperes,
                );
                add(
                    "bipolar",
                    3,
                    0,
                    m.pnp,
                    m.thermal_volts,
                    m.saturation_amperes,
                );
            }
            Element::Mosfet(m) => add(
                "mosfet",
                1,
                0,
                m.p_channel,
                m.thermal_volts,
                m.saturation_amperes,
            ),
            _ => {}
        }
    }

    pub(super) fn damping(&self, x: &[f64], dx: &[f64]) -> f64 {
        let voltage =
            |v: &[f64]| self.anode.map_or(0.0, |r| v[r]) - self.cathode.map_or(0.0, |r| v[r]);
        let old = voltage(x);
        let step = voltage(dx);
        if step <= 2.0 * self.thermal_volts || old + step <= self.critical_volts {
            return 1.0;
        }
        // Near the threshold, rounding can leave the iterate a few ulps below it.
        // Allow the logarithmic increment there so a trial can still make progress.
        let logarithmic = self.thermal_volts * (step / self.thermal_volts).ln_1p();
        let allowed = (self.critical_volts - old).max(logarithmic);
        let alpha = allowed / step;
        if alpha > 0.0 && alpha < 1.0 {
            alpha
        } else {
            1.0
        }
    }
}

/// Backward Euler coefficients shared across trajectories. Prescribed shaft speed and audio
/// samples only affect the RHS or explicitly variable rows. Initialization has its own equations.
pub(crate) struct StepPlan {
    compact: Option<Box<StepPlan>>,
    rows: BranchRows,
    fixed: Vec<(usize, usize, f64, f64)>,
    fixed_matrix: std::sync::Mutex<Option<(u64, Matrix)>>,
    variable_linear: Vec<bool>,
}

#[derive(Default)]
struct BranchRows {
    active: Vec<usize>,
    linear: Vec<usize>,
    nonlinear: Vec<usize>,
    changing: Vec<usize>,
    pattern: Option<slots::Pattern>,
    junctions: Vec<Junction>,
}

fn nonlinear_row(branch: &DcBranch, map: &[Option<usize>]) -> bool {
    if map.len() == 4 && map[3].is_some() && branch.element.unknown_count() == 3 {
        return true;
    }
    branch.element.is_nonlinear()
        && !(matches!(
            branch.element,
            crate::model::element::Element::ThermalResistor(_)
        ) && map.get(3).copied().flatten().is_none())
}

impl BranchRows {
    fn compile(
        branches: &[DcBranch],
        layout: &Coordinates,
        constraints: &[InitialVoltageRow],
    ) -> Self {
        let mut rows = Self::default();
        for (i, branch) in branches.iter().enumerate() {
            if layout.mappings[i].is_empty() {
                continue;
            }
            rows.active.push(i);
            if nonlinear_row(branch, &layout.mappings[i]) {
                rows.nonlinear.push(i);
                let map = &layout.mappings[i];
                rows.changing.extend(map.iter().flatten().copied());
                Junction::collect(branch, map, &mut rows.junctions);
            } else {
                rows.linear.push(i);
            }
        }
        rows.changing
            .extend(constraints.iter().map(|constraint| constraint.row));
        rows.changing.sort_unstable();
        rows.changing.dedup();
        if experiment::options().slots && !rows.nonlinear.is_empty() {
            rows.pattern = Some(slots::Pattern::compile(layout, &rows.changing));
        }
        rows
    }
}

impl StepPlan {
    pub(super) async fn compile(
        branches: &[DcBranch],
        layout: &Layout,
    ) -> Result<std::sync::Arc<Self>, Diagnostic> {
        use super::coefficients::{Cache, Key};
        static CACHE: Cache<StepPlan> = Cache::new();
        let key = Key::matrix(branches, layout);
        if let Some(plan) = CACHE.get(&key) {
            return Ok(plan);
        }
        super::transient::record_plan_build();
        let mut plan = Self::coefficients(branches, layout, None).await?;
        if let Some(ports) = &layout.series {
            plan.compact = Some(Box::new(
                Self::coefficients(branches, &ports.coordinates, Some(ports)).await?,
            ));
        }
        Ok(CACHE.publish(key, plan))
    }

    async fn coefficients(
        branches: &[DcBranch],
        layout: &Coordinates,
        ports: Option<&crate::topology::series::SeriesPorts>,
    ) -> Result<Self, Diagnostic> {
        use crate::model::{DeviceModel, element::Element};
        let mut plan = Self {
            compact: None,
            rows: BranchRows::compile(branches, layout, &[]),
            fixed: Vec::new(),
            fixed_matrix: Default::default(),
            variable_linear: vec![false; branches.len()],
        };
        for &i in &plan.rows.linear {
            super::cooperative::checkpoint().await;
            let branch = &branches[i];
            let map = &layout.mappings[i];
            if ports.is_some_and(|p| p.path_for[i].is_some())
                || map[2].is_none()
                || !matches!(
                    branch.element,
                    Element::Resistor { .. }
                        | Element::Meter { .. }
                        | Element::Windings(_)
                        | Element::Inductor { .. }
                        | Element::Capacitor { .. }
                        | Element::DcVoltageSource { .. }
                        | Element::ShaftBoundary { .. }
                        | Element::SineVoltageSource { .. }
                        | Element::AcShaft { .. }
                        | Element::Relay { .. }
                        | Element::Audio(_)
                        | Element::Impulse { .. }
                )
            {
                plan.variable_linear[i] = true;
                continue;
            }
            let mut e = branch.element.evaluate(&vec![0.0; map.len()], 0.0)?;
            if let Some(ports) = ports {
                ports.project(i, &mut e);
            }
            for row in &layout.assembly[i] {
                for d in &row.derivatives {
                    let col = d.column;
                    let (g, q) = (e.residual_jacobian[d.local], e.charge_jacobian[d.local]);
                    if g != 0.0 || q != 0.0 {
                        plan.fixed.push((row.global, col, g, q));
                    }
                }
            }
        }
        // Keep original summation order within each slot. The numeric workspace can append
        // the completed columns in order without searching or inserting into a sparse row.
        plan.fixed.sort_by_key(|&(row, col, _, _)| (row, col));

        Ok(plan)
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct InitialVoltageRow {
    pub row: usize,
    pub coefficients: Vec<(usize, f64)>,
}

pub(super) fn residual_tolerance(unit: &ResidualUnit) -> f64 {
    match unit {
        ResidualUnit::Ampere => AMP_TOL,
        ResidualUnit::Volt => VOLT_TOL,
        ResidualUnit::VoltSquared => VOLT_TOL * VOLT_TOL,
        ResidualUnit::Watt => 1e-9,
        ResidualUnit::Kelvin => 1e-8,
    }
}

pub(super) fn residual_details(
    reason: &str,
    branches: &[DcBranch],
    layout: &Coordinates,
    residual: &[f64],
    tolerance: &[f64],
) -> Diagnostic {
    let mut rows: Vec<_> = (0..residual.len()).collect();
    let ratio = |i: usize| residual[i].abs() / tolerance[i];
    rows.sort_by(|&a, &b| ratio(b).total_cmp(&ratio(a)).then(a.cmp(&b)));
    let mut detail = reason.to_owned();
    use std::fmt::Write;
    for i in rows.into_iter().take(5) {
        let row = i % layout.size;
        let _ = write!(
            detail,
            " | residual row={i} ratio={:e} value={:e} tolerance={:e}",
            ratio(i),
            residual[i],
            tolerance[i]
        );
        for (b, map) in branches.iter().zip(&layout.mappings) {
            if !map.contains(&Some(row)) {
                continue;
            }
            let [a, z] = b.id.0;
            let id = (u128::from(a) << 64) | u128::from(z);
            let _ = write!(
                detail,
                " branch={:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                id >> 96,
                (id >> 80) & 0xffff,
                (id >> 64) & 0xffff,
                (id >> 48) & 0xffff,
                id & 0xffffffffffff
            );
            let local_row = map.iter().position(|r| *r == Some(row)).unwrap();
            let probe = vec![0.0; b.element.unknown_count()];
            let unit = b
                .element
                .evaluate(&probe, 0.0)
                .ok()
                .and_then(|evaluation| evaluation.residual_units.get(local_row).cloned());
            let _ = write!(
                detail,
                " model={:?} equation={} unit={unit:?}",
                b.element, local_row
            );
            if row < layout.node_count {
                for (pin, port) in b.ports().enumerate() {
                    let index = if pin < 2 { pin } else { 2 * pin - 1 };
                    if map.get(index) == Some(&Some(row)) {
                        let _ = write!(detail, " terminal={port:?}");
                    }
                }
            }
        }
    }
    rejected(&detail)
}

fn correction_norm(layout: &Coordinates, x: &[f64], correction: &[f64]) -> f64 {
    correction.iter().zip(x).zip(&layout.unknown_units).fold(
        0.0_f64,
        |norm, ((delta, value), unit)| {
            norm.max(delta.abs() / (unit.absolute_tolerance() + RTOL * value.abs()))
        },
    )
}

/// A time step initially copies the previous endpoint. Even a sub-tolerance
/// capacitor current (or inductor voltage) cannot persist at frozen storage:
/// the source would do work every tick without a change of charge or flux.
/// Apply the first Newton correction only if it can change that branch.
pub(super) fn storage_correction_needed(
    branches: &[DcBranch],
    layout: &Coordinates,
    x: &[f64],
    correction: &[f64],
) -> bool {
    use crate::model::element::Element;
    branches.iter().zip(&layout.mappings).any(|(branch, map)| {
        if !matches!(
            branch.element,
            Element::Capacitor { .. } | Element::Inductor { .. }
        ) || map.len() < 3
        {
            return false;
        }
        let read = |i: usize| map[i].map_or(0.0, |r| x[r]);
        let updated = |i: usize| map[i].map_or(0.0, |r| x[r] + correction[r]);
        let volts = read(0) - read(1);
        let amps = read(2);
        let evolving = match branch.element {
            Element::Capacitor { .. } => amps != 0.0,
            Element::Inductor { .. } => volts != 0.0,
            _ => unreachable!(),
        };
        evolving && (amps != updated(2) || volts != updated(0) - updated(1))
    })
}

/// Topology fixes the unknown layout. Reused numerical Jacobians must pass convergence checks on
/// the original equations.
pub(crate) fn solve_compiled(
    branches: &[DcBranch],
    time: f64,
    initial: Option<&DcOperatingPoint>,
    layout: &Layout,
    evaluate: impl Fn(&DcBranch, &[f64]) -> Result<Evaluation, Diagnostic> + Sync,
) -> Result<DcOperatingPoint, Diagnostic> {
    super::cooperative::complete(solve_compiled_async(
        branches,
        time,
        initial,
        layout,
        &[],
        None,
        |branch, values| evaluate(branch, values).map_err(Into::into),
    ))
    .map_err(Into::into)
}

/// Prescribed internal states are exact boundary data. Starting them at zero
/// can accept a small temperature residual while losing significant heat.
pub(super) fn solve_boundary(
    branches: &[DcBranch],
    time: f64,
    storage: &crate::state::InitialConditions,
    layout: &Layout,
    voltage_rows: &[InitialVoltageRow],
    evaluate: impl Fn(&DcBranch, &[f64]) -> Result<Evaluation, Diagnostic> + Sync,
) -> Result<DcOperatingPoint, Diagnostic> {
    use crate::state::InitialStorage;
    let mut x = vec![0.0; layout.size];
    for (i, branch) in branches.iter().enumerate() {
        let Some(initial) = storage.get(&branch.id) else {
            continue;
        };
        let (local, value) = if let Some((body, row)) = branch.element.thermal_node() {
            (row, body.initial_rise(initial)?)
        } else if let Some(row) = branch.element.detector_row()
            && let InitialStorage::DetectorVoltageSquared(value) = initial
        {
            (row, *value)
        } else {
            continue;
        };
        let row = layout.mappings[i][local]
            .ok_or_else(|| rejected("Missing internal state coordinate at circuit boundary"))?;
        x[row] = value;
    }
    super::cooperative::complete(solve_coordinates(
        branches,
        time,
        x,
        layout,
        voltage_rows,
        None,
        |branch, values| evaluate(branch, values).map_err(Into::into),
    ))
    .map_err(Into::into)
}

pub(super) async fn solve_compiled_async(
    branches: &[DcBranch],
    time: f64,
    initial: Option<&DcOperatingPoint>,
    layout: &Layout,
    initial_voltage_rows: &[InitialVoltageRow],
    step: Option<(&StepPlan, f64)>,
    evaluate: impl Fn(&DcBranch, &[f64]) -> Result<Evaluation, super::SolveError> + Sync,
) -> Result<DcOperatingPoint, super::SolveError> {
    let n = layout.size;
    let mut x = vec![0.0; n];
    if let Some(initial) = initial {
        for (port, row) in &layout.rows {
            if let Some(row) = row {
                x[*row] = initial.voltages[port];
            }
        }
        let initial_by_id = std::cell::OnceCell::<std::collections::HashMap<_, _>>::new();
        for (i, b) in branches.iter().enumerate() {
            super::cooperative::checkpoint().await;
            let point = initial
                .branches
                .get(i)
                .filter(|point| point.id == b.id)
                .or_else(|| {
                    initial_by_id
                        .get_or_init(|| initial.branches.iter().map(|p| (p.id, p)).collect())
                        .get(&b.id)
                        .copied()
                })
                .ok_or_else(|| super::permanent("Missing Newton initial branch identity"))?;
            for (local, row) in layout.mappings[i].iter().enumerate() {
                if let Some(row) = row
                    && *row >= layout.node_count
                {
                    x[*row] = point.local_values[local];
                }
            }
        }
    }
    solve_coordinates(
        branches,
        time,
        x,
        layout,
        initial_voltage_rows,
        step,
        evaluate,
    )
    .await
}

async fn solve_coordinates(
    branches: &[DcBranch],
    time: f64,
    x: Vec<f64>,
    layout: &Layout,
    initial_voltage_rows: &[InitialVoltageRow],
    step: Option<(&StepPlan, f64)>,
    evaluate: impl Fn(&DcBranch, &[f64]) -> Result<Evaluation, super::SolveError> + Sync,
) -> Result<DcOperatingPoint, super::SolveError> {
    if initial_voltage_rows.is_empty()
        && let Some(ports) = &layout.series
    {
        if let Ok(Some(values)) = ports::solve(branches, layout, ports, step, &x, &evaluate).await {
            return dc::point(branches, time, layout, &values)
                .await
                .map_err(Into::into);
        }
    }
    let (x, _) = iterate(
        branches,
        layout,
        initial_voltage_rows,
        step,
        x,
        true,
        |i, values| evaluate(&branches[i], values).map(NewtonRows::Element),
    )
    .await?;
    dc::point(branches, time, layout, &x)
        .await
        .map_err(Into::into)
}

pub(super) fn balanced_local(e: &Evaluation, x: &[f64], row: usize) -> bool {
    let n = x.len();
    let magnitude = e.residual_jacobian[row * n..(row + 1) * n]
        .iter()
        .zip(x)
        .map(|(a, b)| (a * b).abs())
        .sum::<f64>();
    magnitude.is_finite()
        && e.residual[row].abs() <= residual_tolerance(&e.residual_units[row]) + RTOL * magnitude
}

// Projected affine branches need just three equations, including their current pivot.
enum NewtonRows {
    Element(Evaluation),
    Affine([f64; 3], [f64; 9]),
}

impl NewtonRows {
    fn equations(&self) -> (&[f64], &[f64], &[ResidualUnit]) {
        match self {
            Self::Element(e) => (&e.residual, &e.residual_jacobian, &e.residual_units),
            Self::Affine(r, j) => (
                r,
                j,
                &[
                    ResidualUnit::Ampere,
                    ResidualUnit::Ampere,
                    ResidualUnit::Volt,
                ],
            ),
        }
    }
}

#[derive(Clone, Copy)]
struct LineSearch<'a> {
    scales: &'a [f64],
    residual_norm: f64,
    alpha: f64,
    chord: bool,
}

impl LineSearch<'_> {
    fn accepts(&self, merit: f64) -> bool {
        (!self.chord || merit <= 0.5 * self.residual_norm)
            && (merit < self.residual_norm * (1.0 - 1e-4 * self.alpha) || merit <= 1.0)
    }
}

fn current_sum_error(previous: f64, contribution: f64, sum: f64) -> f64 {
    if previous.abs() >= contribution.abs() {
        (previous - sum) + contribution
    } else {
        (contribution - sum) + previous
    }
}

async fn evaluate_batch(
    indices: &[usize],
    layout: &Coordinates,
    x: &[f64],
    evaluate: &(impl Fn(usize, &[f64]) -> Result<NewtonRows, super::SolveError> + Sync),
) -> Result<Vec<Result<NewtonRows, super::SolveError>>, super::SolveError> {
    let mut rows = Vec::with_capacity(indices.len());
    let mut local = Vec::new();
    for &i in indices {
        super::cooperative::checkpoint().await;
        local.clear();
        local.extend(layout.local_values(i, x));
        let result = evaluate(i, &local);
        let failed = result.is_err();
        rows.push(result);
        if failed {
            break;
        }
    }
    Ok(rows)
}

async fn iterate(
    branches: &[DcBranch],
    layout: &Coordinates,
    initial_voltage_rows: &[InitialVoltageRow],
    step: Option<(&StepPlan, f64)>,
    mut x: Vec<f64>,
    full_coordinates: bool,
    evaluate: impl Fn(usize, &[f64]) -> Result<NewtonRows, super::SolveError> + Sync,
) -> Result<(Vec<f64>, Vec<f64>), super::SolveError> {
    let n = layout.size;
    // At fixed time and step size, linear rows stay affine within a nonlinear domain. Cache
    // coefficients and update the right-hand side.
    let timing = super::progress::timer();
    let (mut system, mut trial_system, mut fixed) = SYSTEMS.take();
    fixed.reset(n)?;
    let options = experiment::options();
    let Scratch {
        mut anchor,
        mut fixed_residual,
        mut base_scales,
        mut local,
        mut delta,
        mut current_roundoff,
        mut local_jacobians,
        mut trial,
        mut rhs,
        mut filtered,
    } = if options.workspace {
        SCRATCH.take()
    } else {
        Scratch::default()
    };
    // Own the scratch across suspension. Never borrow thread-local storage across an await.
    let result = async {
        if n > 0 && anchor.capacity() >= n {
            experiment::count(&experiment::REUSED);
        }
        anchor.clone_from(&x);
        fixed_residual.resize(n, 0.0);
        fixed_residual.fill(0.0);
        base_scales.resize(n, AMP_TOL);
        base_scales.fill(AMP_TOL);
        current_roundoff.resize(layout.node_count, 0.0);
        trial.clear();
        trial.reserve(n);
        rhs.clear();
        rhs.reserve(n);
        let generic;
        let rows = if let Some((plan, h)) = step {
            let found = {
                let cache = plan.fixed_matrix.lock().unwrap();
                cache
                    .as_ref()
                    .filter(|(bits, _)| *bits == h.to_bits())
                    .map(|(_, matrix)| fixed.clone_from(matrix))
                    .is_some()
            };
            if !found {
                for (slot, terms) in plan
                    .fixed
                    .chunk_by(|a, b| (a.0, a.1) == (b.0, b.1))
                    .enumerate()
                {
                    if slot % 128 == 0 {
                        super::cooperative::checkpoint().await;
                    }
                    let coefficient = terms.iter().map(|&(_, _, g, q)| g + q / h).sum();
                    fixed.append(terms[0].0, terms[0].1, coefficient)?;
                }
                *plan.fixed_matrix.lock().unwrap() = Some((h.to_bits(), fixed.clone()));
            }
            super::progress::fixed_block(timing, found);
            &plan.rows
        } else {
            generic = BranchRows::compile(branches, layout, initial_voltage_rows);
            &generic
        };
        let BranchRows {
            active,
            linear,
            nonlinear,
            junctions,
            changing,
            pattern,
        } = rows;
        for &i in linear {
            super::cooperative::checkpoint().await;
            let mapping = &layout.mappings[i];
            local.clear();
            local.extend(layout.local_values(i, &anchor));
            let evaluated = evaluate(i, &local)?;
            let (local_residual, local_jacobian, local_units) = evaluated.equations();
            for (lr, row) in mapping.iter().enumerate() {
                let Some(row) = *row else { continue };
                fixed_residual[row] += local_residual[lr];
                if row >= layout.node_count && layout.has_equation(i, lr) {
                    base_scales[row] = residual_tolerance(&local_units[lr]);
                }
            }
            if step.is_none_or(|(plan, _)| plan.variable_linear[i]) {
                layout.stamp(i, local_jacobian, &mut fixed)?;
            }
        }
        super::progress::assembled(timing);
        let mut slots = pattern
            .as_ref()
            .and_then(|pattern| pattern.bind(&fixed, changing));
        for (residual, jacobian, scales) in [&mut system, &mut trial_system] {
            residual.resize(n, 0.0);
            jacobian.clone_from(&fixed);
            scales.clone_from(&base_scales);
        }
        let norm = |values: &[f64], scales: &[f64]| -> f64 {
            values
                .iter()
                .zip(scales)
                .fold(0.0_f64, |a, (v, s)| a.max((v / s).abs()))
        };
        // Constraint coefficients may share a column. Combine them once in the same
        // order as the full sparse row so candidate residuals use identical arithmetic.
        let constraint_matrix = if initial_voltage_rows.is_empty() {
            None
        } else {
            let mut matrix = Matrix::new(n)?;
            for constraint in initial_voltage_rows {
                for &(col, value) in &constraint.coefficients {
                    matrix.add_solver(constraint.row, col, value)?;
                }
            }
            Some(matrix)
        };
        // A failed line search often stays limited by the same equation as alpha shrinks.
        // A single complete row can prove failure of the infinity norm descent test.
        let mut failed_row: Option<usize> = None;
        let mut row_branches = std::collections::HashMap::<usize, Vec<usize>>::new();
        let mut assemble = async |x: &[f64],
                                  system: &mut AssembledSystem,
                                  direct: bool,
                                  search: Option<LineSearch<'_>>|
               -> Result<f64, super::SolveError> {
            let timing = super::progress::timer();
            let (residual, jacobian, scales) = system;
            if let (Some(search), Some(row)) = (search, failed_row) {
                super::cooperative::checkpoint().await;
                let mut sum = if direct {
                    0.0
                } else {
                    delta.clear();
                    delta.extend(x.iter().zip(anchor.iter()).map(|(v, old)| v - old));
                    fixed_residual[row] + fixed.row_product(row, &delta)
                };
                let mut roundoff = 0.0;
                let constrained = initial_voltage_rows.iter().any(|eq| eq.row == row);
                if constrained {
                    sum = constraint_matrix
                        .as_ref()
                        .expect("constraint matrix")
                        .row_product(row, x);
                } else {
                    let contributors = row_branches.entry(row).or_insert_with(|| {
                        layout
                            .mappings
                            .iter()
                            .enumerate()
                            .filter_map(|(i, map)| map.contains(&Some(row)).then_some(i))
                            .collect()
                    });
                    for &i in contributors.iter() {
                        if !direct && nonlinear.binary_search(&i).is_err() {
                            continue;
                        }
                        super::cooperative::checkpoint().await;
                        local.clear();
                        local.extend(layout.local_values(i, x));
                        let evaluated = evaluate(i, &local)?;
                        let (values, _, _) = evaluated.equations();
                        for (lr, r) in layout.mappings[i].iter().enumerate() {
                            if *r != Some(row) {
                                continue;
                            }
                            let prev = sum;
                            let term = values[lr];
                            sum += term;
                            if row < layout.node_count {
                                roundoff += current_sum_error(prev, term, sum);
                            }
                        }
                    }
                }
                let lower_bound = ((sum + roundoff) / search.scales[row]).abs();
                if lower_bound.is_finite() && !search.accepts(lower_bound) {
                    super::progress::assembled(timing);
                    return Ok(lower_bound);
                }
            }
            failed_row = None;
            residual.fill(0.0);
            local_jacobians.clear();
            if search.is_none() {
                if let Some(values) = &mut slots {
                    values.reset();
                } else {
                    jacobian.restore_rows(&fixed, changing);
                }
            }
            scales.clone_from(&base_scales);
            if !direct {
                // Center affine rows at the initial guess to preserve the precision of balanced
                // storage-history terms.
                delta.clear();
                delta.extend(x.iter().zip(anchor.iter()).map(|(x, old)| x - old));
                for (row, value) in residual.iter_mut().enumerate() {
                    super::cooperative::checkpoint().await;
                    *value = fixed_residual[row] + fixed.row_product(row, &delta);
                }
            }
            current_roundoff.fill(0.0);
            let indices = if direct { active } else { nonlinear };
            // Bound speculative work and live element Jacobians. Keep small assemblies streaming.
            const MIN_BATCH: usize = 64;
            const MAX_BATCH: usize = 128;
            let mut pending = std::collections::VecDeque::new();
            for (index, &i) in indices.iter().enumerate() {
                let b = &branches[i];
                super::cooperative::checkpoint().await;
                let remaining = indices.len() - index;
                if pending.is_empty()
                    && remaining >= MIN_BATCH
                    && super::cooperative::helper_available()
                {
                    let size = remaining.min(MAX_BATCH);
                    let (left, right) = indices[index..index + size].split_at(size / 2);
                    super::progress::newton_element_batch();
                    let (first, second) = super::cooperative::poll_pair(
                        evaluate_batch(left, layout, x, &evaluate),
                        evaluate_batch(right, layout, x, &evaluate),
                    )
                    .await?;
                    pending.extend(first);
                    pending.extend(second);
                }
                // Report evaluation and stamping failures in serial branch order.
                let evaluated = if let Some(row) = pending.pop_front() {
                    row?
                } else {
                    local.clear();
                    local.extend(layout.local_values(i, x));
                    evaluate(i, &local)?
                };
                let (local_residual, local_jacobian, local_units) = evaluated.equations();
                let nonlinear_branch = nonlinear_row(b, &layout.mappings[i]);
                for (lr, row) in layout.mappings[i].iter().enumerate() {
                    if let Some(row) = *row {
                        let previous = residual[row];
                        let contribution = local_residual[lr];
                        let sum = previous + contribution;
                        // A weakly connected node can turn lost low bits of KCL into
                        // millivolts. Retain the rounding error of each terminal sum.
                        if row < current_roundoff.len() {
                            current_roundoff[row] += current_sum_error(previous, contribution, sum);
                        }
                        residual[row] = sum;
                        if !nonlinear_branch {
                            continue;
                        }
                        if row >= layout.node_count {
                            scales[row] = residual_tolerance(&local_units[lr]);
                        }
                    }
                }
                if nonlinear_branch {
                    if search.is_some() {
                        local_jacobians.extend_from_slice(local_jacobian);
                    } else {
                        if let Some(values) = &mut slots {
                            values.stamp(layout, i, local_jacobian)?;
                        } else {
                            layout.stamp(i, local_jacobian, jacobian)?;
                        }
                    }
                }
            }
            for (row, roundoff) in current_roundoff.iter().enumerate() {
                residual[row] += roundoff;
            }
            if let Some(matrix) = &constraint_matrix {
                for constraint in initial_voltage_rows {
                    residual[constraint.row] = matrix.row_product(constraint.row, x);
                }
            }
            if residual.iter().any(|v| !v.is_finite()) {
                return Err(rejected("Non-finite Newton residual").into());
            }
            let merit = search
                .as_ref()
                .map_or(0.0, |search| norm(residual, search.scales));
            if let Some(search) = search
                && !search.accepts(merit)
            {
                failed_row = residual
                    .iter()
                    .zip(search.scales)
                    .position(|(r, scale)| (r / scale).abs() == merit);
                super::progress::assembled(timing);
                return Ok(merit);
            }
            // Build the next Jacobian only for an accepted iterate. Local derivative
            // buffers come from the same constitutive evaluations as the residual.
            if search.is_some() {
                if let Some(values) = &mut slots {
                    values.reset();
                } else {
                    jacobian.restore_rows(&fixed, changing);
                }
                let mut derivatives = local_jacobians.as_slice();
                for &i in nonlinear {
                    super::cooperative::checkpoint().await;
                    let width = layout.mappings[i].len();
                    let (local, rest) = derivatives.split_at(width * width);
                    if let Some(values) = &mut slots {
                        values.stamp(layout, i, local)?;
                    } else {
                        layout.stamp(i, local, jacobian)?;
                    }
                    derivatives = rest;
                }
            }
            if let Some(values) = &slots {
                values.write(jacobian, changing)?;
            }
            for constraint in initial_voltage_rows {
                let row = constraint.row;
                jacobian.clear_row(row);
                for &(column, weight) in &constraint.coefficients {
                    jacobian.add_solver(row, column, weight)?;
                }
                scales[row] = VOLT_TOL;
            }
            for (row, scale) in scales.iter_mut().enumerate() {
                *scale += RTOL * jacobian.row_magnitude(row, x);
            }
            if scales.iter().any(|v| !v.is_finite()) {
                return Err(rejected("Non-finite Newton system").into());
            }
            super::progress::assembled(timing);
            Ok(merit)
        };
        let mut direct = nonlinear.len() == branches.len();
        // Factor validity depends on time, step size, parameters and storage history. Piecewise
        // devices require an exact matrix match. When thermal resistors supply all nonlinear rows, try
        // a chord iteration with the previous Jacobian and verify it against the original equations.
        static REUSE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let reuse = *REUSE.get_or_init(|| std::env::var("EM_NEWTON_REUSE").as_deref() == Ok("1"));
        let smooth = reuse
            && nonlinear.iter().all(|&i| {
                matches!(
                    branches[i].element,
                    crate::model::element::Element::ThermalResistor(_)
                )
            });
        let mut cached: Option<(Matrix, super::sparse::PreparedMatrix)> = None;
        let mut reuse_count = 0;
        assemble(&x, &mut system, direct, None).await?;
        for iteration in 0..ITERATIONS {
            if full_coordinates {
                super::replay_profile::full_newton_iteration();
            }
            let _iteration = super::progress::newton_iteration();
            let mut residual_norm = norm(&system.0, &system.2);
            if !direct && residual_norm <= f64::from(options.newton.max(1)) {
                if residual_norm > 1.0 {
                    experiment::count(&experiment::DIRECT);
                }
                // Before accepting a candidate, check the residual and undamped correction on the
                // original equations, including storage terms.
                direct = true;
                assemble(&x, &mut system, direct, None).await?;
                residual_norm = norm(&system.0, &system.2);
            }
            let (residual, jacobian, scales) = &system;
            rhs.clear();
            rhs.extend(residual.iter().map(|v| -v));
            // Weakly connected nodes can amplify rounding error. Solve again only for a nonzero change
            // in the right-hand side.
            let resolved_rhs = (residual_norm <= 1.0).then(|| {
                filtered.clear();
                filtered.extend(rhs.iter().enumerate().map(|(row, &v)| {
                    let floor = 32.0 * f64::EPSILON * jacobian.row_magnitude(row, &x);
                    if v.abs() <= floor { 0.0 } else { v }
                }));
                filtered.as_slice()
            });
            let second_rhs = resolved_rhs.as_ref().is_some_and(|filtered| {
                *filtered != rhs.as_slice() && filtered.iter().any(|&v| v != 0.0)
            });
            let chord = smooth
                && residual_norm > 1.0
                && reuse_count < 2
                && cached
                    .as_ref()
                    .is_some_and(|(previous, _)| previous != jacobian);
            if reuse
                && !chord
                && !cached
                    .as_ref()
                    .is_some_and(|(previous, _)| previous == jacobian)
            {
                cached = Some((
                    jacobian.clone(),
                    super::sparse::PreparedMatrix::newton_pair(jacobian.clone(), &layout.symbolic)
                        .await?,
                ));
                reuse_count = 0;
            }
            let current_factors = if !reuse && second_rhs {
                Some(
                    super::sparse::PreparedMatrix::newton_pair(jacobian.clone(), &layout.symbolic)
                        .await?,
                )
            } else {
                None
            };
            let prepared = current_factors
                .as_ref()
                .or_else(|| cached.as_ref().map(|(_, factors)| factors));
            let correction = match prepared {
                Some(matrix) => matrix.solve(&rhs, &layout.symbolic).await,
                None => jacobian.solve_newton_async(&rhs, &layout.symbolic).await,
            };
            let correction = match correction {
                Err(error) if chord && error.retryable() => {
                    cached = None;
                    continue;
                }
                result => result?,
            };
            let increment = correction_norm(layout, &x, &correction);
            let resolved_increment = match (prepared, resolved_rhs) {
                (_, Some(filtered)) if increment > 1.0 && filtered.iter().all(|&v| v == 0.0) => 0.0,
                (Some(matrix), Some(filtered)) if second_rhs && increment > 1.0 => {
                    super::progress::second_rhs();
                    let resolved = matrix.solve(&filtered, &layout.symbolic).await?;
                    correction_norm(layout, &x, &resolved)
                }
                _ => increment,
            };
            if residual_norm <= 1.0
                && resolved_increment <= 1.0
                && !(iteration == 0
                    && step.is_some()
                    && increment <= 1.0
                    && storage_correction_needed(branches, layout, &x, &correction))
            {
                // Recover cold thermal states from the original equation. The resistor temperature row
                // is affine; tapped conductors and air gaps require scalar Newton steps.
                let mut reconstructed = false;
                for (i, branch) in branches.iter().enumerate() {
                    super::cooperative::checkpoint().await;
                    if let Some(state) = branch.element.internal_state() {
                        let thermal_row = state.row;
                        if layout.mappings[i]
                            .get(thermal_row)
                            .copied()
                            .flatten()
                            .is_none()
                        {
                            continue;
                        }
                        let mut local = layout.local(i, &x);
                        if local[thermal_row] >= 0.0 && !state.reconstruct_always {
                            continue;
                        }
                        let original = local[thermal_row];
                        local[thermal_row] = 0.0;
                        for _ in 0..8 {
                            let evaluated = evaluate(i, &local)?;
                            let (local_residual, local_jacobian, _) = evaluated.equations();
                            let slope = local_jacobian[thermal_row * local.len() + thermal_row];
                            if slope == 0.0 {
                                break;
                            }
                            let next = local[thermal_row] - local_residual[thermal_row] / slope;
                            if !next.is_finite() || next == local[thermal_row] {
                                break;
                            }
                            local[thermal_row] = next;
                        }
                        reconstructed |= original != local[thermal_row];
                        x[layout.mappings[i][thermal_row].expect("nonnegative internal unknown")] =
                            local[thermal_row];
                    }
                }
                if reconstructed {
                    assemble(&x, &mut system, true, None).await?;
                    if norm(&system.0, &system.2) > 1.0 {
                        continue;
                    }
                }
                SYSTEMS.set((system, trial_system, fixed));
                return Ok((x, correction));
            }
            if chord {
                reuse_count += 1;
            }
            let mut alpha = 1.0_f64;
            let mut damping_device = "unlimited";
            for junction in junctions {
                super::cooperative::checkpoint().await;
                let bound = junction.damping(&x, &correction);
                if bound < alpha {
                    alpha = bound;
                    damping_device = junction.kind;
                }
            }
            let mut accepted = false;
            let mut attempts = 0;
            let mut halvings = 0;
            for _ in 0..BACKTRACKS {
                attempts += 1;
                super::progress::backtrack();
                trial.clear();
                trial.extend(x.iter().zip(&correction).map(|(v, d)| v + alpha * d));
                if trial.iter().all(|v| v.is_finite()) {
                    let search = LineSearch {
                        scales,
                        residual_norm,
                        alpha,
                        chord,
                    };
                    let merit =
                        match assemble(&trial, &mut trial_system, direct, Some(search)).await {
                            Ok(merit) => merit,
                            Err(error) => {
                                if chord && error.retryable() {
                                    break;
                                }
                                if !error.retryable() {
                                    return Err(error);
                                }
                                halvings += 1;
                                alpha *= 0.5;
                                continue;
                            }
                        };
                    if chord && merit > 0.5 * residual_norm {
                        break;
                    }
                    if search.accepts(merit) {
                        super::replay_profile::newton_damping(alpha);
                        accepted = true;
                        break;
                    }
                }
                halvings += 1;
                alpha *= 0.5;
            }
            super::replay_profile::line_search(damping_device, attempts, halvings);
            if alpha < 1.0 || (chord && !accepted) {
                cached = None;
            }
            if !accepted && chord {
                continue;
            }
            if !accepted {
                if !direct {
                    // Cancellation can hide a decrease in the original equations' residual. Retry from
                    // the same iterate.
                    direct = true;
                    assemble(&x, &mut system, direct, None).await?;
                    continue;
                }
                return Err(residual_details(
                    "Newton line search failed",
                    branches,
                    layout,
                    &system.0,
                    &system.2,
                )
                .into());
            }
            std::mem::swap(&mut x, &mut trial);
            // The accepted line-search point carries its exact residual and Jacobian.
            std::mem::swap(&mut system, &mut trial_system);
        }
        assemble(&x, &mut system, true, None).await?;
        Err(residual_details(
            "Newton iteration budget exhausted",
            branches,
            layout,
            &system.0,
            &system.2,
        )
        .into())
    }
    .await;
    if options.workspace {
        SCRATCH.set(Scratch {
            anchor,
            fixed_residual,
            base_scales,
            local,
            delta,
            current_roundoff,
            local_jacobians,
            trial,
            rhs,
            filtered,
        });
    }
    result
}
