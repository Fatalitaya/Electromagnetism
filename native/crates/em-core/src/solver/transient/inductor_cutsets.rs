use super::{DcBranch, Diagnostic, Element, InitialConditions, rejected};
use crate::{solver::newton::InitialVoltageRow, state::InitialStorage, topology::Layout};
use em_protocol::contract::{Id, PortId};
use std::collections::HashMap;

#[derive(Default)]
struct Region {
    row: Option<usize>,
    net_current: f64,
    absolute_current: f64,
    inverse_inductance: f64,
    coefficients: Vec<(usize, f64)>,
}

#[derive(Default)]
pub(super) struct CutsetInitialization {
    pub voltage_rows: Vec<InitialVoltageRow>,
    pub transferred_fluxes: Vec<(Id, InitialStorage)>,
    pub opening_loss_joules: f64,
}

/// Inductors with prescribed flux can form a cutset. Regional KCL constrains the prescribed
/// currents; differentiating it supplies a boundary voltage constraint.
pub(super) fn prepare(
    branches: &[DcBranch],
    layout: &Layout,
    initial: &InitialConditions,
    topology_changed: bool,
) -> Result<CutsetInitialization, Diagnostic> {
    let mut result = CutsetInitialization::default();
    let held = |b: &DcBranch| matches!(b.element, Element::Inductor { .. } | Element::Windings(_));
    if !branches.iter().any(held) {
        return Ok(result);
    }
    let mut neighbors = HashMap::<PortId, Vec<PortId>>::new();
    for branch in branches.iter().filter(|b| !held(b)) {
        let ports: Vec<_> = branch.ports().collect();
        for (a, b) in branch.element.electrical_edges() {
            neighbors.entry(ports[a]).or_default().push(ports[b]);
            neighbors.entry(ports[b]).or_default().push(ports[a]);
        }
    }

    let mut membership = HashMap::new();
    let mut regions = Vec::new();
    // Traverse from existing reference nodes so each region retains its voltage reference.
    for port in layout
        .references
        .iter()
        .copied()
        .chain(branches.iter().flat_map(DcBranch::ports))
    {
        if membership.contains_key(&port) {
            continue;
        }
        let id = regions.len();
        let mut row = layout.rows[&port];
        membership.insert(port, id);
        let mut stack = vec![port];
        while let Some(node) = stack.pop() {
            row = row.min(layout.rows[&node]);
            for &other in neighbors.get(&node).into_iter().flatten() {
                if let std::collections::hash_map::Entry::Vacant(entry) = membership.entry(other) {
                    entry.insert(id);
                    stack.push(other);
                }
            }
        }
        regions.push(Region {
            row,
            ..Region::default()
        });
    }

    // Each magnetic block has one or two independently oriented electrical ports.
    // Retain both columns even when one winding lies entirely inside a region.
    let mut blocks = Vec::new();
    for branch in branches.iter().filter(|b| held(b)) {
        let ports: Vec<_> = branch.ports().collect();
        let edges = branch.element.electrical_edges();
        let ends: Vec<_> = edges.iter().map(|&(a, b)| (ports[a], ports[b])).collect();
        if ends.iter().all(|(a, b)| membership[a] == membership[b]) {
            continue;
        }
        let (currents, inverse, resistance) = match (&branch.element, initial.get(&branch.id)) {
            (Element::Inductor { henries }, Some(InitialStorage::FluxWebers(flux))) => (
                [flux / henries, 0.0],
                [[1.0 / henries, 0.0], [0.0, 0.0]],
                [0.0, 0.0],
            ),
            (Element::Windings(m), Some(InitialStorage::WindingFluxes { primary, secondary })) => {
                let (ip, is) = m.currents(*primary, *secondary);
                let (pp, sp) = m.currents(1.0, 0.0);
                let (ps, ss) = m.currents(0.0, 1.0);
                (
                    [ip, is],
                    [[pp, ps], [sp, ss]],
                    [m.primary_ohms, m.secondary_ohms],
                )
            }
            _ => {
                return Err(rejected(&format!(
                    "Missing magnetic cutset storage for branch {:?}",
                    branch.id
                )));
            }
        };
        for (i, &(a, b)) in ends.iter().enumerate() {
            if membership[&a] == membership[&b] {
                continue;
            }
            for (port, sign) in [(a, 1.0), (b, -1.0)] {
                let region = &mut regions[membership[&port]];
                region.net_current += sign * currents[i];
                region.absolute_current += currents[i].abs();
                region.inverse_inductance += inverse[i][i];
                // Differentiated KCL: A L^-1 (v - R i) = 0.
                for (j, &(dot, ret)) in ends.iter().enumerate() {
                    let weight = sign * inverse[i][j];
                    for (column, coeff) in [
                        (layout.rows[&dot], weight),
                        (layout.rows[&ret], -weight),
                        (
                            layout.mappings[layout.branch_indices[&branch.id]][2 + 2 * j],
                            -weight * resistance[j],
                        ),
                    ] {
                        if let Some(col) = column {
                            region.coefficients.push((col, coeff));
                        }
                    }
                }
            }
        }
        blocks.push((branch, ends, inverse));
    }
    let inconsistent = |r: &Region| {
        !r.net_current.is_finite()
            || !r.inverse_inductance.is_finite()
            || r.net_current.abs() > 1e-12 + 1e-9 * r.absolute_current
    };
    // Only walk the members for diagnostics when a physical constraint fails.
    let cutset_failure = |stage: &str, index: usize, region: &Region| {
        let members: Vec<_> = branches
            .iter()
            .filter(|b| held(b))
            .filter_map(|branch| {
                let ports: Vec<_> = branch.ports().collect();
                branch
                    .element
                    .electrical_edges()
                    .iter()
                    .any(|&(a, b)| {
                        (membership[&ports[a]] == index) != (membership[&ports[b]] == index)
                    })
                    .then_some(branch.id)
            })
            .collect();
        rejected(&format!(
            "{stage}: winding cutset net current={} A, absolute current={} A, branches={members:?}",
            region.net_current, region.absolute_current
        ))
    };
    if let Some(index) = regions.iter().position(inconsistent) {
        if !topology_changed {
            return Err(cutset_failure(
                "Initial winding currents violate Kirchhoff's current law across a cutset",
                index,
                &regions[index],
            ));
        }
        // One region per galvanic component already contains its reference node.
        // Removing that row gives independent incidence rows and an SPD impulse system.
        let mut rhs = Vec::new();
        let rows: Vec<_> = regions
            .iter()
            .map(|r| {
                r.row.filter(|_| r.inverse_inductance > 0.0).map(|_| {
                    rhs.push(r.net_current);
                    rhs.len() - 1
                })
            })
            .collect();
        let mut matrix = crate::solver::sparse::Matrix::new(rhs.len())?;
        for (_, ends, inverse) in &blocks {
            for (i, &(a, b)) in ends.iter().enumerate() {
                if membership[&a] == membership[&b] {
                    continue;
                }
                for (port, sign) in [(a, 1.0), (b, -1.0)] {
                    let Some(row) = rows[membership[&port]] else {
                        continue;
                    };
                    for (j, &(dot, ret)) in ends.iter().enumerate() {
                        if membership[&dot] == membership[&ret] {
                            continue;
                        }
                        for (other, orientation) in [(dot, 1.0), (ret, -1.0)] {
                            if let Some(col) = rows[membership[&other]] {
                                matrix.add(row, col, sign * inverse[i][j] * orientation)?;
                            }
                        }
                    }
                }
            }
        }
        let impulse = matrix.solve(&rhs)?;
        let potential = |p: PortId| rows[membership[&p]].map_or(0.0, |i| impulse[i]);
        for r in &mut regions {
            r.net_current = 0.0;
            r.absolute_current = 0.0;
        }
        for (branch, ends, inverse) in blocks {
            let mut delta_flux = [0.0; 2];
            for (j, &(a, b)) in ends.iter().enumerate() {
                delta_flux[j] = potential(b) - potential(a);
            }
            let storage = match initial[&branch.id] {
                InitialStorage::FluxWebers(flux) => {
                    InitialStorage::FluxWebers(flux + delta_flux[0])
                }
                InitialStorage::WindingFluxes { primary, secondary } => {
                    InitialStorage::WindingFluxes {
                        primary: primary + delta_flux[0],
                        secondary: secondary + delta_flux[1],
                    }
                }
                _ => unreachable!(),
            };
            // Validate currents reconstructed from the flux values that the integrator receives.
            let retained = match (&branch.element, &storage) {
                (Element::Inductor { henries }, InitialStorage::FluxWebers(flux)) => {
                    [flux / henries, 0.0]
                }
                (Element::Windings(m), InitialStorage::WindingFluxes { primary, secondary }) => {
                    let (ip, is) = m.currents(*primary, *secondary);
                    [ip, is]
                }
                _ => unreachable!(),
            };
            for (i, &(a, b)) in ends.iter().enumerate() {
                let change = inverse[i][0] * delta_flux[0] + inverse[i][1] * delta_flux[1];
                if membership[&a] != membership[&b] {
                    for (port, sign) in [(a, 1.0), (b, -1.0)] {
                        let r = &mut regions[membership[&port]];
                        r.net_current += sign * retained[i];
                        r.absolute_current += retained[i].abs();
                    }
                }
                result.opening_loss_joules += 0.5 * delta_flux[i] * change;
            }
            result.transferred_fluxes.push((branch.id, storage));
        }
        if let Some(index) = regions.iter().position(inconsistent) {
            return Err(cutset_failure(
                "Inconsistent winding currents after topology transfer",
                index,
                &regions[index],
            ));
        }
    }
    for r in regions {
        if let Some(row) = r.row
            && r.inverse_inductance > 0.0
        {
            // Convert to volts for comparison with the Newton residual tolerance.
            let coefficients = r
                .coefficients
                .into_iter()
                .map(|(column, weight)| (column, weight / r.inverse_inductance))
                .collect();
            result
                .voltage_rows
                .push(InitialVoltageRow { row, coefficients });
        }
    }
    Ok(result)
}
