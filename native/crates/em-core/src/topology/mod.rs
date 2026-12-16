//! Submit topology edits against a revision. Devices, ports and parallel branches retain stable
//! identities as matrix layouts change.

use crate::{
    model::{
        DeviceModel,
        element::{Element, rejected},
    },
    solver::dc::DcBranch,
};
use em_protocol::contract::{Diagnostic, Id, PortId};
use std::collections::{HashMap, HashSet};

pub(crate) mod chokes;
pub(crate) mod passive;
pub(crate) mod series;
pub(crate) mod voltage_loop;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObservationKind {
    Internal,
    Load,
    Storage,
    Thermal,
    Mechanical,
    Instrument,
    Protection,
    Other,
}

/// Device and terminal relationships used by the transient observation controller.
pub(crate) struct ObservationPlan {
    pub magnetic_bridge: bool,
    pub sine_rectifier: bool,
    pub inductor_ports: HashSet<(PortId, PortId)>,
    pub winding_connections: Vec<bool>,
    pub kinds: Vec<ObservationKind>,
    pub has_mixer: bool,
    pub has_rectifier: bool,
    pub mixer_drives: HashMap<usize, usize>,
}

impl ObservationPlan {
    fn compile(branches: &[DcBranch]) -> Self {
        let mut winding_owners = HashSet::new();
        let mut instrument_ports = HashSet::new();
        let mut winding = false;
        let mut rectifier = false;
        for branch in branches {
            winding |= matches!(branch.element, Element::Windings(_));
            rectifier |= matches!(branch.element, Element::Rectifier(_));
            if matches!(
                branch.element,
                Element::AcShaft { .. } | Element::Windings(_)
            ) {
                winding_owners.insert(branch.positive.device);
            }
            if !matches!(
                branch.element,
                Element::ThermalResistor(_)
                    | Element::Rectifier(_)
                    | Element::Insulation(_)
                    | Element::Resistor { .. }
                    | Element::Inductor { .. }
                    | Element::Capacitor { .. }
                    | Element::Windings(_)
                    | Element::DcVoltageSource { .. }
                    | Element::SineVoltageSource { .. }
            ) {
                instrument_ports.extend(branch.ports());
            }
        }
        // A degree-two drive terminal carries exactly the mixer's input current.
        let mut mixer_drives = HashMap::new();
        if branches
            .iter()
            .any(|b| matches!(b.element, Element::AntennaPair { .. }))
            && branches
                .iter()
                .any(|b| matches!(b.element, Element::Diode { .. }))
            && branches
                .iter()
                .any(|b| matches!(b.element, Element::Mixer { .. }))
        {
            let mut counts = HashMap::new();
            let mut mixers = HashMap::new();
            for (i, b) in branches.iter().enumerate() {
                for p in b.ports() {
                    *counts.entry(p).or_insert(0_usize) += 1;
                }
                if matches!(b.element, Element::Mixer { .. }) {
                    mixers.insert((b.positive, b.negative), i);
                }
            }
            for (i, b) in branches.iter().enumerate() {
                if matches!(b.element, Element::ControlledGain { .. })
                    && let [out, ret, ..] = b.additional_ports.as_slice()
                    && out != ret
                    && counts.get(out) == Some(&2)
                    && let Some(&mixer) = mixers.get(&(*out, *ret))
                {
                    mixer_drives.insert(i, mixer);
                }
            }
        }
        let kinds = branches
            .iter()
            .map(|branch| {
                use ObservationKind::*;
                let same_device = branch.positive.device == branch.negative.device;
                let instrumented = branch.ports().any(|port| instrument_ports.contains(&port));
                match branch.element {
                    Element::ThermalResistor(_) if !same_device && !instrumented => Internal,
                    Element::ThermalResistor(_) => Thermal,
                    Element::Resistor { .. } if !instrumented => Load,
                    Element::Resistor { .. } | Element::Meter { .. } => Instrument,
                    Element::Inductor { .. } | Element::Capacitor { .. } | Element::Windings(_) => {
                        Storage
                    }
                    Element::FieldAcShaft { .. }
                    | Element::FieldShaft { .. }
                    | Element::ShaftBoundary { .. }
                    | Element::AcShaft { .. } => Mechanical,
                    Element::Relay { .. } | Element::Rectifier(_) | Element::Insulation(_) => {
                        Protection
                    }
                    _ => Other,
                }
            })
            .collect();
        let inductor_ports = branches
            .iter()
            .filter(|b| matches!(b.element, Element::Inductor { .. }))
            .flat_map(|b| [(b.positive, b.negative), (b.negative, b.positive)])
            .collect();
        Self {
            magnetic_bridge: winding && rectifier,
            sine_rectifier: rectifier
                && branches
                    .iter()
                    .any(|b| matches!(b.element, Element::SineVoltageSource { .. }))
                && branches.iter().all(|b| {
                    matches!(
                        b.element,
                        Element::SineVoltageSource { .. }
                            | Element::Meter { .. }
                            | Element::Capacitor { .. }
                            | Element::Rectifier(_)
                            | Element::Insulation(_)
                            | Element::ThermalResistor(_)
                            | Element::Resistor { .. }
                    )
                }),
            winding_connections: branches
                .iter()
                .map(|b| {
                    matches!(b.element, Element::Inductor { .. })
                        && b.positive.device == b.negative.device
                        && winding_owners.contains(&b.positive.device)
                        && !b.ports().any(|p| instrument_ports.contains(&p))
                })
                .collect(),
            kinds,
            has_rectifier: rectifier,
            has_mixer: branches
                .iter()
                .any(|b| matches!(b.element, Element::Mixer { .. })),
            mixer_drives,
            inductor_ports,
        }
    }
}

pub(crate) struct Layout {
    pub clock_branches: Vec<usize>,
    /// Consecutive windings on the same rotor, in branch order.
    pub(crate) shared_rotors: Vec<(usize, usize)>,
    pub(crate) region: crate::solver::transient::RegionPlan,
    pub(crate) game_observations: ObservationPlan,
    pub(crate) chokes: chokes::Chokes,
    pub(crate) rectifier_stages: crate::solver::transient::stage_ports::Cache,
    pub(crate) port_cache: std::sync::Arc<crate::solver::transient::PortCache>,
    pub(crate) stage_assembly: crate::solver::transient::StageAssemblyCache,
    pub series: Option<series::SeriesPorts>,
    pub(crate) winding_rows: std::sync::Mutex<
        Option<(
            std::sync::Arc<Vec<DcBranch>>,
            std::sync::Arc<Vec<crate::solver::newton::InitialVoltageRow>>,
        )>,
    >,
    pub(crate) fixed_stage: std::sync::Mutex<
        Vec<(
            crate::solver::transient::Collocation,
            u64,
            std::sync::Arc<Vec<DcBranch>>,
            std::sync::Arc<crate::solver::sparse::Matrix>,
        )>,
    >,
    stage_pattern: std::sync::OnceLock<crate::solver::sparse::Symbolic>,

    pub branch_indices: HashMap<em_protocol::contract::Id, usize>,
    pub rows: HashMap<PortId, Option<usize>>,
    voltage_template: std::sync::OnceLock<HashMap<PortId, f64>>,
    // One local coordinate per node, built only for sampled interior stages.
    voltage_slots: std::sync::OnceLock<Vec<Option<(usize, usize)>>>,
    pub components: HashMap<PortId, usize>,
    pub passive_secondary_components: HashMap<Id, usize>,
    pub references: Vec<PortId>,
    pub coordinates: Coordinates,
}

impl std::ops::Deref for Layout {
    type Target = Coordinates;
    fn deref(&self) -> &Coordinates {
        &self.coordinates
    }
}

pub(crate) struct Coordinates {
    pub symbolic: crate::solver::sparse::Symbolic,
    pub node_count: usize,
    pub mappings: Vec<Vec<Option<usize>>>,
    pub(crate) assembly: std::sync::Arc<Vec<Vec<EquationRow>>>,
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

fn compile_assembly(
    branches: &[DcBranch],
    maps: &[Vec<Option<usize>>],
    returns: &[Option<(usize, Option<usize>)>],
) -> Vec<Vec<EquationRow>> {
    let mut devices: Vec<Vec<EquationRow>> = branches
        .iter()
        .zip(maps)
        .enumerate()
        .map(|(i, (branch, map))| {
            // Shunts substitute their current into KCL; their nodal columns
            // differ from the full constitutive model.
            let constitutive = map.len() == branch.element.unknown_count()
                && map.get(2).is_some_and(Option::is_some);
            map.iter()
                .enumerate()
                .filter_map(|(local, &global)| {
                    let global = global?;
                    let derivatives = map
                        .iter()
                        .enumerate()
                        .filter_map(|(c, &col)| {
                            if constitutive && !branch.element.has_derivative(local, c) {
                                let projected = returns.get(i).copied().flatten().is_some_and(
                                    |(output, input)| {
                                        input == Some(c)
                                            && branch.element.has_derivative(local, output)
                                    },
                                );
                                if !projected {
                                    return None;
                                }
                            }
                            Some(Derivative {
                                local: local * map.len() + c,
                                column: col?,
                                slot: 0,
                            })
                        })
                        .collect();
                    Some(EquationRow {
                        local,
                        global,
                        derivatives,
                        width: 0,
                    })
                })
                .collect()
        })
        .collect();
    let mut columns = HashMap::<usize, Vec<usize>>::new();
    for row in devices.iter().flatten() {
        columns
            .entry(row.global)
            .or_default()
            .extend(row.derivatives.iter().map(|d| d.column));
    }
    for cols in columns.values_mut() {
        cols.sort_unstable();
        cols.dedup();
    }
    for row in devices.iter_mut().flatten() {
        let cols = &columns[&row.global];
        row.width = cols.len();
        for derivative in &mut row.derivatives {
            derivative.slot = cols
                .binary_search(&derivative.column)
                .expect("compiled column");
        }
    }
    devices
}

impl Layout {
    /// Reuse the hashed port keys without relying on the iteration order of
    /// two maps. Each template value is its own exact dense index (-1 for a
    /// reference node). Only the private copy is ever filled with voltages.
    pub(crate) fn node_voltages(&self, x: &[f64]) -> HashMap<PortId, f64> {
        let mut result = self
            .voltage_template
            .get_or_init(|| {
                self.rows
                    .iter()
                    .map(|(&port, &row)| (port, row.map_or(-1.0, |r| r as f64)))
                    .collect()
            })
            .clone();
        for slot in result.values_mut() {
            *slot = if *slot < 0.0 { 0.0 } else { x[*slot as usize] };
        }
        result
    }

    pub fn compile(branches: &[DcBranch]) -> Result<Self, Diagnostic> {
        Self::compile_layout(branches, None, true)
    }

    pub(crate) fn compile_island(
        branches: &[DcBranch],
        independent: bool,
    ) -> Result<Self, Diagnostic> {
        // The small repeated RC, diode and winding islands reuse a representative
        // trajectory and its factors. A second port plan adds recovery work.
        Self::compile_layout(branches, None, !independent || branches.len() > 4)
    }

    pub(crate) fn compile_layout(
        branches: &[DcBranch],
        reference: Option<PortId>,
        reduce: bool,
    ) -> Result<Self, Diagnostic> {
        use crate::solver::replay_profile::{Section, Timer};
        let _layout = Timer::start(Section::Layout);
        use crate::solver::progress::InitializationProfile;
        let started = InitializationProfile::timer();
        if branches.len() > em_protocol::contract::MAX_BRANCHES {
            return Err(rejected("Circuit branch resource limit exceeded"));
        }
        let mut ids = HashSet::new();
        let mut shaft_clocks = HashMap::new();
        let mut shared_rotors = Vec::new();
        let mut clock_branches = Vec::new();
        let mut nodes = Vec::new();
        let mut index = HashMap::new();
        for (i, b) in branches.iter().enumerate() {
            b.element.validate()?;
            // Rotor windings share a phase. A broadcast source can acquire a
            // carrier through a parameter edit that reuses this layout.
            if matches!(
                b.element,
                Element::AcShaft { .. } | Element::FieldAcShaft { .. }
            ) {
                if let Some(previous) = shaft_clocks.insert(b.clock_id(), i) {
                    shared_rotors.push((previous, i));
                } else {
                    clock_branches.push(i);
                }
            } else if b.element.source_clock().is_some()
                || matches!(b.element, Element::Broadcast(_))
            {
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
        for root in reference
            .map(|p| index[&p])
            .into_iter()
            .chain(0..nodes.len())
        {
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
                Element::Windings(_)
                | Element::Resistor { .. }
                | Element::Capacitor { .. }
                | Element::Inductor { .. } => {}
                _ => {
                    for port in b.ports() {
                        passive[component_of(port)] = false;
                    }
                }
            }
        }
        let passive_secondary_components = branches
            .iter()
            .filter_map(|b| {
                if !matches!(b.element, Element::Windings(_)) {
                    return None;
                }
                let secondary = component_of(b.additional_ports[0]);
                (secondary != component_of(b.positive) && passive[secondary])
                    .then_some((b.id, secondary))
            })
            .collect();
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
                if let Some(row) = row {
                    unknown_units[*row] = unit;
                }
            }
        }
        // The local sparsity pattern covers initialization constraints and derivatives that vanish
        // at the current parameters.
        use crate::solver::coefficients::{Cache, Key};
        struct Structure {
            assembly: std::sync::Arc<Vec<Vec<EquationRow>>>,
            ordering: crate::solver::sparse::Symbolic,
        }
        static STRUCTURES: Cache<Structure> = Cache::new();
        let mut key = Key::topology(branches, &mappings, node_count, size);
        key.bias(if passive::enabled() { 1. } else { 0. });
        let ordering = InitializationProfile::timer();
        let structure = if let Some(shared) = STRUCTURES.get(&key) {
            shared
        } else {
            let assembly = compile_assembly(branches, &mappings, &[]);
            let mut pattern = crate::solver::sparse::Matrix::new(size)?;
            let mut bytes = size * 256 + assembly.capacity() * size_of::<Vec<EquationRow>>();
            for device in &assembly {
                bytes += device.capacity() * size_of::<EquationRow>();
                for row in device {
                    bytes += row.derivatives.capacity() * size_of::<Derivative>();
                    for d in &row.derivatives {
                        pattern.add(row.global, d.column, 1.0)?;
                    }
                }
            }
            let mut symbolic = pattern.analyze()?;
            symbolic.plan_series(node_count, &mappings, branches);
            STRUCTURES.publish_sized(
                key,
                Structure {
                    assembly: assembly.into(),
                    ordering: symbolic,
                },
                bytes,
            )
        };
        let symbolic = structure.ordering.fresh();
        let assembly = structure.assembly.clone();
        if let (Some(started), Some(ordering)) = (started, ordering) {
            InitializationProfile::report_layout(started, ordering, size);
        }
        Ok(Self {
            clock_branches,
            shared_rotors,
            series: if reduce {
                series::SeriesPorts::compile(branches, &mappings, node_count, &unknown_units)?
            } else {
                None
            },
            winding_rows: Default::default(),
            region: crate::solver::transient::RegionPlan::compile(branches),
            game_observations: ObservationPlan::compile(branches),
            chokes: chokes::Chokes::compile(branches),
            fixed_stage: Default::default(),
            rectifier_stages: Default::default(),
            port_cache: Default::default(),
            stage_assembly: Default::default(),
            stage_pattern: Default::default(),
            passive_secondary_components,
            branch_indices: branches
                .iter()
                .enumerate()
                .map(|(i, b)| (b.id, i))
                .collect(),
            components: nodes.iter().copied().zip(components).collect(),
            rows: nodes.into_iter().zip(rows).collect(),
            voltage_template: Default::default(),
            voltage_slots: Default::default(),
            references,
            coordinates: Coordinates {
                symbolic,
                unknown_units,
                node_count,
                mappings,
                assembly,
                size,
                current_inputs: Vec::new(),
            },
        })
    }

    /// Interior stages already contain the solved voltage in every incident
    /// branch. Resolve the current subscription against this layout so a
    /// channel change never reuses an old terminal binding.
    pub(crate) fn stage_voltage(
        &self,
        point: &crate::solver::dc::DcOperatingPoint,
        port: &PortId,
    ) -> Option<f64> {
        let Some(row) = *self.rows.get(port)? else {
            return Some(0.0);
        };
        let slots = self.voltage_slots.get_or_init(|| {
            let mut slots = vec![None; self.node_count];
            for (branch, mapping) in self.mappings.iter().enumerate() {
                for (local, &coordinate) in mapping.iter().enumerate() {
                    if let Some(node) = coordinate
                        && node < self.node_count
                    {
                        slots[node] = Some((branch, local));
                    }
                }
            }
            slots
        });
        let (branch, local) = slots[row]?;
        Some(point.branches[branch].local_values[local])
    }

    /// Include both collocation stages and derivatives that are zero at the first Newton iterate.
    pub(crate) fn coupled_pattern(&self) -> &crate::solver::sparse::Symbolic {
        self.stage_pattern
            .get_or_init(|| self.symbolic.coupled_stages())
    }
}

impl Coordinates {
    // An eliminated field sensor uses local slot 4 to read another port's
    // current. Its former voltage equation no longer has a row.
    pub(crate) fn has_equation(&self, branch: usize, local: usize) -> bool {
        local != 4 || !self.current_inputs.get(branch).copied().unwrap_or(false)
    }

    pub(crate) fn stamp(
        &self,
        branch: usize,
        values: &[f64],
        matrix: &mut crate::solver::sparse::Matrix,
    ) -> Result<(), crate::solver::SolveError> {
        for row in &self.assembly[branch] {
            for d in &row.derivatives {
                let value = values[d.local];
                if value != 0.0 {
                    matrix.add_bound(row.global, d.column, d.slot, value)?;
                }
            }
        }
        Ok(())
    }

    pub fn local(&self, index: usize, x: &[f64]) -> Vec<f64> {
        self.local_values(index, x).collect()
    }

    pub(crate) fn local_values<'a>(
        &'a self,
        index: usize,
        x: &'a [f64],
    ) -> impl Iterator<Item = f64> + 'a {
        self.mappings[index]
            .iter()
            .map(move |row| row.map_or(0.0, |r| x[r]))
    }
}
