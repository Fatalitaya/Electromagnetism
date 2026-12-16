//! Eliminate the five passive trees of a six-pulse bridge by KCL. A DC load and
//! its optional parallel smoothing capacitor connect the roots of the two bus trees.
use super::*;
use crate::model::rectifier::Rectifier;
use std::collections::HashMap;

type Currents = [f64; 6];
const HIGH: usize = 3;
const LOW: usize = 4;

struct Edge {
    branch: usize,
    parent: usize,
    child: usize,
    sign: f64,
    flow: Currents,
    thermal_pairs: Vec<(usize, usize, f64)>,
}

struct Junction {
    diode: usize,
    capacitor: Option<usize>,
    orientation: f64,
    model: Rectifier,
    farads: f64,
}

pub(super) struct Binding {
    load: Option<BusLoad>,
    free_phases: Vec<PhaseMode>,
    shafts: [usize; 3],
    roots: [usize; 5],
    bus_readings: [(usize, usize); 2],
    neutral_reading: (usize, usize),
    terminals: Vec<[usize; 2]>,
    reference: usize,
    edges: Vec<Edge>,
    junctions: [Junction; 6],
    withdrawals: Vec<Currents>,
    coefficients: std::sync::Arc<Coefficients>,
}

struct PhaseMode {
    inductor: usize,
    direction: f64,
    phase: usize,
    radians_per_second: f64,
}

struct BusLoad {
    resistor: usize,
    sign: f64,
    siemens: f64,
    capacitor: Option<(usize, f64, f64)>, // branch, high-to-low orientation, farads
}

struct Coefficients {
    resistance: [Currents; 6],
    inductance: [Currents; 6],
    shaft_inductance: [f64; 3],
}

fn dot(a: &Currents, b: &Currents) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

// A loaded bridge transfers the idle phase ripple into the bus current.
// Keep a tighter limit for its RMS and returned work near commutation.
pub(super) fn flux_floor(henries: f64, peak_a: f64, accuracy: Accuracy, loaded: bool) -> f64 {
    let current_a = if loaded { 2.5e-10 } else { 1e-7 };
    let floor_wb = henries * current_a;
    if floor_wb * (peak_a + current_a * 0.5) <= accuracy.energy {
        floor_wb
    } else {
        0.0
    }
}

mod ripple;
#[cfg(not(feature = "window-observations"))]
pub(super) use ripple::Moments;
pub(super) use ripple::{Record, Ripple, SHORT_ANGLE, reconstruct};

impl TransientCircuit {
    /// Predict the embedded trapezoid defect of the idle bridge phase.
    /// The prediction only shortens a proposal. Actual stages still solve
    /// every circuit equation and run the ordinary acceptance checks.
    pub(crate) fn bridge_step_limit(
        &self,
        trial: &Trial,
        h: f64,
        proposed: f64,
        accuracy: Accuracy,
    ) -> f64 {
        if let Some(limit) = trial
            .end
            .integration_budget
            .magnetic
            .as_ref()
            .and_then(|m| m.limit())
        {
            return proposed.min(self.grid_step(limit));
        }
        let Some(binding) = self.plans.get().and_then(|p| p.bridge.as_ref()) else {
            return proposed;
        };
        if let Some(r) = self.bridge_ripple(&trial.end, h, true) {
            let angle = if r.clear {
                ripple::MAX_ANGLE
            } else {
                ripple::MAX_PHASE
            };
            return proposed.min(self.grid_step(h * angle / r.theta));
        }
        if binding.free_phases.is_empty()
            || !trial.game_stage
            || trial.error > 1.0
            || !self.accepted.sampler.channels.is_empty()
            || proposed <= accuracy.minimum_step
            || self.use_lobatto(h)
        {
            return proposed;
        }
        let old = &self.accepted.operating_point.branches;
        let new = &trial.end.operating_point.branches;
        for mode in &binding.free_phases {
            let i = mode.inductor;
            let omega = mode.radians_per_second;
            let t = omega * h;
            let u = omega * proposed;
            // Avoid recovering a slope from nearly identical samples or
            // extrapolating through an unresolved half-cycle.
            if !(0.01..=1.5).contains(&t) || !(0.01..=2.0).contains(&u) {
                continue;
            }
            // Keep away from either knee of the idle leg, and require
            // distinct conducting paths to the positive and negative buses.
            let p = mode.phase;
            let off = |j: &Junction| {
                [old[j.diode].voltage, new[j.diode].voltage]
                    .into_iter()
                    .all(|v| v <= -1.0 && v >= -j.model.knee_volts + 1.0)
            };
            let on = |j: &Junction| old[j.diode].voltage > 0.0 && new[j.diode].voltage > 0.0;
            let legs = &binding.junctions;
            let a = (p + 1) % 3;
            let b = (p + 2) % 3;
            if !off(&legs[p])
                || !off(&legs[p + 3])
                || !(on(&legs[a]) && on(&legs[b + 3]) || on(&legs[b]) && on(&legs[a + 3]))
            {
                continue;
            }
            let Element::Inductor { henries } = self.branches[i].element else {
                continue;
            };
            // R(i theta) for the two-stage Radau method. Recover the
            // quadrature component from the previous and current voltage.
            let response = |theta: f64| {
                let a = 1.0 - theta * theta / 6.0;
                let b = theta / 3.0;
                let norm = a * a + 4.0 * b * b;
                ((a - 2.0 * b * b) / norm, b * (a + 2.0) / norm)
            };
            let (c, s) = response(t);
            let v = new[i].voltage;
            let quadrature = (v * c - old[i].voltage * (c * c + s * s)) / s;
            let (c, s) = response(u);
            let end_v = v * c + quadrature * s;
            let change = (v * s + quadrature * (1.0 - c)) / omega;
            let flux = henries * new[i].current + change;
            let defect = (0.5 * proposed * (v + end_v) - change).abs();
            let peak_a = new[i].current.abs().max(flux.abs() / henries);
            let floor = flux_floor(henries, peak_a, accuracy, binding.loaded());
            let ratio = defect / (accuracy.flux.max(floor) + 0.01 * flux.abs());
            // Leave a margin for the slowly varying EMF and resistive
            // losses omitted from the predictor. Never increase the step.
            if ratio > 1.05 && ratio.is_finite() {
                return self
                    .grid_step(proposed * (0.9 / ratio.sqrt()).max(0.2))
                    .min(proposed);
            }
        }
        proposed
    }
}

impl Binding {
    pub(super) fn compile(c: &TransientCircuit) -> Option<Self> {
        Self::compile_trees(c, None)
    }

    pub(super) fn compile_loaded(c: &TransientCircuit) -> Option<Self> {
        // Winding pairs and meters use the general MNA port reduction. A single
        // explicit load is common in alternator bridges with thermal wire branches.
        let mut loads = c.branches.iter().enumerate().filter_map(|(i, b)| {
            if matches!(b.element, Element::Resistor { .. }) {
                Some(i)
            } else {
                None
            }
        });
        let load = loads.next()?;
        if loads.next().is_some() {
            return None;
        }
        [0, 1]
            .into_iter()
            .find_map(|positive| Self::compile_trees(c, Some((load, positive))))
    }

    pub(super) fn loaded(&self) -> bool {
        self.load.is_some()
    }

    fn compile_trees(c: &TransientCircuit, load: Option<(usize, usize)>) -> Option<Self> {
        let mut nodes = HashMap::new();
        let terminals: Vec<_> = c
            .branches
            .iter()
            .map(|b| {
                [b.positive, b.negative].map(|port| {
                    let next = nodes.len();
                    *nodes.entry(port).or_insert(next)
                })
            })
            .collect();
        let reference = *nodes.get(c.layout.references.first()?)?;
        let mut tree = vec![Vec::new(); nodes.len()];
        let mut shafts = Vec::new();
        let mut diodes = Vec::new();
        let mut caps = HashMap::new();
        for (i, b) in c.branches.iter().enumerate() {
            if load.is_some_and(|(index, _)| index == i) {
                continue;
            }
            let [a, z] = terminals[i];
            match b.element {
                Element::AcShaft { .. } => shafts.push(i),
                Element::Rectifier(m) => diodes.push((i, m)),
                Element::Capacitor { farads } => {
                    if caps.insert((a.min(z), a.max(z)), (i, farads)).is_some() {
                        return None;
                    }
                }
                Element::Inductor { .. }
                | Element::ThermalResistor(_)
                | Element::Resistor { .. } => {
                    tree[a].push((z, i, 1.0));
                    tree[z].push((a, i, -1.0));
                }
                _ => return None,
            }
        }
        let shafts: [usize; 3] = shafts.try_into().ok()?;
        let neutral = terminals[shafts[0]][1];
        if diodes.len() != 6
            || !tree[neutral].is_empty()
            || shafts.iter().any(|&i| {
                terminals[i][1] != neutral
                    || c.branches[i].clock_id() != c.branches[shafts[0]].clock_id()
            })
        {
            return None;
        }
        let mut roots = [0; 5];
        let mut group = vec![usize::MAX; nodes.len()];
        let mut edges = Vec::new();
        for g in 0..5 {
            let root = if g < 3 {
                terminals[shafts[g]][0]
            } else if let Some((i, positive)) = load {
                terminals[i][if g == HIGH { positive } else { 1 - positive }]
            } else {
                let phase_end = usize::from(g == LOW);
                diodes
                    .iter()
                    .map(|(i, _)| terminals[*i])
                    .find(|p| group[p[phase_end]] == 0)?[1 - phase_end]
            };
            if root == neutral || group[root] != usize::MAX {
                return None;
            }
            roots[g] = root;
            group[root] = g;
            let mut stack = vec![(root, usize::MAX)];
            while let Some((parent, incoming)) = stack.pop() {
                for &(child, i, sign) in &tree[parent] {
                    if i == incoming {
                        continue;
                    }
                    if group[child] != usize::MAX {
                        return None;
                    }
                    group[child] = g;
                    edges.push(Edge {
                        branch: i,
                        parent,
                        child,
                        sign,
                        flow: [0.0; 6],
                        thermal_pairs: Vec::new(),
                    });
                    stack.push((child, i));
                }
            }
        }
        if group
            .iter()
            .enumerate()
            .any(|(i, g)| i != neutral && *g >= 5)
        {
            return None;
        }
        let mut ordered: [Option<Junction>; 6] = Default::default();
        let mut withdrawals = vec![[0.0; 6]; nodes.len()];
        for (diode, model) in diodes {
            let [a, z] = terminals[diode];
            let slot = match (group[a], group[z]) {
                (phase @ 0..=2, HIGH) => phase,
                (LOW, phase @ 0..=2) => 3 + phase,
                _ => return None,
            };
            let (capacitor, farads) = caps
                .remove(&(a.min(z), a.max(z)))
                .map_or((None, 0.0), |(i, c)| (Some(i), c));
            let orientation = if capacitor.is_some_and(|i| terminals[i][0] == a) {
                1.0
            } else {
                -1.0
            };
            ordered[slot] = Some(Junction {
                diode,
                capacitor,
                orientation,
                model,
                farads,
            });
            withdrawals[a][slot] = 1.0;
            withdrawals[z][slot] = -1.0;
        }
        let load = if let Some((resistor, positive)) = load {
            let Element::Resistor { ohms } = c.branches[resistor].element else {
                return None;
            };
            let a = roots[HIGH];
            let z = roots[LOW];
            let capacitor = caps
                .remove(&(a.min(z), a.max(z)))
                .map(|(i, farads)| (i, if terminals[i][0] == a { 1.0 } else { -1.0 }, farads));
            Some(BusLoad {
                resistor,
                sign: if positive == 0 { 1.0 } else { -1.0 },
                siemens: ohms.recip(),
                capacitor,
            })
        } else {
            None
        };
        if !caps.is_empty() {
            return None;
        }
        let junctions: [Junction; 6] = ordered
            .into_iter()
            .collect::<Option<Vec<_>>>()?
            .try_into()
            .ok()?;
        for edge in edges.iter_mut().rev() {
            for j in 0..6 {
                let subtree = withdrawals[edge.child][j];
                withdrawals[edge.parent][j] += subtree;
                edge.flow[j] = edge.sign * subtree;
            }
            if matches!(c.branches[edge.branch].element, Element::ThermalResistor(_)) {
                for (j, &a) in edge.flow.iter().enumerate().filter(|(_, a)| **a != 0.0) {
                    for (k, &b) in edge.flow.iter().enumerate().filter(|(_, b)| **b != 0.0) {
                        edge.thermal_pairs.push((j, k, a * b));
                    }
                }
            }
        }
        let reading = |node| {
            let i = terminals.iter().position(|pair| pair.contains(&node))?;
            Some((i, usize::from(terminals[i][1] == node)))
        };
        let bus_readings = [reading(roots[HIGH])?, reading(roots[LOW])?];
        let neutral_reading = reading(neutral)?;
        use crate::solver::coefficients::{Cache, Key};
        static CACHE: Cache<Coefficients> = Cache::new();
        let key = Key::new(&c.branches, &c.layout);
        let coefficients = if let Some(hit) = CACHE.get(&key) {
            hit
        } else {
            let mut fixed = Coefficients {
                resistance: [[0.0; 6]; 6],
                inductance: [[0.0; 6]; 6],
                shaft_inductance: [0.0; 3],
            };
            for edge in &edges {
                let (matrix, value) = match c.branches[edge.branch].element {
                    Element::Inductor { henries } => {
                        for p in 0..3 {
                            let flow = withdrawals[roots[p]];
                            if edge.flow == flow || edge.flow == flow.map(|a| -a) {
                                fixed.shaft_inductance[p] += henries;
                            }
                        }
                        (&mut fixed.inductance, henries)
                    }
                    Element::Resistor { ohms } => (&mut fixed.resistance, ohms),
                    Element::ThermalResistor(m) => (&mut fixed.resistance, m.ambient_ohms),
                    _ => return None,
                };
                for j in 0..6 {
                    for k in 0..6 {
                        matrix[j][k] += edge.flow[j] * value * edge.flow[k];
                    }
                }
            }
            CACHE.publish(key, fixed)
        };
        // With both rectifiers off, junction capacitances are in parallel
        // for the phase swing. The two conducting windings form the return.
        let mut free_phases = Vec::new();
        if load.is_some()
            && junctions.iter().all(|j| j.farads > 0.0)
            && coefficients.shaft_inductance.iter().all(|&l| l > 0.0)
        {
            for p in 0..3 {
                let flow = withdrawals[roots[p]];
                let ls = coefficients.shaft_inductance;
                let l = ls[p] + (ls[(p + 1) % 3].recip() + ls[(p + 2) % 3].recip()).recip();
                let cap = junctions[p].farads + junctions[p + 3].farads;
                for edge in &edges {
                    if (edge.flow == flow || edge.flow == flow.map(|a| -a))
                        && matches!(c.branches[edge.branch].element,Element::Inductor{henries} if henries == ls[p])
                    {
                        free_phases.push(PhaseMode {
                            inductor: edge.branch,
                            direction: edge.flow[p],
                            phase: p,
                            radians_per_second: (l * cap).sqrt().recip(),
                        });
                    }
                }
            }
        }
        Some(Self {
            free_phases,
            load,
            shafts,
            roots,
            bus_readings,
            neutral_reading,
            terminals,
            reference,
            edges,
            junctions,
            withdrawals,
            coefficients,
        })
    }

    // A prescribed speed jump changes emf instantly while junction charge and winding
    // flux are continuous. Resolve the initial LC excursion before comparing endpoints.
    pub(super) fn initial_step_limit(&self, c: &TransientCircuit) -> f64 {
        let mut seconds = f64::INFINITY;
        for (phase, &i) in self.shafts.iter().enumerate() {
            let b = &c.branches[i];
            let emf = b
                .element
                .source_voltage(c.accepted.source_phases[&b.clock_id()])
                .unwrap();
            let old = c.accepted.operating_point.branches[i].voltage;
            if (emf - old).abs() > 0.01 + 0.01 * emf.abs() {
                let l = self.coefficients.shaft_inductance[phase];
                let capacitance = self.junctions[phase]
                    .farads
                    .min(self.junctions[3 + phase].farads);
                if l > 0.0 && capacitance > 0.0 {
                    seconds = seconds.min(0.25 * l.sqrt() * capacitance.sqrt());
                }
            }
        }
        seconds
    }

    pub(super) async fn stages(
        &self,
        c: &TransientCircuit,
        old: &AcceptedState,
        end: f64,
        phases: &[Phases; 2],
    ) -> Option<[dc::DcOperatingPoint; 2]> {
        let mut iterations = 0;
        let result = self
            .solve_stages(c, old, end, phases, &mut iterations)
            .await;
        crate::solver::replay_profile::bridge_solve(iterations, result.is_none());
        result
    }

    pub(super) fn below_trip_energy(
        &self,
        c: &TransientCircuit,
        old: &AcceptedState,
        h: f64,
    ) -> bool {
        let points = &old.operating_point.branches;
        // If W is the electrical energy, |i_phase| <= sqrt(2 W / L_phase).
        // Integrate the resulting bound on d(sqrt(W))/dt. All initial storage and
        // all additional source work could heat a single body between observations.
        let stored: f64 = c
            .branches
            .iter()
            .zip(points)
            .filter(|(b, _)| {
                matches!(
                    b.element,
                    Element::Inductor { .. } | Element::Capacitor { .. }
                )
            })
            .map(|(_, p)| p.stored_joules)
            .sum();
        let mut bound = stored.sqrt();
        for (p, &i) in self.shafts.iter().enumerate() {
            let Element::AcShaft { k, omega, .. } = c.branches[i].element else {
                return false;
            };
            let henries = self.coefficients.shaft_inductance[p];
            if henries <= 0.0 {
                return false;
            }
            bound += h * (k * omega).abs() / (2.0 * henries).sqrt();
        }
        if c.branches.iter().zip(points).any(|(b, p)| {
            b.element.thermal_node().is_some_and(|(m, row)| {
                m.trip_kelvin.is_some_and(|trip| {
                    bound * bound
                        >= (trip - m.ambient_kelvin - p.local_values[row])
                            * m.heat_capacity_joules_per_kelvin
                })
            })
        }) {
            return false;
        }

        true
    }

    async fn solve_stages(
        &self,
        c: &TransientCircuit,
        old: &AcceptedState,
        end: f64,
        phases: &[Phases; 2],
        iterations: &mut u64,
    ) -> Option<[dc::DcOperatingPoint; 2]> {
        let h = end - old.time_seconds;
        let points = &old.operating_point.branches;
        if !self.below_trip_energy(c, old, h) {
            return None;
        }
        let weights = radau::INVERSE.map(|row| row.map(|w| w / h));
        let mut nodes = vec![[0.0; 2]; self.withdrawals.len()];
        let mut currents = vec![[0.0; 2]; points.len()];
        let mut temperatures = vec![[0.0; 2]; points.len()];
        for (phase, &i) in self.shafts.iter().enumerate() {
            let b = &c.branches[i];
            for s in 0..2 {
                nodes[self.roots[phase]][s] = b.element.source_voltage(phases[s][&b.clock_id()])?;
            }
        }
        let voltage = |(i, terminal): (usize, usize)| points[i].local_values[terminal];
        let mut x = [0.0; 16];
        for s in 0..2 {
            for (j, b) in self.junctions.iter().enumerate() {
                x[8 * s + j] = points[b.diode].voltage;
            }
            for (bus, &reading) in self.bus_readings.iter().enumerate() {
                x[8 * s + 6 + bus] = voltage(reading) - voltage(self.neutral_reading);
            }
        }
        // d(junction drop at s)/d(total junction current at u), excluding thermal feedback.
        let mut fixed = [[[[0.0; 6]; 6]; 2]; 2];
        for s in 0..2 {
            for u in 0..2 {
                for j in 0..6 {
                    for k in 0..6 {
                        fixed[s][u][j][k] = weights[s][u] * self.coefficients.inductance[j][k];
                        if s == u {
                            fixed[s][u][j][k] += self.coefficients.resistance[j][k];
                        }
                    }
                }
            }
        }
        crate::solver::progress::newton_trial();
        let mut previous = None;
        let mut factors = crate::solver::linear::PortSystem::new(16);
        let mut factored = None;
        for _ in 0..48 {
            *iterations += 1;
            crate::solver::cooperative::checkpoint().await;
            let _iteration = crate::solver::progress::newton_iteration();
            let mut total = [[0.0; 6]; 2];
            let mut slope = [[[0.0; 6]; 2]; 2];
            let mut impedance = fixed;
            for (j, b) in self.junctions.iter().enumerate() {
                let initial = b
                    .capacitor
                    .map_or(0.0, |i| b.orientation * points[i].voltage);
                let mut power = [0.0; 2];
                for s in 0..2 {
                    let v = x[8 * s + j];
                    if v <= -0.98 * b.model.knee_volts {
                        return None;
                    }
                    let (amps, gain) = b.model.characteristic(v);
                    let mut displacement = 0.0;
                    for u in 0..2 {
                        let conductance = weights[s][u] * b.farads;
                        displacement += conductance * (x[8 * u + j] - initial);
                        slope[s][u][j] = conductance;
                    }
                    slope[s][s][j] += gain;
                    total[s][j] = amps + displacement;
                    currents[b.diode][s] = amps;
                    if let Some(i) = b.capacitor {
                        currents[i][s] = b.orientation * displacement;
                    }
                    power[s] = v * amps;
                    nodes[self.roots[HIGH]][s] = x[8 * s + 6];
                    nodes[self.roots[LOW]][s] = x[8 * s + 7];
                }
                let m = b.model.thermal();
                temperatures[b.diode] = heat_stages(
                    h,
                    points[b.diode].local_values[3],
                    m.heat_capacity_joules_per_kelvin,
                    [m.conductance_watts_per_kelvin; 2],
                    power,
                )?
                .0;
            }
            for edge in &self.edges {
                let i = edge.branch;
                let amps = total.map(|stage| dot(&edge.flow, &stage));
                currents[i] = amps;
                let drop = match c.branches[i].element {
                    Element::Inductor { henries } => weights.map(|row| {
                        henries
                            * (row[0] * (amps[0] - points[i].current)
                                + row[1] * (amps[1] - points[i].current))
                    }),
                    Element::Resistor { ohms } => amps.map(|i| i * ohms),
                    Element::ThermalResistor(m) => {
                        let dr = m.ambient_ohms * m.coefficient_per_kelvin;
                        let (temp, response) = heat_stages(
                            h,
                            points[i].local_values[3],
                            m.heat_capacity_joules_per_kelvin,
                            amps.map(|i| m.conductance_watts_per_kelvin - dr * i * i),
                            amps.map(|i| m.ambient_ohms * i * i),
                        )?;
                        temperatures[i] = temp;
                        let resistance = temp.map(|t| m.ambient_ohms + dr * t);
                        if resistance.iter().any(|r| *r <= 0.0) {
                            return None;
                        }
                        for s in 0..2 {
                            for u in 0..2 {
                                let feedback = dr
                                    * (if s == u { temp[s] } else { 0.0 }
                                        + amps[s] * response[s][u] * 2.0 * amps[u] * resistance[u]);
                                if feedback == 0.0 {
                                    continue;
                                }
                                for &(j, k, product) in &edge.thermal_pairs {
                                    impedance[s][u][j][k] += product * feedback;
                                }
                            }
                        }
                        std::array::from_fn(|s| amps[s] * resistance[s])
                    }
                    _ => return None,
                };
                for s in 0..2 {
                    nodes[edge.child][s] = nodes[edge.parent][s] - edge.sign * drop[s];
                }
            }
            let mut residual = [0.0; 16];
            let mut jac = [0.0; 256];
            for s in 0..2 {
                for (j, b) in self.junctions.iter().enumerate() {
                    let [a, z] = self.terminals[b.diode];
                    let row = 8 * s + j;
                    let bus = 8 * s + 6 + j / 3;
                    residual[row] = x[row] - (nodes[a][s] - nodes[z][s]);
                    residual[bus] += total[s][j];
                    for u in 0..2 {
                        for k in 0..6 {
                            jac[row * 16 + 8 * u + k] = impedance[s][0][j][k] * slope[0][u][k]
                                + impedance[s][1][j][k] * slope[1][u][k];
                        }
                        jac[bus * 16 + 8 * u + j] = slope[s][u][j];
                    }
                    jac[row * 16 + row] += 1.0;
                    jac[row * 16 + bus] = if j < 3 { 1.0 } else { -1.0 };
                }
                if let Some(load) = &self.load {
                    let bus_volts = |u: usize| x[8 * u + 6] - x[8 * u + 7];
                    let conductive = load.siemens * bus_volts(s);
                    currents[load.resistor][s] = load.sign * conductive;
                    let mut amps = conductive;
                    if let Some((i, sign, farads)) = load.capacitor {
                        let initial = sign * points[i].voltage;
                        let displacement: f64 = (0..2)
                            .map(|u| weights[s][u] * farads * (bus_volts(u) - initial))
                            .sum();
                        currents[i][s] = sign * displacement;
                        amps += displacement;
                    }
                    for row in [8 * s + 6, 8 * s + 7] {
                        // Each oriented diode group supplies the same DC load current.
                        residual[row] -= amps;
                        for u in 0..2 {
                            let gain = if s == u { load.siemens } else { 0.0 }
                                + load.capacitor.map_or(0.0, |(_, _, c)| weights[s][u] * c);
                            jac[row * 16 + 8 * u + 6] -= gain;
                            jac[row * 16 + 8 * u + 7] += gain;
                        }
                    }
                }
            }
            let mut rhs = residual.map(|r| -r);
            // Include thermal feedback and step size in the equality check.
            let dx = if factored.as_ref() == Some(&jac) {
                factors.solve(&rhs)
            } else {
                factored = Some(jac);
                factors.refactor(&mut rhs, |matrix, _| matrix.copy_from_slice(&jac))
            }
            .ok()?;
            let balanced = residual
                .iter()
                .enumerate()
                .all(|(i, r)| r.abs() <= if i % 8 < 6 { 1e-10 } else { 1e-12 });
            if (balanced || self.loaded())
                && dx
                    .iter()
                    .zip(x)
                    .all(|(d, v)| d.abs() <= 1e-9 * (1.0 + v.abs()))
            {
                let mut stage_values = [vec![0.0; c.layout.size], vec![0.0; c.layout.size]];
                for (s, values) in stage_values.iter_mut().enumerate() {
                    for (p, &i) in self.shafts.iter().enumerate() {
                        currents[i][s] = -dot(&self.withdrawals[self.roots[p]], &total[s]);
                    }
                    for (i, map) in c.layout.mappings.iter().enumerate() {
                        for (j, &node) in self.terminals[i].iter().enumerate() {
                            if let Some(row) = map[j] {
                                values[row] = nodes[node][s] - nodes[self.reference][s];
                            }
                        }
                        values[map[2]?] = currents[i][s];
                        if let Some((m, row)) = c.branches[i].element.thermal_node() {
                            let temp = temperatures[i][s];
                            let voltage =
                                nodes[self.terminals[i][0]][s] - nodes[self.terminals[i][1]][s];
                            if !temp.is_finite()
                                || c.branches[i]
                                    .element
                                    .surge_margin(voltage, currents[i][s])
                                    .is_some_and(|margin| margin >= 0.0)
                                || m.trip_kelvin.is_some_and(|trip| {
                                    m.ambient_kelvin + temp.max(points[i].local_values[row])
                                        >= trip - 0.1
                                })
                            {
                                return None;
                            }
                            values[map[row]?] = temp;
                        }
                    }
                }
                drop(_iteration);
                let times = [old.time_seconds + h / 3.0, end];
                if !balanced
                    || !c
                        .verify_stage_residual(
                            old,
                            [&stage_values[0], &stage_values[1]],
                            times,
                            phases,
                            h,
                            1.0,
                        )
                        .await
                        .ok()?
                {
                    // Reconstructing high-gain junctions from node voltages can lose
                    // digits. Correct the recovered points against the original MNA.
                    return c
                        .polish_bridge_stages(old, h, times, phases, &stage_values)
                        .await;
                }
                return Some([
                    dc::point(&c.branches, times[0], &c.layout, &stage_values[0])
                        .await
                        .ok()?,
                    dc::point(&c.branches, end, &c.layout, &stage_values[1])
                        .await
                        .ok()?,
                ]);
            }
            let mut scale = 1.0_f64;
            for i in (0..16).filter(|i| i % 8 < 6 && dx[*i] > 0.25) {
                scale = scale.min((0.25 - x[i]).max(0.25) / dx[i]);
            }
            let current = x;
            crate::solver::replay_profile::newton_damping(scale);
            for (v, d) in x.iter_mut().zip(dx) {
                *v += scale * d;
            }
            // Repeating the same representable point with the same device equations
            // reproduces the same correction. Stop fixed points and two-step cycles.
            {
                if x == current || previous == Some(x) {
                    return None;
                }
                previous = Some(current);
            }
        }
        None
    }
}

// Eliminate both thermal stage increments. The inverse also gives dT/dP for
// differentiating the winding resistance in the electrical Newton matrix.
fn heat_stages(
    h: f64,
    initial: f64,
    capacity: f64,
    loss: [f64; 2],
    power: [f64; 2],
) -> Option<([f64; 2], [[f64; 2]; 2])> {
    let scale = h / capacity;
    let a = radau::INVERSE[0][0] + scale * loss[0];
    let b = radau::INVERSE[0][1];
    let c = radau::INVERSE[1][0];
    let d = radau::INVERSE[1][1] + scale * loss[1];
    let det = a * d - b * c;
    if !det.is_finite() || det <= 0.0 {
        return None;
    }
    let response = [[d, -b], [-c, a]].map(|r| r.map(|v| v * scale / det));
    let rhs: [f64; 2] = std::array::from_fn(|s| power[s] - loss[s] * initial);
    Some((
        response.map(|r| initial + r[0] * rhs[0] + r[1] * rhs[1]),
        response,
    ))
}
