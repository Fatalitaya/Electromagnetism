//! Solve the DC operating point for the supplied topology and bias.
mod ports;
pub(super) use ports::PortLaws;
use ports::solve_ports;

use crate::model::{
    DeviceModel, Evaluation,
    element::{Element, rejected},
};
use crate::topology::Layout;
use em_protocol::contract::{Diagnostic, Id, PortId};
use std::collections::HashMap;

/// A stable port represents each equipotential node. The caller first resolves geometric wiring and
/// merges ideal connections.
#[derive(Clone, Debug, PartialEq)]
pub struct DcBranch {
    pub id: Id,
    pub positive: PortId,
    pub negative: PortId,
    /// Additional terminals follow model order and map to matrix rows during assembly.
    pub additional_ports: Vec<PortId>,
    pub element: Element,
}

impl DcBranch {
    pub fn clock_id(&self) -> Id {
        if matches!(
            self.element,
            Element::AcShaft { .. } | Element::FieldAcShaft { .. }
        ) {
            self.positive.device.instance
        } else {
            self.id
        }
    }
    pub fn ports(&self) -> impl Iterator<Item = PortId> + '_ {
        [self.positive, self.negative]
            .into_iter()
            .chain(self.additional_ports.iter().copied())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BranchOperatingPoint {
    pub id: Id,
    pub voltage: f64,
    pub current: f64,
    /// Branch power in watts is positive for absorption and negative for supply.
    pub absorbed_watts: f64,
    pub observed_watts: f64,
    pub dissipated_watts: f64,
    pub stored_joules: f64,
    /// Local order is `[v0, v1, i0, v2, i2, …]`, with port 1 as the common return.
    /// Scalar devices through two-winding transformers fit inline. Multi-tap
    /// wires can spill without padding every branch to their maximum size.
    pub local_values: smallvec::SmallVec<[f64; 7]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DcOperatingPoint {
    /// Each connected component has its own voltage reference.
    pub voltages: HashMap<PortId, f64>,
    pub references: Vec<PortId>,
    pub branches: Vec<BranchOperatingPoint>,
    /// Algebraic sum of absorbed branch powers, in watts.
    pub power_balance_watts: f64,
}

/// Choose one voltage reference per component and run a bounded sparse solve without changing
/// physical state.
pub fn solve(branches: &[DcBranch]) -> Result<DcOperatingPoint, Diagnostic> {
    let layout = Layout::compile(branches)?;
    equilibrium(branches, &layout)
}

pub(crate) fn equilibrium(
    branches: &[DcBranch],
    layout: &Layout,
) -> Result<DcOperatingPoint, Diagnostic> {
    equilibrium_point(branches, layout).map_err(|failure| {
        crate::topology::voltage_loop::explain(failure, branches, None, &HashMap::new())
    })
}

fn equilibrium_point(
    branches: &[DcBranch],
    layout: &Layout,
) -> Result<DcOperatingPoint, Diagnostic> {
    if branches.iter().any(|b| b.element.is_nonlinear()) {
        if let Some(point) = junction_reference(branches, layout)? {
            return Ok(point);
        }
        return super::newton::solve_compiled(branches, 0.0, None, layout, |b, x| {
            b.element.evaluate(x, 0.0)
        });
    }
    solve_compiled(branches, 0.0, layout, |branch| {
        branch
            .element
            .evaluate(&vec![0.0; branch.element.unknown_count()], 0.0)
    })
}

/// A reference in the middle of a source's series impedance splits its path.
/// Solve a floating diode network relative to the junction if doing so removes
/// more unknowns. Translate the result back to the published component gauge.
fn junction_reference(
    branches: &[DcBranch],
    layout: &Layout,
) -> Result<Option<DcOperatingPoint>, Diagnostic> {
    if layout.references.len() != 1
        || !branches.iter().all(|b| {
            matches!(
                b.element,
                Element::Diode { .. }
                    | Element::Resistor { .. }
                    | Element::DcVoltageSource { .. }
                    | Element::SineVoltageSource { .. }
                    | Element::ShaftBoundary { .. }
                    | Element::AcShaft { .. }
            )
        })
    {
        return Ok(None);
    }
    let reference = layout.references[0];
    let mut incident = branches
        .iter()
        .filter(|b| b.positive == reference || b.negative == reference);
    let (Some(a), Some(b), None) = (incident.next(), incident.next(), incident.next()) else {
        return Ok(None);
    };
    if a.element.is_nonlinear() || b.element.is_nonlinear() {
        return Ok(None);
    }
    let Some(junction) = branches
        .iter()
        .find(|b| matches!(b.element, Element::Diode { .. }))
    else {
        return Ok(None);
    };
    let local = Layout::compile_layout(branches, Some(junction.negative), true)?;
    let dimension = |l: &Layout| l.series.as_ref().map_or(l.size, |p| p.kept.len());
    if dimension(&local) >= dimension(layout) {
        return Ok(None);
    }
    let solved = super::newton::solve_compiled(branches, 0.0, None, &local, |b, x| {
        b.element.evaluate(x, 0.0)
    });
    let Ok(solved) = solved else {
        return Ok(None);
    };
    let origin = solved.voltages[&reference];
    let mut x = vec![0.0; layout.size];
    for (&port, &r) in &layout.rows {
        if let Some(r) = r {
            x[r] = solved.voltages[&port] - origin;
        }
    }
    for (map, point) in layout.mappings.iter().zip(&solved.branches) {
        x[map[2].unwrap()] = point.current;
    }
    // At a large common-mode offset the published terminal difference may
    // lose precision. Check the actual device equation after translating.
    for (i, branch) in branches.iter().enumerate() {
        let local = layout.local(i, &x);
        let Ok(e) = branch.element.evaluate(&local, 0.0) else {
            return Ok(None);
        };
        if !super::newton::balanced_local(&e, &local, 2) {
            return Ok(None);
        }
    }
    Ok(super::cooperative::complete(async { Ok(point(branches, 0.0, layout, &x).await?) }).ok())
}

pub(crate) fn solve_compiled(
    branches: &[DcBranch],
    time: f64,
    layout: &Layout,
    equation: impl Fn(&DcBranch) -> Result<Evaluation, Diagnostic>,
) -> Result<DcOperatingPoint, Diagnostic> {
    super::cooperative::complete(solve_compiled_async(branches, time, layout, |branch| {
        equation(branch).map_err(Into::into)
    }))
    .map_err(Into::into)
}

pub(super) async fn solve_compiled_async(
    branches: &[DcBranch],
    time: f64,
    layout: &Layout,
    equation: impl Fn(&DcBranch) -> Result<Evaluation, super::SolveError>,
) -> Result<DcOperatingPoint, super::SolveError> {
    let x =
        solve_compiled_values_async(branches, layout, None, |_, _, _| Ok(false), equation).await?;
    point(branches, time, layout, &x).await.map_err(Into::into)
}

pub(super) async fn solve_compiled_values_async(
    branches: &[DcBranch],
    layout: &Layout,
    cache_key: Option<(&std::sync::Arc<Vec<DcBranch>>, u64)>,
    stamp_rhs: impl Fn(usize, &DcBranch, &mut [f64]) -> Result<bool, super::SolveError>,
    equation: impl Fn(&DcBranch) -> Result<Evaluation, super::SolveError>,
) -> Result<Vec<f64>, super::SolveError> {
    if let Some(ports) = &layout.series {
        match solve_ports(branches, layout, ports, cache_key, &stamp_rhs, &equation).await {
            Ok(Some(x)) => return Ok(x),
            _ => {}
        }
    }
    let n = layout.size;
    let timing = super::progress::timer();
    let cached = cache_key.and_then(|(owner, step)| layout.symbolic.prepared(owner, step));
    let mut matrix = if cached.is_none() {
        Some(super::sparse::Matrix::new(n)?)
    } else {
        None
    };
    let mut rhs = vec![0.0; n];
    for (i, branch) in branches.iter().enumerate() {
        super::cooperative::checkpoint().await;
        if cached.is_some() && stamp_rhs(i, branch, &mut rhs)? {
            continue;
        }
        let mapping = &layout.mappings[i];
        let evaluation = equation(branch)?;
        for (local_row, row) in mapping.iter().enumerate() {
            if let Some(row) = *row {
                rhs[row] -= evaluation.residual[local_row];
            }
        }
        if let Some(matrix) = &mut matrix {
            layout.stamp(i, &evaluation.residual_jacobian, matrix)?;
        }
    }
    super::progress::assembled(timing);
    if let Some(cached) = cached {
        return cached.solve(&rhs, &layout.symbolic).await;
    }
    let matrix = matrix.expect("assembled on cache miss");
    if let Some((owner, step)) = cache_key {
        return layout
            .symbolic
            .prepare(owner, step, matrix)
            .await?
            .solve(&rhs, &layout.symbolic)
            .await;
    }
    matrix.solve_symbolic_async(&rhs, &layout.symbolic).await
}

pub(super) async fn point(
    branches: &[DcBranch],
    time: f64,
    layout: &Layout,
    x: &[f64],
) -> Result<DcOperatingPoint, Diagnostic> {
    stage_point(branches, time, layout, x, true).await
}

/// Unsampled interior winding stages consume only branch coordinates. The
/// final endpoint and all externally visible points also need the port index.
pub(super) async fn stage_point(
    branches: &[DcBranch],
    time: f64,
    layout: &Layout,
    x: &[f64],
    index_ports: bool,
) -> Result<DcOperatingPoint, Diagnostic> {
    stage_readings(branches, time, layout, x, index_ports, false, Vec::new()).await
}

/// After collocation heat recovery the junction currents and fixed-wire
/// losses have already been evaluated at these exact terminal voltages.
pub(super) async fn stage_readings(
    branches: &[DcBranch],
    time: f64,
    layout: &Layout,
    x: &[f64],
    index_ports: bool,
    recovered_heat: bool,
    mut results: Vec<BranchOperatingPoint>,
) -> Result<DcOperatingPoint, Diagnostic> {
    if !time.is_finite() || time < 0.0 {
        return Err(rejected("Invalid physical time"));
    }
    let voltages = if index_ports {
        layout.node_voltages(x)
    } else {
        HashMap::new()
    };
    results.clear();
    results.reserve(branches.len());
    let mut power_balance_watts = 0.0;
    for (i, branch) in branches.iter().enumerate() {
        if i % 16 == 0 {
            super::cooperative::checkpoint().await;
        }
        let mapping = &layout.mappings[i];
        let mut local_values: smallvec::SmallVec<[f64; 7]> = if mapping.len() <= 7 {
            let mut values = [0.0; 7];
            for (value, &row) in values.iter_mut().zip(mapping) {
                *value = row.map_or(0.0, |r| x[r]);
            }
            smallvec::SmallVec::from_buf_and_len(values, mapping.len())
        } else {
            layout.local_values(i, x).collect()
        };
        let va = local_values[0];
        let vb = local_values[1];
        // An unpowered thermal node at ambient can acquire a negative roundoff
        // residue in the coupled solve. Round to ambient only if the absolute
        // temperature is identical and the storage correction is below 1 fJ.
        if let Some(state) = branch.element.negative_internal_state(&local_values) {
            let rise = local_values[state.row];
            if let Some((thermal, row)) = branch.element.thermal_node()
                && thermal.ambient_kelvin + rise == thermal.ambient_kelvin
                && -rise * thermal.heat_capacity_joules_per_kelvin < 1e-15
            {
                local_values[row] = 0.0;
            } else {
                return Err(match state.unit {
                    crate::model::UnknownUnit::Kelvin => rejected(&format!(
                        "Converged thermal state is below its fixed ambient bath: branch={:?}, model={:?}, time={time}, values={local_values:?}",
                        branch.id, branch.element,
                    )),
                    _ => rejected(&format!(
                        "Negative RMS detector squared voltage: branch={:?}, time={time}, volts_squared={}",
                        branch.id, local_values[state.row],
                    )),
                });
            }
        }
        let current = local_values[2];
        let voltage = va - vb;
        // Assembly already evaluated the source constraint. An ideal source has zero internal
        // storage and dissipation.
        let (stored_joules, dissipated_watts) = if recovered_heat
            && (matches!(branch.element, Element::Rectifier(_))
                || matches!(branch.element, Element::ThermalResistor(m) if m.coefficient_per_kelvin == 0.0))
        {
            let (model, row) = branch.element.thermal_node().unwrap();
            // Rectifier balance was checked during recovery. For a fixed
            // wire also retain the finite voltage, heat and derivative checks.
            let rise = local_values[row];
            let heat = model.heat_capacity_joules_per_kelvin * rise;
            let cooling = model.conductance_watts_per_kelvin * rise;
            if let Element::ThermalResistor(m) = branch.element {
                let drop = m.ambient_ohms * current;
                if !(voltage - drop).is_finite()
                    || !(cooling - drop * current).is_finite()
                    || !(2.0 * m.ambient_ohms * current).is_finite()
                {
                    return Err(rejected("Non-finite recovered wire balance"));
                }
            }
            if !heat.is_finite()
                || !cooling.is_finite()
                || !(model.ambient_kelvin + rise).is_finite()
            {
                return Err(rejected("Non-finite recovered thermal state"));
            }
            (heat, cooling)
        } else if let Element::ThermalResistor(model) = branch.element {
            let balance = model.balance(&local_values)?;
            (balance.heat_joules, balance.cooling_watts)
        } else if let Element::Rectifier(model) = branch.element {
            let balance = model.balance(&local_values)?;
            (balance.heat_joules, balance.cooling_watts)
        } else if let Element::Meter { ohms } = branch.element {
            branch.element.validate()?;
            if local_values.iter().any(|v| !v.is_finite()) {
                return Err(rejected("Invalid meter local values"));
            }
            (0.0, ohms * current * current)
        } else if let Element::Windings(model) = branch.element {
            let (_, _, stored, loss) = model.balance(&local_values)?;
            (stored, loss)
        } else if matches!(
            branch.element,
            Element::FieldShaft { .. }
                | Element::ControlledGain { .. }
                | Element::Mixer { .. }
                | Element::IdealTransformer { .. }
                | Element::DcVoltageSource { .. }
                | Element::SineVoltageSource { .. }
                | Element::AcShaft { .. }
                | Element::AntennaPair { .. }
        ) {
            // These constraints were evaluated during assembly. Only the
            // antenna pair has a dissipative term, and none stores energy.
            branch.element.validate()?;
            if local_values.iter().any(|v| !v.is_finite()) {
                return Err(rejected("Invalid source or converter local values"));
            }
            let loss = if let Element::AntennaPair { siemens, coupling } = branch.element {
                crate::model::radio_ports::antenna_pair(&local_values, siemens, coupling).watts
            } else {
                0.0
            };
            (0.0, loss)
        } else if let Some(result) = branch.element.passive_stamp(voltage, current) {
            branch.element.validate()?;
            let stamp = result?;
            (stamp.stored_joules, stamp.dissipated_watts)
        } else {
            let time = if branch.element.source_clock().is_some() {
                0.0
            } else {
                time
            };
            let evaluation = branch.element.evaluate(&local_values, time)?;
            (evaluation.stored_joules, evaluation.dissipated_watts)
        };
        let absorbed_watts = voltage * current
            + local_values[3..2 * branch.element.port_count() - 1]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| (pair[0] - vb) * pair[1])
                .sum::<f64>();
        power_balance_watts += absorbed_watts;
        if !absorbed_watts.is_finite() || !power_balance_watts.is_finite() {
            return Err(rejected("Non-finite branch power"));
        }
        results.push(BranchOperatingPoint {
            id: branch.id,
            voltage,
            current,
            absorbed_watts,
            observed_watts: if matches!(branch.element, Element::Meter { .. }) {
                voltage * current
            } else {
                absorbed_watts
            },
            dissipated_watts,
            stored_joules,
            local_values,
        });
    }
    Ok(DcOperatingPoint {
        voltages,
        references: layout.references.clone(),
        branches: results,
        power_balance_watts,
    })
}
