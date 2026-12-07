use super::*;
use crate::model::broadcast::{Role, Station};

#[derive(Default)]
pub(crate) struct Routes {
    pub(super) carrier: std::sync::OnceLock<Option<f64>>,
    response: std::sync::OnceLock<Response>,
    receivers: Vec<(usize, Vec<(usize, f64)>)>,
}

fn distance_squared(a: [f64; 3], b: [f64; 3]) -> f64 {
    a.into_iter().zip(b).map(|(x, y)| (x - y).powi(2)).sum()
}

impl Routes {
    /// Electrical edits may reorder branches. Rebind cached paths by branch identity
    /// when the spatial graph and station roles are unchanged.
    pub(super) fn rebind(&self, previous: &[DcBranch], next: &[DcBranch]) -> Option<Self> {
        let stations = |branches: &[DcBranch]| {
            branches
                .iter()
                .enumerate()
                .filter_map(|(i, b)| {
                    if let Element::Broadcast(s) = &b.element {
                        Some((b.id, (i, s.position, std::mem::discriminant(&s.role))))
                    } else {
                        None
                    }
                })
                .collect::<std::collections::HashMap<_, _>>()
        };
        let old = stations(previous);
        let new = stations(next);
        if old.len() != new.len()
            || old
                .iter()
                .any(|(id, (_, p, r))| new.get(id).is_none_or(|(_, q, s)| p != q || r != s))
        {
            return None;
        }
        let index = |i: usize| new[&previous[i].id].0;
        Some(Self {
            carrier: Default::default(),
            response: Default::default(),
            receivers: self
                .receivers
                .iter()
                .map(|(rx, paths)| {
                    (
                        index(*rx),
                        paths.iter().map(|&(tx, gain)| (index(tx), gain)).collect(),
                    )
                })
                .collect(),
        })
    }

    pub(super) fn compile(branches: &[DcBranch]) -> Self {
        let mut antennas = Vec::new();
        let mut radios = Vec::new();
        for (i, b) in branches.iter().enumerate() {
            if let Element::Broadcast(ref s) = b.element {
                if matches!(s.role, Role::Antenna { .. }) {
                    antennas.push((b.positive.device.instance, s.position));
                } else {
                    radios.push((i, s));
                }
            }
        }
        if radios.is_empty() {
            return Self::default();
        }
        antennas.sort_by_key(|a| a.0.0.map(|word| word as i64));
        let nearest = |s: &Station| {
            antennas
                .iter()
                .enumerate()
                .map(|(j, a)| (j, distance_squared(s.position, a.1)))
                .filter(|(_, d)| *d <= 16.0)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(j, _)| j)
        };
        let mut links = vec![Vec::new(); antennas.len()];
        for (i, a) in antennas.iter().enumerate() {
            for (j, b) in antennas[..i].iter().enumerate() {
                let d2 = distance_squared(a.1, b.1);
                if d2 <= 256.0 * 256.0 {
                    let gain = (1.0 + d2 / (64.0 * 64.0)).sqrt().recip();
                    links[i].push((j, gain));
                    links[j].push((i, gain));
                }
            }
        }
        let mut targets: Vec<_> = radios
            .iter()
            .filter(|(_, s)| matches!(s.role, Role::Receiver { .. }))
            .map(|(i, s)| (*i, nearest(s), Vec::new()))
            .collect();
        for (source, station) in radios {
            if !matches!(station.role, Role::Transmitter { .. }) {
                continue;
            }
            let Some(start) = nearest(station) else {
                continue;
            };
            let mut gains = vec![0.0; antennas.len()];
            gains[start] = 1.0;
            // Positive IEEE doubles sort in the same order as their bits.
            let mut queue = std::collections::BinaryHeap::from([(1.0_f64.to_bits(), start)]);
            while let Some((bits, i)) = queue.pop() {
                let gain = f64::from_bits(bits);
                if gain < gains[i] {
                    continue;
                }
                for &(j, hop) in &links[i] {
                    let next = gain * hop;
                    if next > gains[j] {
                        gains[j] = next;
                        queue.push((next.to_bits(), j));
                    }
                }
            }
            for (_, end, paths) in &mut targets {
                if let Some(j) = *end
                    && gains[j] > 0.0
                {
                    paths.push((source, gains[j]));
                }
            }
        }
        Self {
            carrier: Default::default(),
            response: Default::default(),
            receivers: targets
                .into_iter()
                .map(|(i, _, paths)| (i, paths))
                .collect(),
        }
    }

    pub(super) fn coupled_receivers(&self) -> impl Iterator<Item=(usize,usize)> + '_ {
        self.receivers.iter().flat_map(|(rx,paths)|paths.iter().map(move |(tx,_)|(*tx,*rx)))
    }

    pub(super) fn drives(
        &self,
        branches: &[DcBranch],
        state: &AcceptedState,
        phases: &Phases,
        phase_seconds: f64,
    ) -> Vec<f64> {
        let mut drives = vec![0.0; branches.len()];
        for (rx, paths) in &self.receivers {
            let local_phase = phases[&branches[*rx].id];
            for &(tx, gain) in paths {
                let Element::Broadcast(Station {
                    role: Role::Transmitter { audio, .. },
                    ..
                }) = &branches[tx].element
                else {
                    unreachable!()
                };
                let supply = state.operating_point.branches[tx].voltage;
                let mut angle = phases[&branches[tx].id] - local_phase;
                if phase_seconds != 0.0 {
                    let tx_hz = branches[tx].element.source_clock().unwrap().0;
                    let rx_hz = branches[*rx].element.source_clock().unwrap().0;
                    angle += std::f64::consts::TAU * (tx_hz - rx_hz) * phase_seconds;
                }
                let beat = angle.cos();
                drives[*rx] += 0.5
                    * gain
                    * supply
                    * (1.0 + audio.voltage(state.time_seconds).clamp(-1.0, 1.0))
                    * beat;
            }
        }
        drives
    }
}

// Superposition on the fixed sample clock. Each column maps a unit source or
// capacitor history voltage into node voltages and branch currents. Source
// samples and copper temperatures remain private to the candidate.
const STEP: f64 = 1.0 / 16000.0;

struct Response {
    columns: Vec<(usize, Vec<(usize, f64)>)>,
}

impl Response {
    fn compile(c: &TransientCircuit, step: f64) -> Result<Self, Diagnostic> {
        use crate::solver::sparse::Matrix;
        let mut matrix = Matrix::new(c.layout.size)?;
        let mut drivers = Vec::new();
        for (i, b) in c.branches.iter().enumerate() {
            let rows = &c.layout.mappings[i];
            let evaluation = b.element.evaluate(&vec![0.0; rows.len()], 0.0)?;
            for (lr, row) in rows.iter().enumerate() {
                for (lc, col) in rows.iter().enumerate() {
                    if let (Some(r), Some(k)) = (row, col) {
                        let j = lr * rows.len() + lc;
                        let value =
                            evaluation.residual_jacobian[j] + evaluation.charge_jacobian[j] / step;
                        if value != 0.0 {
                            matrix.add(*r, *k, value)?;
                        }
                    }
                }
            }
            if matches!(
                b.element,
                Element::Audio(_)
                    | Element::SineVoltageSource { .. }
                    | Element::DcVoltageSource { .. }
                    | Element::Capacitor { .. }
            ) || matches!(&b.element,Element::Broadcast(s) if matches!(s.role,Role::Receiver {..}))
            {
                drivers.push((i, rows[2].unwrap()));
            }
        }
        let symbolic = matrix.analyze()?;
        let mut columns = Vec::new();
        for (index, row) in drivers {
            let mut rhs = vec![0.0; c.layout.size];
            rhs[row] = 1.0;
            let solution = matrix.solve_symbolic(&rhs, &symbolic)?;
            columns.push((
                index,
                solution
                    .into_iter()
                    .enumerate()
                    .filter(|(_, v)| *v != 0.0)
                    .collect(),
            ));
        }
        Ok(Self { columns })
    }
}

impl TransientCircuit {
    fn audio_grid(&self) -> (bool, f64) {
        let t = self.accepted.time_seconds;
        let nearest = (t / STEP).round();
        let aligned = (t - nearest * STEP).abs() <= 4.0 * f64::EPSILON * t.abs().max(1.0);
        let previous = if aligned { nearest } else { (t / STEP).floor() };
        (aligned, (previous + 1.0) * STEP)
    }

    pub(crate) fn next_audio_boundary(&self) -> f64 {
        self.audio_grid().1
    }

    // A nonlinear load can require several electrical stages within an audio sample.
    // Every trial starting inside that sample sees the same held receiver voltage.
    pub(super) fn held_radio_drives(&self) -> Vec<f64> {
        let routes = self
            .broadcast
            .get_or_init(|| Routes::compile(&self.branches));
        if self.audio_grid().0 {
            return routes.drives(
                &self.branches,
                &self.accepted,
                &self.accepted.source_phases,
                STEP,
            );
        }
        let mut held = vec![0.0; self.branches.len()];
        for &(i, _) in &routes.receivers {
            held[i] = self.accepted.operating_point.branches[i].voltage;
        }
        held
    }

    pub(crate) fn sampled_broadcast(&self) -> bool {
        (self.has_radio()
            || matches!(&self.branches[..], [b] if matches!(b.element,Element::Audio(_))))
            && self.layout.size <= 256
            && self
                .branches
                .iter()
                .enumerate()
                .all(|(i, b)| match b.element {
                    Element::Broadcast(_)
                    | Element::Audio(_)
                    | Element::Capacitor { .. }
                    | Element::DcVoltageSource { .. }
                    | Element::Resistor { .. } => true,
                    Element::SineVoltageSource { hertz, .. } => hertz.abs() <= 2000.0,
                    Element::ThermalResistor(m) => m.coefficient_per_kelvin == 0.0,
                    Element::TappedWire(wire) => wire.thermal.coefficient_per_kelvin == 0.0,
                    Element::Arc(gap) => {
                        let point = &self.accepted.operating_point.branches[i];
                        gap.closed
                            || gap.ignition_criterion(point.voltage, point.local_values[3]) <= 0.9
                    }
                    _ => false,
                })
    }

    pub(super) async fn broadcast_window(
        &self,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Trial, super::super::SolveError> {
        let routes = self
            .broadcast
            .get_or_init(|| Routes::compile(&self.branches));
        if routes.response.get().is_none() {
            let _ = routes.response.set(Response::compile(self, STEP)?);
        }
        let regular = routes.response.get().unwrap();
        let mut state = self.accepted.clone();
        let mut point = state.operating_point.clone();
        let mut values = vec![0.0; self.layout.size];
        let start = state.time_seconds;
        let mut index = 1_u64;
        while state.time_seconds < end {
            super::super::cooperative::checkpoint().await;
            state.sampler.align_boundary(end);
            let grid = start + index as f64 * STEP;
            let mut next = end.min(grid).min(state.sampler.next_time());
            // Merge the independently rounded sampler and interval clocks.
            let tolerance = 8.0 * f64::EPSILON * next.abs().max(1.0);
            if (next - state.sampler.next_time()).abs() <= tolerance {
                next = state.sampler.next_time().min(end);
            }
            if (next - end).abs() <= tolerance && end <= state.sampler.next_time() {
                next = end;
            }
            if next + tolerance >= grid {
                index += 1;
            }
            let h = next - state.time_seconds;
            if h <= 0.0 {
                return Err(rejected("Broadcast clock cannot advance").into());
            }
            let sample = state.sampler.sample_at_end(state.time_seconds, next)?;
            let partial;
            let regular_step = (h - STEP).abs() <= tolerance;
            let stamp_seconds = if regular_step { STEP } else { h };
            let response = if regular_step {
                regular
            } else {
                partial = Response::compile(self, h)?;
                &partial
            };
            for b in self.branches.iter() {
                if let Some((hz, _)) = b.element.source_clock() {
                    let phase = state.source_phases.get_mut(&b.clock_id()).unwrap();
                    *phase = (*phase + std::f64::consts::TAU * (hz * h).fract())
                        .rem_euclid(std::f64::consts::TAU);
                }
            }
            let drives = routes.drives(&self.branches, &state, &state.source_phases, 0.0);
            values.fill(0.0);
            for (i, column) in &response.columns {
                let b = &self.branches[*i];
                let v = match &b.element {
                    Element::Audio(a) => a.voltage(next),
                    Element::SineVoltageSource { .. } => b
                        .element
                        .source_voltage(state.source_phases[&b.id])
                        .unwrap(),
                    Element::DcVoltageSource { volts } => *volts,
                    Element::Capacitor { farads } => {
                        -farads * state.operating_point.branches[*i].voltage / stamp_seconds
                    }
                    Element::Broadcast(_) => drives[*i],
                    _ => unreachable!(),
                };
                for &(j, coefficient) in column {
                    values[j] += v * coefficient;
                }
            }
            // The gap's cold leakage is exactly linear until ignition. Check the
            // proposed voltage and implicit temperature before accepting that stamp.
            for (i, b) in self.branches.iter().enumerate() {
                if let Element::Arc(gap) = b.element
                    && !gap.closed
                {
                    let rows = &self.layout.mappings[i];
                    let volts =
                        rows[0].map_or(0.0, |r| values[r]) - rows[1].map_or(0.0, |r| values[r]);
                    let old = state.operating_point.branches[i].local_values[3];
                    let rise = (gap.capacity * old + h * gap.leakage_siemens * volts * volts)
                        / (gap.capacity + h * gap.cooling);
                    if gap.ignition_criterion(volts, rise) > 0.9 {
                        if state.time_seconds > start {
                            state.source_phases = self
                                .phases_after(&self.accepted, state.time_seconds - start)
                                .await?;
                            return Ok(Trial::single(state, 0.0));
                        }
                        return self
                            .trial_seed(None)
                            .refine_local(next, accuracy, false,false)
                            .await;
                    }
                }
            }
            for (port, v) in &mut point.voltages {
                *v = self.layout.rows[port].map_or(0.0, |j| values[j]);
            }
            point.power_balance_watts = 0.0;
            state.energy.stored_joules = 0.0;
            let mut crossing = false;
            for (i, p) in point.branches.iter_mut().enumerate() {
                let b = &self.branches[i];
                let old = &state.operating_point.branches[i];
                for (v, row) in p.local_values.iter_mut().zip(&self.layout.mappings[i]) {
                    *v = row.map_or(0.0, |j| values[j]);
                }
                p.voltage = p.local_values[0] - p.local_values[1];
                p.current = p.local_values[2];
                p.absorbed_watts = p.voltage * p.current;
                if let Element::TappedWire(wire) = b.element {
                    for terminal in 2..wire.ports {
                        p.absorbed_watts += (p.local_values[2 * terminal - 1] - p.local_values[1])
                            * p.local_values[2 * terminal];
                    }
                }
                p.observed_watts = p.absorbed_watts;
                point.power_balance_watts += p.absorbed_watts;
                let mut external = 0.0;
                p.stored_joules = 0.0;
                p.dissipated_watts = match &b.element {
                    Element::Broadcast(s) => {
                        if matches!(s.role, Role::Receiver { .. }) {
                            external = p.absorbed_watts;
                        }
                        s.resistance() * p.current.powi(2)
                    }
                    Element::Resistor { ohms } => ohms * p.current.powi(2),
                    Element::Audio(a) => {
                        let heat = a.ohms * p.current.powi(2);
                        external = p.absorbed_watts - heat;
                        heat
                    }
                    Element::DcVoltageSource { .. } | Element::SineVoltageSource { .. } => {
                        external = p.absorbed_watts;
                        0.0
                    }
                    Element::Capacitor { farads } => {
                        state.energy.numerical_damping_joules +=
                            0.5 * farads * (p.voltage - old.voltage).powi(2);
                        p.stored_joules = 0.5 * farads * p.voltage.powi(2);
                        0.0
                    }
                    Element::ThermalResistor(_) | Element::Arc(_) | Element::TappedWire(_) => {
                        let (m, row) = b.element.thermal_node().unwrap();
                        let heat = match b.element {
                            Element::Arc(_) => p.voltage * p.current,
                            Element::TappedWire(wire) => wire.fixed_heating_watts(&p.local_values),
                            _ => m.ambient_ohms * p.current.powi(2),
                        };
                        let capacity = m.heat_capacity_joules_per_kelvin;
                        let cooling = m.conductance_watts_per_kelvin;
                        let rise = (capacity * old.local_values[row] + h * heat)
                            / (capacity + h * cooling);
                        p.local_values[row] = rise;
                        p.stored_joules = capacity * rise;
                        crossing |= m.trip_kelvin.is_some_and(|t| m.ambient_kelvin + rise >= t);
                        cooling * rise
                    }
                    _ => unreachable!(),
                };
                state.energy.source_supplied_joules += h * (-external).max(0.0);
                state.energy.source_absorbed_joules += h * external.max(0.0);
                state.energy.dissipated_joules += h * p.dissipated_watts;
                state.energy.stored_joules += p.stored_joules;
                let work = match b.element {
                    Element::Capacitor { farads } => Some(storage_work(farads, old.voltage, None, p.voltage, super::Collocation::Radau)?),
                    _ => None,
                };
                state.measurements.branches[i].integrate_stage(old, p, h, h, work)?;
            }
            state
                .sampler
                .integrate_step(h, sample, &state.operating_point, &point)?;
            std::mem::swap(&mut state.operating_point, &mut point);
            state.time_seconds = next;
            if crossing {
                break;
            }
        }
        if !state.energy.is_finite() {
            return Err(rejected("Non-finite broadcast energy").into());
        }
        Ok(Trial::single(state, 0.0))
    }
}
