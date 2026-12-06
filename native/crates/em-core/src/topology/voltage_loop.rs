use crate::{
    model::element::Element,
    solver::dc::DcBranch,
    state::{InitialConditions, InitialStorage},
};
use em_protocol::contract::{Diagnostic, Id, PortId};
use std::collections::HashMap;

/// Explain a failed initialization using only independently prescribed voltages.
/// Traversal from the positive to the negative terminal counts a positive drop.
pub(crate) fn explain(
    mut failure: Diagnostic,
    branches: &[DcBranch],
    initial: Option<&InitialConditions>,
    phases: &HashMap<Id, f64>,
) -> Diagnostic {
    let mut edges = HashMap::<PortId, Vec<(PortId, usize, bool, f64)>>::new();
    let mut roots = Vec::new();
    for (i, branch) in branches.iter().enumerate() {
        let volts = match branch.element {
            Element::DcVoltageSource { volts } => volts,
            Element::ShaftBoundary {
                newton_metres_per_ampere,
                radians_per_second,
            } => newton_metres_per_ampere * radians_per_second,
            Element::AcShaft { .. } | Element::SineVoltageSource { .. } => {
                let Some((_, initial_phase)) = branch.element.source_clock() else {
                    continue;
                };
                let phase = phases
                    .get(&branch.clock_id())
                    .copied()
                    .unwrap_or(initial_phase);
                let Some(volts) = branch.element.source_voltage(phase) else {
                    continue;
                };
                volts
            }
            Element::Inductor { .. } if initial.is_none() => 0.0,
            Element::Capacitor { farads } => {
                let Some(InitialStorage::ChargeCoulombs(q)) =
                    initial.and_then(|v| v.get(&branch.id))
                else {
                    continue;
                };
                q / farads
            }
            _ => continue,
        };
        if !edges.contains_key(&branch.positive) {
            roots.push(branch.positive);
        }
        edges
            .entry(branch.positive)
            .or_default()
            .push((branch.negative, i, true, volts));
        edges
            .entry(branch.negative)
            .or_default()
            .push((branch.positive, i, false, -volts));
    }
    let mut visited = std::collections::HashSet::new();
    let mut depth = HashMap::new();
    let mut path = Vec::<(usize, bool, f64)>::new();
    for root in roots {
        if !visited.insert(root) {
            continue;
        }
        depth.insert(root, 0);
        let mut stack = vec![(root, 0)];
        while let Some((node, next)) = stack.last_mut() {
            let Some(&(other, i, forward, drop)) = edges[node].get(*next) else {
                depth.remove(node);
                stack.pop();
                path.pop();
                continue;
            };
            *next += 1;
            if path.last().is_some_and(|e| e.0 == i) {
                continue;
            }
            if let Some(&start) = depth.get(&other) {
                let cycle = path[start..].iter().copied().chain([(i, forward, drop)]);
                let mut sum = 0.0;
                let mut magnitude = 0.0;
                let mut route = Vec::new();
                for (index, forward, volts) in cycle {
                    let [hi, lo] = branches[index].id.0;
                    route.push(format!(
                        "{}{hi:016x}{lo:016x}",
                        if forward { '+' } else { '-' }
                    ));
                    sum += volts;
                    magnitude += volts.abs();
                }
                let roundoff = f64::EPSILON * route.len() as f64 * magnitude;
                let kind = if sum.abs() > roundoff {
                    "contradictory"
                } else {
                    "redundant"
                };
                failure.reason.push_str(&format!(
                    "; {kind} ideal voltage loop, sum={sum:e} V, branches=[{}]",
                    route.join(", ")
                ));
                return failure;
            }
            if visited.insert(other) {
                path.push((i, forward, drop));
                depth.insert(other, path.len());
                stack.push((other, 0));
            }
        }
    }
    failure
}
