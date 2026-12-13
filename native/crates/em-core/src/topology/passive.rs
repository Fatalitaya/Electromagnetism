//! Exact passive tree cuts. Numerical pivots and recovery are owned by the
//! sparse solver for the actual DC or integration-stage coefficients.
use crate::solver::dc::DcBranch;
use std::collections::HashSet;

pub(crate) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("EM_PASSIVE_COMPILER").is_some_and(|v| v == "1"))
}

pub(crate) fn linear_dynamic_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("EM_LINEAR_TWO_STATE").is_some_and(|v| v == "1"))
}

/// Retain every terminal attached to an external model, including sense pins.
/// The dynamic cut also returns its branch-current rows for the two coupled stages.
pub(crate) fn tree_rows(
    nodes: usize,
    mappings: &[Vec<Option<usize>>],
    branches: &[DcBranch],
    dynamic: bool,
) -> (Vec<bool>, Vec<usize>) {
    let mut boundary = vec![false; nodes];
    let mut adjacent = vec![Vec::new(); nodes];
    for (map, branch) in mappings.iter().zip(branches) {
        let (a, z) = (map[0], map[1]);
        // At zero temperature coefficient the electrical resistance is fixed.
        // Keep the original current and thermal equations for recovery and trips.
        let fixed_resistor = branch.element.shunt_conductance().is_some()
            || matches!(branch.element, crate::model::element::Element::ThermalResistor(model)
                if model.coefficient_per_kelvin == 0.0 && model.ambient_ohms.recip().is_finite());
        let storage = dynamic
            && matches!(
                branch.element,
                crate::model::element::Element::Inductor { .. }
                    | crate::model::element::Element::Capacitor { .. }
            );
        if (fixed_resistor || storage) && a != z {
            if let Some(a) = a {
                adjacent[a].push((z, map[2].unwrap(), storage));
            }
            if let Some(z) = z {
                adjacent[z].push((a, map[2].unwrap(), storage));
            }
        } else {
            for &row in map.iter().flatten().filter(|&&row| row < nodes) {
                boundary[row] = true;
            }
        }
    }
    let mut interior = vec![false; nodes];
    let mut current_rows = Vec::new();
    let mut seen = boundary.clone();
    for root in 0..nodes {
        if seen[root] || adjacent[root].is_empty() {
            continue;
        }
        let mut component = Vec::new();
        let mut pending = vec![root];
        let mut ports = HashSet::new();
        let mut internal_ends = 0usize;
        let mut external_edges = 0usize;
        let mut currents = Vec::new();
        let mut storage_count = 0usize;
        seen[root] = true;
        while let Some(row) = pending.pop() {
            component.push(row);
            for &(other, current, storage) in &adjacent[row] {
                if dynamic && other.is_none_or(|next| boundary[next] || row < next) {
                    currents.push(current);
                    storage_count += usize::from(storage);
                }
                if let Some(next) = other
                    && !boundary[next]
                {
                    internal_ends += 1;
                    if !seen[next] {
                        seen[next] = true;
                        pending.push(next);
                    }
                } else {
                    external_edges += 1;
                    ports.insert(other);
                }
            }
        }
        let edges = internal_ends / 2 + external_edges;
        let count = ports.len();
        // For a tree |E| = |V| - 1. The Schur complement can connect every
        // pair of ports; reject a boundary clique larger than the original cut.
        let fits = if dynamic {
            let stage_ports = 2 * count;
            // The left and right stage port voltages can all couple.
            (1..=2).contains(&storage_count)
                && stage_ports.saturating_mul(stage_ports.saturating_sub(1)) / 2
                    <= 2 * (component.len() + edges)
        } else {
            count.saturating_mul(count.saturating_sub(1)) / 2 <= edges
        };
        if count >= 2 && fits && edges == component.len() + count - 1 {
            current_rows.extend(currents);
            for row in component {
                interior[row] = true;
            }
        }
    }
    (interior, current_rows)
}
