//! Submit topology edits against a revision. Devices, ports and parallel branches retain stable
//! identities as matrix layouts change.

use crate::{
    model::{DeviceModel, element::{Element, rejected}},
    solver::dc::DcBranch,
};
use em_protocol::contract::{Diagnostic, Id, PortId};
use std::collections::{HashMap, HashSet};

pub(crate) mod chokes;
pub(crate) mod passive;
pub(crate) mod series;
pub(crate) mod voltage_loop;

/// Device and terminal relationships used by the transient observation controller.
pub(crate) struct GameObservations {
    pub magnetic_bridge: bool,
    pub internal_connections: Vec<bool>,
}

impl GameObservations {
    fn compile(branches: &[DcBranch]) -> Self {
        let mut winding_owners = HashSet::new();
        let mut instrument_ports = HashSet::new();
        let mut winding = false;
        let mut rectifier = false;
        for branch in branches {
            winding |= matches!(branch.element, Element::Windings(_));
            rectifier |= matches!(branch.element, Element::Rectifier(_));
            if matches!(branch.element, Element::AcShaft { .. } | Element::Windings(_)) {
                winding_owners.insert(branch.positive.device);
            }
            if !matches!(branch.element, Element::ThermalResistor(_) | Element::Rectifier(_)
                | Element::Resistor { .. } | Element::Inductor { .. } | Element::Capacitor { .. }
                | Element::Windings(_) | Element::DcVoltageSource { .. } | Element::SineVoltageSource { .. })
            {
                instrument_ports.extend(branch.ports());
            }
        }
        let internal_connections = branches.iter().map(|branch| {
            let same_device = branch.positive.device == branch.negative.device;
            let wire = !same_device && matches!(branch.element, Element::ThermalResistor(_));
            let winding = same_device && matches!(branch.element, Element::Inductor { .. })
                && winding_owners.contains(&branch.positive.device);
            (wire || winding) && !branch.ports().any(|port| instrument_ports.contains(&port))
        }).collect();
        Self { magnetic_bridge: winding && rectifier, internal_connections }
    }
}

pub(crate) struct Layout {
    pub clock_branches: Vec<usize>,
    pub(crate) game_observations: GameObservations,
    pub(crate) chokes: chokes::Chokes,
    pub(crate) rectifier_stages: crate::solver::transient::stage_ports::Cache,
    pub(crate) stage_assembly: crate::solver::transient::StageAssemblyCache,
    pub series: Option<series::SeriesPorts>,
    pub(crate) winding_rows: std::sync::Mutex<Option<(std::sync::Arc<Vec<DcBranch>>,
        std::sync::Arc<Vec<crate::solver::newton::InitialVoltageRow>>)>>,
    pub(crate) fixed_stage: std::sync::Mutex<Vec<(crate::solver::transient::Collocation,u64, std::sync::Arc<Vec<DcBranch>>, std::sync::Arc<crate::solver::sparse::Matrix>)>>,
    stage_pattern: std::sync::OnceLock<crate::solver::sparse::Symbolic>,

    pub branch_indices: HashMap<em_protocol::contract::Id, usize>,
    pub rows: HashMap<PortId, Option<usize>>,
    pub components: HashMap<PortId, usize>,
    pub passive_secondary_components: HashMap<Id, usize>,
    pub references: Vec<PortId>,
    pub coordinates: Coordinates,
}

impl std::ops::Deref for Layout {
    type Target = Coordinates;
    fn deref(&self) -> &Coordinates { &self.coordinates }
}

pub(crate) struct Coordinates {
    pub symbolic: crate::solver::sparse::Symbolic,
    pub node_count: usize,
    pub mappings: Vec<Vec<Option<usize>>>,
    pub(crate) assembly: Vec<Vec<EquationRow>>,
    current_inputs: Vec<bool>,
    pub size: usize,
    pub unknown_units: Vec<crate::model::UnknownUnit>,
}

/// Bind local row-major derivative offsets to full or eliminated circuit
/// coordinates once. Both Radau stages reuse the offsets with a stage stride.
pub(crate) struct EquationRow {
    pub local: usize,
    pub global: usize,
    pub derivatives: Vec<Derivative>,
    pub width: usize,
}

pub(crate) struct Derivative {
    pub local: usize,
    pub column: usize,
    pub slot: usize,
}

fn compile_assembly(branches: &[DcBranch], maps: &[Vec<Option<usize>>],
    returns: &[Option<(usize, Option<usize>)>]) -> Vec<Vec<EquationRow>> {
    let mut devices: Vec<Vec<EquationRow>> = branches.iter().zip(maps).enumerate().map(|(i, (branch, map))| {
        // Shunts substitute their current into KCL; their nodal columns
        // differ from the full constitutive model.
        let constitutive = map.len() == branch.element.unknown_count()
            && map.get(2).is_some_and(Option::is_some);
        map.iter().enumerate().filter_map(|(local, &global)| {
            let global = global?;
            let derivatives = map.iter().enumerate().filter_map(|(c, &col)| {
                if constitutive && !branch.element.has_derivative(local, c) {
                    let projected = returns.get(i).copied().flatten().is_some_and(|(output, input)| {
                        input == Some(c) && branch.element.has_derivative(local, output)
                    });
                    if !projected { return None; }
                }
                Some(Derivative { local: local * map.len() + c, column: col?, slot: 0 })
            }).collect();
            Some(EquationRow { local, global, derivatives, width: 0 })
        }).collect()
    }).collect();
    let mut columns = HashMap::<usize, Vec<usize>>::new();
    for row in devices.iter().flatten() {
        columns.entry(row.global).or_default().extend(row.derivatives.iter().map(|d| d.column));
    }
    for cols in columns.values_mut() {
        cols.sort_unstable();
        cols.dedup();
    }
    for row in devices.iter_mut().flatten() {
        let cols = &columns[&row.global];
        row.width = cols.len();
        for derivative in &mut row.derivatives {
            derivative.slot = cols.binary_search(&derivative.column).expect("compiled column");
        }
    }
    devices
}

impl Layout {
    pub fn compile(branches: &[DcBranch]) -> Result<Self, Diagnostic> {
        Self::compile_layout(branches, None, true)
    }

    pub(crate) fn compile_island(branches: &[DcBranch], independent: bool) -> Result<Self, Diagnostic> {
        // The small repeated RC, diode and winding islands reuse a representative
        // trajectory and its factors. A second port plan adds recovery work.
        Self::compile_layout(branches, None, !independent || branches.len() > 4)
    }

    pub(crate) fn compile_layout(branches: &[DcBranch], reference: Option<PortId>, reduce: bool) -> Result<Self, Diagnostic> {
        use crate::solver::replay_profile::{Section, Timer};
        let _layout = Timer::start(Section::Layout);
        use crate::solver::progress::InitializationProfile;
        let started = InitializationProfile::timer();
        if branches.len() > em_protocol::contract::MAX_BRANCHES {
            return Err(rejected("Circuit branch resource limit exceeded"));
        }
        let mut ids = HashSet::new();
        let mut shaft_clocks = HashSet::new();
        let mut clock_branches = Vec::new();
        let mut nodes = Vec::new();
        let mut index = HashMap::new();
        for (i, b) in branches.iter().enumerate() {
            b.element.validate()?;
            // Rotor windings share a phase. A broadcast source can acquire a
            // carrier through a parameter edit that reuses this layout.
            if matches!(b.element, Element::AcShaft { .. } | Element::FieldAcShaft { .. }) {
                if shaft_clocks.insert(b.clock_id()) { clock_branches.push(i); }
            } else if b.element.source_clock().is_some() || matches!(b.element, Element::Broadcast(_)) {
                clock_branches.push(i);
            }
            if b.additional_ports.len() + 2 != b.element.port_count() {
                return Err(rejected("Constitutive port count mismatch"));
            }
            if !ids.insert(b.id) || b.positive == b.negative {
                return Err(rejected("Duplicate branch identity or collapsed terminals"));
            }
            for port in b.ports() {
                if let std::collections::hash_map::Entry::Vacant(entry) = index.entry(port) {
                    entry.insert(nodes.len());
                    nodes.push(port);
                }
            }
        }
        let mut adjacency = vec![Vec::new(); nodes.len()];
        for b in branches {
            let ports = b.ports().collect::<Vec<_>>();
            for (p, q) in b.element.electrical_edges() {
                let a = index[&ports[p]];
                let z = index[&ports[q]];
                adjacency[a].push(z);
                adjacency[z].push(a);
            }
        }
        let mut seen = vec![false; nodes.len()];
        let mut references = Vec::new();
        let mut rows = vec![None; nodes.len()];
        let mut node_count = 0;
        let mut components = vec![0; nodes.len()];
        for root in reference.map(|p| index[&p]).into_iter().chain(0..nodes.len()) {
            if seen[root] {
                continue;
            }
            references.push(nodes[root]);
            let component = references.len() - 1;
            components[root] = component;
            seen[root] = true;
            let mut stack = vec![root];
            while let Some(node) = stack.pop() {
                for &next in &adjacency[node] {
                    if !seen[next] {
                        seen[next] = true;
                        components[next] = component;
                        rows[next] = Some(node_count);
                        node_count += 1;
                        stack.push(next);
                    }
                }
            }
        }
        for b in branches {
            if matches!(b.element, crate::model::element::Element::Meter { .. })
                && components[index[&b.positive]] != components[index[&b.negative]]
            {
                return Err(rejected(
                    "Wattmeter voltage reference belongs to a different floating island",
                ));
            }
        }
        // Only passive, galvanically isolated secondary circuits qualify for the
        // gameplay common-mode tolerance. Inspect every terminal, including sense inputs.
        use crate::model::element::Element;
        let component_of = |port: PortId| components[index[&port]];
        let mut passive = vec![true; references.len()];
        for b in branches {
            match b.element {
                Element::Windings(_) | Element::Resistor { .. } | Element::Capacitor { .. }
                | Element::Inductor { .. } => {}
                _ => {
                    for port in b.ports() { passive[component_of(port)] = false; }
                }
            }
        }
        let passive_secondary_components = branches.iter().filter_map(|b| {
            if !matches!(b.element, Element::Windings(_)) { return None; }
            let secondary = component_of(b.additional_ports[0]);
            (secondary != component_of(b.positive) && passive[secondary]).then_some((b.id, secondary))
        }).collect();
        let mut size = node_count;
        let mappings: Vec<Vec<Option<usize>>> = branches
            .iter()
            .map(|b| {
                let mut mapping = vec![
                    rows[index[&b.positive]],
                    rows[index[&b.negative]],
                    Some(size),
                ];
                size += 1;
                for port in &b.additional_ports {
                    mapping.push(rows[index[port]]);
                    mapping.push(Some(size));
                    size += 1;
                }
                while mapping.len() < b.element.unknown_count() {
                    mapping.push(Some(size));
                    size += 1;
                }
                mapping
            })
            .collect();
        let mut unknown_units = vec![crate::model::UnknownUnit::Volt; size];
        for (branch, mapping) in branches.iter().zip(&mappings) {
            let units = branch.element.unknown_units();
            if units.len() != mapping.len() {
                return Err(rejected("Constitutive unknown metadata mismatch"));
            }
            for (row, unit) in mapping.iter().zip(units) {
                if let Some(row) = row { unknown_units[*row] = unit; }
            }
        }
        // The local sparsity pattern covers initialization constraints and derivatives that vanish
        // at the current parameters.
        let assembly = compile_assembly(branches, &mappings, &[]);
        let mut pattern = crate::solver::sparse::Matrix::new(size)?;
        for device in &assembly {
            for row in device {
                for d in &row.derivatives { pattern.add(row.global, d.column, 1.0)?; }
            }
        }
        let ordering = InitializationProfile::timer();
        let mut symbolic = pattern.analyze()?;
        symbolic.plan_series(node_count, &mappings, branches);
        if let (Some(started), Some(ordering)) = (started, ordering) {
            InitializationProfile::report_layout(started, ordering, size);
        }
        Ok(Self {
            clock_branches,
            series: if reduce { series::SeriesPorts::compile(branches, &mappings, node_count, &unknown_units)? } else { None },
            winding_rows: Default::default(),
            game_observations: GameObservations::compile(branches),
            chokes: chokes::Chokes::compile(branches),
            fixed_stage: Default::default(),
            rectifier_stages: Default::default(),
            stage_assembly: Default::default(),
            stage_pattern: Default::default(),
            passive_secondary_components,
            branch_indices: branches.iter().enumerate().map(|(i, b)| (b.id, i)).collect(),
            components: nodes.iter().copied().zip(components).collect(),
            rows: nodes.into_iter().zip(rows).collect(),
            references,
            coordinates: Coordinates { symbolic, unknown_units, node_count, mappings, assembly, size, current_inputs: Vec::new() },
        })
    }

    /// Include both collocation stages and derivatives that are zero at the first Newton iterate.
    pub(crate) fn coupled_pattern(&self) -> &crate::solver::sparse::Symbolic {
        self.stage_pattern.get_or_init(|| self.symbolic.coupled_stages())
    }

}

impl Coordinates {
    // An eliminated field sensor uses local slot 4 to read another port's
    // current. Its former voltage equation no longer has a row.
    pub(crate) fn has_equation(&self, branch: usize, local: usize) -> bool {
        local != 4 || !self.current_inputs.get(branch).copied().unwrap_or(false)
    }

    pub(crate) fn stamp(&self, branch: usize, values: &[f64], matrix: &mut crate::solver::sparse::Matrix)
        -> Result<(), crate::solver::SolveError>
    {
        for row in &self.assembly[branch] {
            for d in &row.derivatives {
                let value = values[d.local];
                if value != 0.0 { matrix.add_bound(row.global, d.column, d.slot, value)?; }
            }
        }
        Ok(())
    }

    pub fn local(&self, index: usize, x: &[f64]) -> Vec<f64> {
        self.local_values(index, x).collect()
    }

    pub(crate) fn local_values<'a>(&'a self, index: usize, x: &'a [f64]) -> impl Iterator<Item = f64> + 'a {
        self.mappings[index]
            .iter()
            .map(move |row| row.map_or(0.0, |r| x[r]))
    }
}
