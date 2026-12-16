//! Periodic response of prescribed-speed machines and their coupled, same-frequency supplies.
use super::*;
use crate::solver::{
    SolveError,
    ac::Phasor,
    cooperative::checkpoint,
    sparse::{Matrix, PreparedMatrix, Symbolic},
};
use std::f64::consts::{PI, TAU};

mod mixed;
mod spectrum;
mod wave;
mod windings;
use wave::{PhaseWindow, Power};

// A short motor arc and one or more complete supply cycles frequently
// alternate on a worker. Keep one bounded grid of each size. Only the
// trigonometric samples are reusable; row values are rebuilt every time.
#[derive(Default)]
struct SampleGrid {
    start: u64,
    step: u64,
    samples: Vec<(f64, f64)>,
    rows: Vec<f64>,
}

thread_local! {
    static SHORT_GRID: std::cell::Cell<SampleGrid> = Default::default();
    static LONG_GRID: std::cell::Cell<SampleGrid> = Default::default();
}

impl SampleGrid {
    fn prepare(&mut self, start: f64, step: f64, slices: usize) {
        if self.start == start.to_bits()
            && self.step == step.to_bits()
            && self.samples.len() == slices + 1
        {
            return;
        }
        self.start = start.to_bits();
        self.step = step.to_bits();
        self.samples.clear();
        self.samples.extend((0..=slices).map(|j| {
            let phase = start + step * j as f64;
            (phase.cos(), phase.sin())
        }));
    }
}

struct BranchWave {
    local: Vec<Phasor>,
    voltage: Phasor,
    power: Power,
    // Fundamental extrema and signed-work boundaries in electrical radians.
    peak_phases: [f64; 2],
    amplitudes: [f64; 2],
    // Local port coordinates only, excluding internal storage rows.
    ready_limits: smallvec::SmallVec<[f64; 5]>,
    reversals: Option<[f64; 2]>,
    loss: Power,
    gain: Option<f64>,
}

#[derive(Clone, Default)]
pub(crate) struct Qualification {
    pub(super) bridge: super::cycle::History,
    cycles: u8,
    seconds: f64,
    // Integral of squared current (A² s), net electrical work (J), and torque impulse (N m s).
    moments: std::sync::Arc<Vec<[f64; 3]>>,
    phase: f64,
}

pub(crate) struct Plan {
    first_time: f64,
    retry_after: std::sync::Mutex<f64>,
    reference: std::sync::Arc<Response>,
    spectrum: Option<spectrum::Spectrum>,
    initial_energy: EnergyLedger,
    admissible: std::sync::OnceLock<bool>,
}

struct HarmonicMatrix {
    symbolic: Symbolic,
    factors: PreparedMatrix,
}

struct Response {
    // Retain the numerical factors while this circuit uses the response.
    _matrix: std::sync::Arc<HarmonicMatrix>,
    requires_cycle_validation: bool,
    linear_electrical_storage: bool,
    source: usize,
    omega: f64,
    direction: f64,
    values: Vec<Phasor>,
    waves: Vec<BranchWave>,
    shaft_power_bound: Option<f64>,
    // Branch index, optional local current row (None for capacitor voltage),
    // periodic value and its absolute continuity tolerance in SI units.
    storage: Vec<(usize, Option<usize>, Phasor, f64)>,
}

impl Response {
    // A degree-two series path carries one current. Use Vs·i ≤ Vs_peak²/(2R) + R·i²/2 to bound
    // heating over the window.
    fn series_resistance(c: &TransientCircuit, source: usize) -> Option<f64> {
        let mut contacts = std::collections::HashMap::new();
        for (i, b) in c.branches.iter().enumerate() {
            for port in b.ports() {
                contacts.entry(port).or_insert_with(Vec::new).push(i);
            }
        }
        let mut floor = 0.0_f64;
        for mut port in c.branches[source].ports() {
            let mut last = source;
            for _ in 0..c.branches.len() {
                let incident = &contacts[&port];
                if incident.len() != 2 {
                    break;
                }
                let i = if incident[0] == last {
                    incident[1]
                } else {
                    incident[0]
                };
                if i == source {
                    break;
                }
                let b = &c.branches[i];
                match b.element {
                    Element::ThermalResistor(m) => floor = floor.max(m.ambient_ohms),
                    Element::Resistor { ohms } => floor = floor.max(ohms),
                    Element::Inductor { .. } | Element::Capacitor { .. } => {}
                    _ => break,
                }
                port = if port == b.positive {
                    b.negative
                } else {
                    b.positive
                };
                last = i;
            }
        }
        (floor > 0.).then_some(floor)
    }
    fn source(circuit: &TransientCircuit) -> Result<(usize, f64, bool), &'static str> {
        let mut requires_cycle_validation = false;
        let mut source = None;
        for (i, branch) in circuit.branches.iter().enumerate() {
            match branch.element {
                Element::AcShaft { .. } | Element::SineVoltageSource { offset: 0.0, .. } => {
                    let hz = branch.element.source_clock().unwrap().0;
                    if hz == 0.0 {
                        return Err("zero-frequency");
                    }
                    if source.is_some_and(|(_, previous)| hz != previous) {
                        return Err("multiple-clocks");
                    }
                    requires_cycle_validation |= source.is_some();
                    source.get_or_insert((i, hz));
                }
                Element::FieldShaft { .. } | Element::Insulation(_) => {
                    requires_cycle_validation = true
                }
                Element::Resistor { .. }
                | Element::Meter { .. }
                | Element::IdealTransformer { .. }
                | Element::Capacitor { .. }
                | Element::Inductor { .. }
                | Element::Windings(_)
                | Element::Regulator(_)
                | Element::ThermalResistor(_)
                | Element::TappedWire(_) => {}
                _ => {
                    super::super::replay_profile::harmonic_unsupported(branch);
                    return Err("unsupported-device");
                }
            }
        }
        let (source, hz) = source.ok_or("missing-clock")?;
        // Sine supplies, including a single phase, must pass the same
        // storage-continuity check as independently clocked AC sources.
        if matches!(
            circuit.branches[source].element,
            Element::SineVoltageSource { .. }
        ) {
            if hz.abs() < 1.0 || radau::reference_replay() {
                return Err("transient-sine");
            }
            requires_cycle_validation = true;
        }
        if !requires_cycle_validation
            && (!circuit.game_interval
                || !matches!(circuit.branches[source].element, Element::AcShaft { .. }))
        {
            return Err("requires-game-shaft");
        }
        // Symbolic ordering runs synchronously. Send larger systems to the budget-aware general
        // solver.
        if circuit.layout.size > if requires_cycle_validation { 1024 } else { 256 } {
            return Err("dimension");
        }
        Ok((source, hz, requires_cycle_validation))
    }

    async fn compile(
        circuit: &TransientCircuit,
        source: usize,
        hz: f64,
        requires_cycle_validation: bool,
        single_tone: bool,
    ) -> Result<std::sync::Arc<Self>, SolveError> {
        let direction = hz.signum();
        let omega = TAU * hz.abs();
        let phase_zero = circuit.accepted.source_phases[&circuit.branches[source].clock_id()];
        let n = circuit.layout.size;
        use crate::solver::coefficients::{Cache, Key};
        static CACHE: Cache<Response> = Cache::new();
        let mut key = Key::new(&circuit.branches, &circuit.layout);
        for (i, branch) in circuit.branches.iter().enumerate() {
            if let Element::Regulator(m) = branch.element {
                key.bias(
                    m.gain(circuit.accepted.operating_point.branches[i].local_values[5])
                        .0,
                );
            }
            if let Some((thermal, row)) = branch.element.thermal_node() {
                if thermal.coefficient_per_kelvin != 0.0 {
                    let rise = circuit.accepted.operating_point.branches[i].local_values[row];
                    let coefficient = if matches!(branch.element, Element::TappedWire(_)) {
                        1.0 + thermal.coefficient_per_kelvin * rise
                    } else {
                        thermal.ambient_ohms
                            + (thermal.ambient_ohms * thermal.coefficient_per_kelvin) * rise
                    };
                    key.bias(coefficient);
                }
            }
        }
        if single_tone {
            key.bias(hz);
        }
        let matrix_key = key.clone();
        for branch in circuit
            .branches
            .iter()
            .filter(|b| b.element.source_clock().is_some())
        {
            key.bias(circuit.accepted.source_phases[&branch.clock_id()] - phase_zero);
        }
        if let Some(response) = CACHE.get(&key) {
            return Ok(response);
        }
        static MATRICES: Cache<HarmonicMatrix> = Cache::new();
        let prepared = MATRICES.get(&matrix_key);
        let mut matrix = if prepared.is_none() {
            Some(Matrix::new(2 * n)?)
        } else {
            None
        };
        let mut rhs = vec![0.; 2 * n];
        let mut gains = Vec::new();
        for (i, branch) in circuit.branches.iter().enumerate() {
            checkpoint().await;
            let map = &circuit.layout.mappings[i];
            let mut bias = vec![0.; map.len()];
            let mut gain = None;
            if let Element::Regulator(m) = branch.element {
                let detector = circuit.accepted.operating_point.branches[i].local_values[5];
                bias[5] = detector;
                gain = Some(m.gain(detector).0);
            }
            if let Some((_, row)) = branch.element.thermal_node() {
                bias[row] = circuit.accepted.operating_point.branches[i].local_values[row];
            }
            gains.push(gain);
            if let Some(matrix) = &mut matrix {
                let e = branch.element.evaluate(&bias, 0.)?;
                for (r, c, g, charge) in
                    super::linear_storage::descriptor_entries(&circuit.layout, i, &e)
                {
                    if g != 0.0 {
                        matrix.add(r, c, g)?;
                        matrix.add(r + n, c + n, g)?;
                    }
                    let q = omega * charge;
                    if q != 0.0 {
                        matrix.add(r, c + n, -q)?;
                        matrix.add(r + n, c, q)?;
                    }
                }
            }
            if let Some((branch_hz, _)) = branch.element.source_clock()
                && (!single_tone || branch_hz == hz)
            {
                let offset = circuit.accepted.source_phases[&branch.clock_id()] - phase_zero;
                let r = map[2].expect("shaft voltage equation");
                rhs[r] = branch.element.source_voltage(offset).unwrap();
                rhs[r + n] = -branch
                    .element
                    .source_voltage(offset + direction * PI / 2.)
                    .unwrap();
            }
        }
        let prepared = if let Some(prepared) = prepared {
            prepared
        } else {
            let matrix = matrix.expect("uncached harmonic matrix");
            let symbolic = matrix.analyze()?;
            let factors = PreparedMatrix::new(matrix, &symbolic).await?;
            MATRICES.publish(matrix_key, HarmonicMatrix { symbolic, factors })
        };
        let x = prepared.factors.solve(&rhs, &prepared.symbolic).await?;
        let values: Vec<_> = (0..n)
            .map(|i| Phasor {
                real: x[i],
                imaginary: x[i + n],
            })
            .collect();
        let mut waves = Vec::with_capacity(circuit.branches.len());
        let mut storage = Vec::new();
        for (i, b) in circuit.branches.iter().enumerate() {
            checkpoint().await;
            let local: Vec<_> = circuit.layout.mappings[i]
                .iter()
                .map(|r| r.map_or(Phasor::default(), |j| values[j]))
                .collect();
            let voltage = local[0].minus(local[1]);
            // The zero-bias dielectric stamp is open. Certify this assumption
            // over the complete sinusoid before caching the response. A
            // conducting clamp needs the nonlinear transient path.
            if let Element::Insulation(clamp) = b.element
                && voltage.peak() >= clamp.withstand_volts
            {
                return Err(rejected("Harmonic response reaches insulation breakdown").into());
            }
            let mut power = Power::product(voltage, local[2]);
            for pair in local[3..2 * b.element.port_count() - 1].chunks_exact(2) {
                power.add(Power::product(pair[0].minus(local[1]), pair[1]));
            }
            // Copper losses are homogeneous quadratic functions of terminal values.
            let loss_at = |angle: f64| {
                let phase = angle.sin_cos();
                b.element
                    .evaluate(&local.iter().map(|v| v.at(phase)).collect::<Vec<_>>(), 0.)
                    .map(|e| e.dissipated_watts)
            };
            let p = loss_at(0.)?;
            let q = loss_at(PI / 2.)?;
            let dc = (p + q) * 0.5;
            let loss = Power {
                dc,
                cos: (p - q) * 0.5,
                sin: loss_at(PI / 4.)? - dc,
            };
            let observed = if matches!(b.element, Element::Meter { .. }) {
                Power::product(voltage, local[2])
            } else {
                power
            };
            let mut retain = |row: Option<usize>, value: Phasor| {
                storage.push((i, row, value, value.continuity_limit()));
            };
            match b.element {
                Element::Capacitor { .. } => retain(None, voltage),
                Element::Inductor { .. } => retain(Some(2), local[2]),
                Element::Windings(_) => {
                    retain(Some(2), local[2]);
                    retain(Some(4), local[4]);
                }
                _ => {}
            }
            let ready_limits = local[..2 * b.element.port_count() - 1]
                .iter()
                .enumerate()
                .map(|(j, value)| {
                    let absolute = if j >= 2 && j % 2 == 0 { 1e-7 } else { 1e-4 };
                    absolute + 0.006 * value.peak()
                })
                .collect();
            waves.push(BranchWave {
                ready_limits,
                amplitudes: [voltage.peak(), local[2].peak()],
                peak_phases: [voltage.peak_phase(), local[2].peak_phase()],
                reversals: observed.reversal_phases(),
                local,
                voltage,
                power,
                loss,
                gain: gains[i],
            });
        }
        let shaft_power_bound = Self::series_resistance(circuit, source)
            .map(|ohms| waves[source].voltage.peak().powi(2) / ohms);
        Ok(CACHE.publish(key, Self {
            _matrix: prepared,
            requires_cycle_validation,
            linear_electrical_storage: circuit.branches.iter().all(|b| {
                matches!(b.element, Element::SineVoltageSource { offset: 0.0, .. }
                    | Element::AcShaft { .. } | Element::FieldShaft { .. }
                    | Element::Resistor { .. } | Element::Meter { .. } | Element::IdealTransformer { .. }
                    | Element::Inductor { .. } | Element::Capacitor { .. } | Element::Windings(_))
                    || matches!(b.element, Element::ThermalResistor(m) if m.coefficient_per_kelvin == 0.0)
            }),
            source,
            omega,
            direction,
            values,
            waves,
            storage,
            shaft_power_bound,
        }))
    }

    // A fixed linear circuit initialized on its periodic solution has no
    // homogeneous electrical transient. Compare every electrical coordinate,
    // including internal winding variables, at the accepted source phase.
    fn matches_periodic_state(&self, c: &TransientCircuit) -> bool {
        let phase = (self.direction
            * c.accepted.source_phases[&c.branches[self.source].clock_id()])
            .sin_cos();
        self.waves
            .iter()
            .zip(&c.accepted.operating_point.branches)
            .zip(c.branches.iter())
            .all(|((wave, point), branch)| {
                let thermal = branch.element.thermal_node();
                if matches!(branch.element, Element::Regulator(_))
                    || thermal.is_some_and(|(model, _)| model.coefficient_per_kelvin != 0.0)
                {
                    return false;
                }
                wave.local.iter().enumerate().all(|(i, value)| {
                    thermal.is_some_and(|(_, row)| row == i)
                        || value.matches_at(point.local_values[i], phase)
                })
            })
    }

    fn ready(&self, circuit: &TransientCircuit, state: &AcceptedState) -> bool {
        let phase = (self.direction
            * state.source_phases[&circuit.branches[self.source].clock_id()])
            .sin_cos();
        self.waves
            .iter()
            .zip(&state.operating_point.branches)
            .all(|(w, p)| {
                w.ready_limits
                    .iter()
                    .enumerate()
                    .all(|(i, &limit)| (w.local[i].at(phase) - p.local_values[i]).abs() <= limit)
            })
    }

    async fn trial(
        &self,
        c: &TransientCircuit,
        end: f64,
        accuracy: Accuracy,
        initial_residual_joules: f64,
    ) -> Result<Option<Trial>, SolveError> {
        let old = &c.accepted;
        let dt = end - old.time_seconds;
        let a = self.direction * old.source_phases[&c.branches[self.source].clock_id()];
        let b = a + self.omega * dt;
        if !(b > a && b - a <= 64.0 * TAU) {
            return Ok(None);
        }
        let window = PhaseWindow::new(a, b);
        const SLICES_PER_CYCLE: usize = 32;
        let slices = ((b - a) * SLICES_PER_CYCLE as f64 / TAU).ceil().max(1.) as usize;
        let phase_step = (b - a) / slices as f64;
        let slice_seconds = dt / slices as f64;
        let slot = if slices <= SLICES_PER_CYCLE {
            &SHORT_GRID
        } else {
            &LONG_GRID
        };
        // Move the workspace out before yielding. Suspended trials own
        // their storage and may resume on a different worker.
        let mut scratch = slot.take();
        scratch.prepare(a, phase_step, slices);
        let grid = &scratch.samples;
        let x = &mut scratch.rows;
        x.clear();
        x.extend(self.values.iter().map(|p| p.at(window.end_fundamental)));
        let mut candidate = old.clone();
        for (i, (branch, w)) in c.branches.iter().zip(&self.waves).enumerate() {
            checkpoint().await;
            let old_point = &old.operating_point.branches[i];
            let v = w.voltage;
            let current = w.local[2];
            let square = Power::product(v, v);
            if let Element::Regulator(m) = branch.element {
                let prev = old_point.local_values[5];
                let detector = square.filtered(prev, &window, self.omega, m.seconds);
                let gain = |d: f64| m.gain(d).0;
                let change = -(-dt / m.seconds).exp_m1();
                let low = prev * (1. - change);
                let high = prev + (v.peak().powi(2) - prev).max(0.) * change;
                if detector < 0. || [prev, low, high].iter().any(|&d| Some(gain(d)) != w.gain) {
                    return Ok(None);
                }
                x[c.layout.mappings[i][5].unwrap()] = detector;
            }
            let observed = if matches!(branch.element, Element::Meter { .. }) {
                Power::product(v, current)
            } else {
                w.power
            };
            let (absorbed, returned) = observed.positive_negative(&window, self.omega, w.reversals);
            let mut loss = w.loss.integral(&window, self.omega).max(0.);
            if let Some((m, row)) = branch.element.thermal_node() {
                if m.coefficient_per_kelvin != 0. {
                    return Ok(None);
                }
                let prev = old_point.local_values[row];
                let capacity = m.heat_capacity_joules_per_kelvin;
                let conductance = m.conductance_watts_per_kelvin;
                let upper =
                    prev + dt * (w.power.dc + w.power.cos.hypot(w.power.sin)).max(0.) / capacity;
                if m.trip_kelvin.is_some_and(|t| m.ambient_kelvin + upper >= t) {
                    return Ok(None);
                }
                let temp = w.power.filtered(
                    prev * conductance,
                    &window,
                    self.omega,
                    capacity / conductance,
                ) / conductance;
                if !temp.is_finite() || temp < 0. {
                    return Ok(None);
                }
                x[c.layout.mappings[i][row].unwrap()] = temp;
                loss = (w.power.integral(&window, self.omega) - capacity * (temp - prev)).max(0.);
            }
            let m = &mut candidate.measurements.branches[i];
            m.voltage_seconds += v.integral(&window, self.omega);
            m.current_seconds += current.integral(&window, self.omega);
            m.voltage_squared_seconds += square.integral(&window, self.omega).max(0.);
            m.current_squared_seconds += Power::product(current, current)
                .integral(&window, self.omega)
                .max(0.);
            m.peak_voltage =
                m.peak_voltage
                    .max(v.window_peak(&window, w.peak_phases[0], w.amplitudes[0]));
            m.peak_current =
                m.peak_current
                    .max(current.window_peak(&window, w.peak_phases[1], w.amplitudes[1]));
            m.record_work(absorbed, returned, loss);
            let voltage_at = |&(cos, sin): &(f64, f64)| v.real * cos - v.imaginary * sin;
            m.periodicity.uniform_samples(
                voltage_at(&grid[0]),
                grid[1..].iter().map(voltage_at),
                slice_seconds,
            )?;
            match branch.element {
                Element::FieldShaft { k, .. } => {
                    m.torque_seconds +=
                        k * Power::product(w.local[4], current).integral(&window, self.omega);
                }
                Element::AcShaft { omega, .. } => m.torque_seconds += (absorbed - returned) / omega,
                _ => {}
            }
            if matches!(
                branch.element,
                Element::FieldShaft { .. }
                    | Element::AcShaft { .. }
                    | Element::SineVoltageSource { .. }
            ) {
                candidate.energy.record_external_work(absorbed, returned);
            }
            if !m.torque_seconds.is_finite() || m.fields().iter().any(|v| !v.is_finite()) {
                return Ok(None);
            }
            candidate.energy.dissipated_joules += loss;
        }
        candidate.operating_point = dc::point(&c.branches, end, &c.layout, x).await?.into();
        scratch.rows.clear();
        slot.set(scratch);
        candidate.energy.stored_joules = candidate
            .operating_point
            .branches
            .iter()
            .map(|p| p.stored_joules)
            .sum();
        let drift =
            candidate.energy.balance_residual_joules() - old.energy.balance_residual_joules();
        let storage: f64 = candidate
            .operating_point
            .branches
            .iter()
            .zip(c.branches.iter())
            .filter(|(_, b)| b.element.thermal_node().is_none())
            .map(|(p, _)| p.stored_joules)
            .sum();
        if !candidate.energy.is_finite()
            || drift.abs() > accuracy.energy + accuracy.relative * storage
        {
            return Ok(None);
        }
        // For a qualified circuit the transient integrator and exact periodic response
        // can differ by a few ulps of flux or a small truncation error. Keep a
        // signed discrepancy visible in the ledger and bound it across the run.
        let tolerance = if self.requires_cycle_validation {
            accuracy.energy + accuracy.relative * storage
        } else {
            1e-12
        };
        // A domain can inherit a residual from an earlier accepted topology.
        // Bound the discrepancy accumulated under this plan without erasing that history.
        let accumulated = candidate.energy.balance_residual_joules() - initial_residual_joules;
        if drift < -tolerance || self.requires_cycle_validation && accumulated.abs() > tolerance {
            return Ok(None);
        }
        candidate.energy.numerical_damping_joules += drift.max(0.);
        if !candidate.sampler.channels.is_empty() {
            let voltage = |port| c.layout.rows[&port].map_or(Phasor::default(), |r| self.values[r]);
            let mut signals = Vec::with_capacity(candidate.sampler.channels.len());
            for probe in &candidate.sampler.channels {
                let wave = voltage(probe.channel.positive).minus(voltage(probe.channel.negative));
                let initial =
                    crate::observation::waveform::probe(&probe.channel, &old.operating_point)?;
                if (wave.at(window.start_fundamental) - initial).abs() > 0.01 + 0.01 * initial.abs()
                {
                    return Ok(None);
                }
                signals.push((wave.real, wave.imaginary));
            }
            candidate
                .sampler
                .harmonic_interval(old.time_seconds, end, a, self.omega, &signals)
                .await?;
        }
        candidate.time_seconds = end;
        c.advance_phases(&mut candidate.source_phases, dt).await?;
        Ok(Some(Trial::single(candidate, 0.)))
    }
}

/// Integrate the known particular solution analytically. The Radau unknowns
/// remain the complete electrical state, including the startup transient.
pub(super) struct RadauForcing<'a> {
    response: &'a Response,
    phase: [(f64, f64); 2],
    increment_midpoint: [(f64, f64); 2],
    increment_scale: [f64; 2],
    mean_scale: f64,
    h: f64,
}

impl RadauForcing<'_> {
    fn increments(&self, p: Phasor) -> [f64; 2] {
        std::array::from_fn(|s| {
            let (sin, cos) = self.increment_midpoint[s];
            self.increment_scale[s] * p.at((cos, -sin))
        })
    }

    fn derivative_defect(&self, p: Phasor) -> [f64; 2] {
        let change = self.increments(p);
        std::array::from_fn(|s| {
            let (sin, cos) = self.phase[s];
            let discrete = radau::INVERSE[s];
            self.response.omega * p.at((cos, -sin))
                - (discrete[0] * change[0] + discrete[1] * change[1]) / self.h
        })
    }

    /// Contributions to the primary and secondary electrical storage rows at both stages.
    pub(super) fn storage_rows(&self, branches: &[DcBranch]) -> Vec<[[f64; 2]; 2]> {
        branches
            .iter()
            .zip(&self.response.waves)
            .map(|(branch, w)| match branch.element {
                Element::Windings(m) => {
                    let primary = self.derivative_defect(w.local[2]);
                    let secondary = self.derivative_defect(w.local[4]);
                    std::array::from_fn(|s| {
                        let (p, q) = m.fluxes(primary[s], secondary[s]);
                        [-p, -q]
                    })
                }
                Element::Inductor { henries } => self
                    .derivative_defect(w.local[2])
                    .map(|value| [-henries * value, 0.0]),
                Element::Capacitor { farads } => self
                    .derivative_defect(w.voltage)
                    .map(|value| [-farads * value, 0.0]),
                _ => [[0.0; 2]; 2],
            })
            .collect()
    }

    pub(super) fn damping_increment(&self, branch: usize, local: usize) -> f64 {
        let [first, last] = self.increments(self.response.waves[branch].local[local]);
        1.5 * first - 0.5 * last
    }

    pub(super) fn correct_means(&self, endpoint: &mut AcceptedState) -> Result<(), SolveError> {
        let correction = |p: Phasor| {
            self.h
                * (self.mean_scale * p.at(self.increment_midpoint[1])
                    - 0.75 * p.at(self.phase[0])
                    - 0.25 * p.at(self.phase[1]))
        };
        for (wave, m) in self
            .response
            .waves
            .iter()
            .zip(&mut endpoint.measurements.branches)
        {
            m.voltage_seconds += correction(wave.voltage);
            m.current_seconds += correction(wave.local[2]);
            if !m.voltage_seconds.is_finite() || !m.current_seconds.is_finite() {
                return Err(rejected("Non-finite harmonic integral").into());
            }
        }
        Ok(())
    }
}

impl TransientCircuit {
    pub(super) fn radau_forcing(&self, seed: &AcceptedState, h: f64) -> Option<RadauForcing<'_>> {
        if radau::reference_replay()
            || !self
                .linear_plan
                .get()
                .is_some_and(|plan| plan.as_ref().is_none_or(|p| p.supports_winding_forcing()))
        {
            return None;
        }
        let plan = self.harmonic.get()?.as_ref().ok()?;
        if plan.spectrum.is_some() {
            return None;
        }
        let response = &plan.reference;
        if !response.linear_electrical_storage {
            return None;
        }
        let start =
            response.direction * seed.source_phases[&self.branches[response.source].clock_id()];
        let half_angle = 0.5 * response.omega * h;
        let half_stages = [half_angle / 3.0, half_angle];
        let mean_scale = if half_angle.abs() < 1e-5 {
            1.0 - half_angle * half_angle / 6.0
        } else {
            half_angle.sin() / half_angle
        };
        Some(RadauForcing {
            response,
            h,
            mean_scale,
            phase: half_stages.map(|half| (start + 2.0 * half).sin_cos()),
            increment_midpoint: half_stages.map(|half| (start + half).sin_cos()),
            increment_scale: half_stages.map(|half| 2.0 * half.sin()),
        })
    }
}

impl Plan {
    fn due(&self, c: &TransientCircuit) -> bool {
        let now = c.accepted.time_seconds;
        if self.reference.requires_cycle_validation {
            // Similar waveforms over several cycles do not establish continuity
            // of magnetic flux or capacitor charge at the switch to a phasor.
            // Retain the homogeneous transient until the storage coordinates
            // coincide with the periodic solution to floating-point precision.
            let phase = (self.reference.direction
                * c.accepted.source_phases[&c.branches[self.reference.source].clock_id()])
                .sin_cos();
            if !self
                .reference
                .storage
                .iter()
                .all(|&(i, row, value, limit)| {
                    let point = &c.accepted.operating_point.branches[i];
                    let actual = row.map_or(point.voltage, |r| point.local_values[r]);
                    (actual - value.at(phase)).abs() <= limit
                })
            {
                return false;
            }
            return now >= *self.retry_after.lock().unwrap()
                && (c.qualification.cycles >= 3
                    || *self
                        .admissible
                        .get_or_init(|| self.reference.matches_periodic_state(c))
                        && self.reference.matches_periodic_state(c));
        }
        now - self.first_time >= TAU / self.reference.omega
            && *self.admissible.get_or_init(|| {
                // Keep the transient trajectory if removing backward Euler damping would
                // appreciably change work on a lightly loaded shaft.
                let e = c.accepted.energy;
                let damping =
                    e.numerical_damping_joules - self.initial_energy.numerical_damping_joules;
                let net = (e.source_supplied_joules - self.initial_energy.source_supplied_joules)
                    - (e.source_absorbed_joules - self.initial_energy.source_absorbed_joules);
                damping <= 0.007 * net.abs()
            })
            && now >= *self.retry_after.lock().unwrap()
    }

    // A clamped RMS detector allows a fixed-ratio solve. Gain modulation and temperature-dependent
    // coefficients require time-domain checks.
    async fn candidate(
        &self,
        c: &TransientCircuit,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Option<Trial>, SolveError> {
        if !self.reference.ready(c, &c.accepted) {
            return Ok(None);
        }
        self.reference
            .trial(
                c,
                end,
                accuracy,
                self.initial_energy.balance_residual_joules(),
            )
            .await
    }
}

impl TransientCircuit {
    pub(super) fn qualify_harmonic_step(&mut self, next: &AcceptedState) {
        let Some(Ok(plan)) = self.harmonic.get() else {
            return;
        };
        let response = &plan.reference;
        if plan.spectrum.is_some() || !response.requires_cycle_validation {
            return;
        }
        if !response.ready(self, next) || !response.ready(self, &self.accepted) {
            self.qualification = Default::default();
            return;
        }
        let q = &mut self.qualification;
        if q.cycles == 3 {
            return;
        }
        if q.seconds == 0.0 {
            q.phase = response.direction
                * self.accepted.source_phases[&self.branches[response.source].clock_id()];
        }
        let sums = std::sync::Arc::make_mut(&mut q.moments);
        sums.resize(response.waves.len(), [0.0; 3]);
        for ((sum, before), after) in sums
            .iter_mut()
            .zip(&self.accepted.measurements.branches)
            .zip(&next.measurements.branches)
        {
            sum[0] += after.current_squared_seconds - before.current_squared_seconds;
            sum[1] += (after.absorbed_joules - before.absorbed_joules)
                - (after.returned_joules - before.returned_joules);
            sum[2] += after.torque_seconds - before.torque_seconds;
        }
        q.seconds += next.time_seconds - self.accepted.time_seconds;
        if q.seconds * response.omega < TAU {
            return;
        }
        let window = PhaseWindow::new(q.phase, q.phase + response.omega * q.seconds);
        let agrees = |a: f64, b: f64, floor: f64| (a - b).abs() <= floor + 0.02 * a.abs();
        let passed = self
            .branches
            .iter()
            .zip(&response.waves)
            .zip(sums.iter())
            .all(|((b, w), m)| {
                let rms = (Power::product(w.local[2], w.local[2])
                    .integral(&window, response.omega)
                    / q.seconds)
                    .sqrt();
                if !agrees((m[0] / q.seconds).sqrt(), rms, 1e-9) {
                    return false;
                }
                let power = if matches!(b.element, Element::Meter { .. }) {
                    Power::product(w.voltage, w.local[2])
                } else {
                    w.power
                };
                if !agrees(m[1], power.integral(&window, response.omega), 1e-9) {
                    return false;
                }
                if let Element::FieldShaft { k, .. } = b.element {
                    let torque = k * Power::product(w.local[4], w.local[2])
                        .integral(&window, response.omega);
                    if !agrees(m[2], torque, 1e-9 * q.seconds) {
                        return false;
                    }
                }
                true
            });
        q.cycles = if passed { q.cycles + 1 } else { 0 };
        q.seconds = 0.0;
        sums.fill([0.0; 3]);
    }

    // Matrix plans ignore source amplitude and phase, so this predicate
    // must depend on the layout and element kinds alone.
    pub(super) fn single_transformer(&self) -> bool {
        self.layout.size <= 256
            && self.layout.clock_branches.len() == 1
            && matches!(
                self.branches[self.layout.clock_branches[0]].element,
                Element::SineVoltageSource { .. }
            )
            && self
                .branches
                .iter()
                .filter(|b| matches!(b.element, Element::Windings(_)))
                .count()
                == 1
            && self.branches.iter().all(|b| {
                matches!(
                    b.element,
                    Element::SineVoltageSource { .. }
                        | Element::Resistor { .. }
                        | Element::Meter { .. }
                        | Element::Windings(_)
                        | Element::ThermalResistor(_)
                )
            })
    }

    fn cold_winding_window(&self) -> bool {
        !radau::reference_replay()
            && self.accepted.sampler.channels.is_empty()
            && self.layout.size <= 1024
            && self.branches.iter().any(|b| matches!(b.element, Element::Windings(_)))
            && (self.branches.iter().any(|b| matches!(b.element, Element::FieldShaft { .. } | Element::AcShaft { .. }))
                || self.single_transformer() && matches!(self.branches[self.layout.clock_branches[0]].element,
                        Element::SineVoltageSource { offset: 0.0, peak, .. } if peak > 0.0))
            && self.branches.iter().any(|b| b.element.source_clock().is_some_and(|(hz, _)| hz != 0.0))
            && self.branches.iter().all(|b| {
                matches!(b.element, Element::SineVoltageSource { offset: 0.0, .. }
                    | Element::AcShaft { .. } | Element::FieldShaft { .. }
                    | Element::Windings(_) | Element::Inductor { .. } | Element::IdealTransformer { .. }
                    | Element::Resistor { .. } | Element::Meter { .. })
                    || matches!(b.element, Element::ThermalResistor(m) if m.coefficient_per_kelvin == 0.0)
            })
    }

    pub(crate) fn harmonic_ready(&self) -> bool {
        // Give the first window the same coupled trajectory and observation
        // quadrature as subsequent windows, including after a topology edit.
        if self.harmonic.get().is_none() && self.cold_winding_window() {
            return true;
        }
        self.harmonic
            .get()
            .and_then(|p| p.as_ref().ok())
            .is_some_and(|plan| match &plan.spectrum {
                Some(spectrum) => spectrum.eligible(self),
                None => plan.due(self) || plan.winding_ready(self),
            })
    }

    pub(super) async fn harmonic_trial(
        &self,
        end: f64,
        accuracy: Accuracy,
        world_tick: bool,
    ) -> Result<Option<Trial>, SolveError> {
        let disabled = if !self.game_interval && !world_tick {
            Some("outside-game-interval")
        } else if !accuracy.gameplay() {
            Some("accuracy")
        } else if self.layout.size > 1024 {
            Some("dimension")
        } else {
            None
        };
        if let Some(reason) = disabled {
            super::super::progress::harmonic_plan(reason);
            super::super::replay_profile::harmonic_decision(reason);
            return Ok(None);
        }
        if self.harmonic.get().is_none() {
            let response = match Response::source(self) {
                Ok((source, hz, needs_validation)) => {
                    Response::compile(self, source, hz, needs_validation, false)
                        .await
                        .map(|r| (r, None))
                        .map_err(|_| "response-solve")
                }
                Err("multiple-clocks") => spectrum::Spectrum::compile(self)
                    .await
                    .map(|s| (s.first_response().clone(), Some(s))),
                Err(reason) => Err(reason),
            };
            let plan = response.map(|(reference, spectrum)| Plan {
                spectrum,
                first_time: self.accepted.time_seconds,
                retry_after: Default::default(),
                reference,
                initial_energy: self.accepted.energy,
                admissible: Default::default(),
            });
            let _ = self.harmonic.set(plan);
        }
        let plan = match self.harmonic.get().expect("examined harmonic plan") {
            Err(reason) => {
                super::super::progress::harmonic_plan(reason);
                super::super::replay_profile::harmonic_decision(reason);
                return Ok(None);
            }
            Ok(plan) => plan,
        };
        if let Some(spectrum) = &plan.spectrum {
            let trial = spectrum.trial(self, end, accuracy).await?;
            if trial.is_none() && end - self.accepted.time_seconds > self.source_step_limit() {
                return Err(
                    rejected("Multi-harmonic candidate requires transient resolution").into(),
                );
            }
            return Ok(trial);
        }
        super::super::progress::harmonic_plan("enabled");
        if self.linear_plan.get().is_none() && self.cold_winding_window() {
            self.linear_storage_plan().await?;
        }
        if plan.due(self) {
            if let Ok(Some(trial)) = plan.candidate(self, end, accuracy).await {
                super::super::progress::harmonic_trial();
                super::super::replay_profile::harmonic_decision("periodic-candidate");
                return Ok(Some(trial));
            }
            if !plan.reference.requires_cycle_validation
                && self.accepted.sampler.channels.is_empty()
                // Only allocate the transient trajectory after the periodic check failed.
                && let Ok(Some(trial)) = Box::pin(plan.checked_transient(self, end, accuracy.energy)).await
            {
                super::super::progress::mixed_interval();
                super::super::replay_profile::harmonic_decision("mixed-candidate");
                return Ok(Some(trial));
            }
            super::super::progress::periodic_fallback();
            super::super::replay_profile::harmonic_decision("periodic-fallback");
            *plan.retry_after.lock().unwrap() = self.accepted.time_seconds + 0.05;
            if end - self.accepted.time_seconds > self.source_step_limit() {
                return Err(rejected("Periodic candidate requires transient resolution").into());
            }
        } else if plan.winding_blocker(self).is_none()
            && (end - self.accepted.time_seconds >= 0.05 - 4.0 * f64::EPSILON * end.abs().max(1.0)
                || (end - self.accepted.time_seconds) * plan.reference.omega >= PI / 2.0)
        {
            match Box::pin(plan.winding_window(self, end, accuracy)).await {
                Ok(Some(trial)) => {
                    super::super::progress::mixed_interval();
                    super::super::replay_profile::harmonic_decision("winding-candidate");
                    return Ok(Some(trial));
                }
                Err(error) if !error.retryable() => return Err(error),
                _ => {}
            }
            super::super::replay_profile::harmonic_decision("winding-fallback");
            *plan.retry_after.lock().unwrap() = self.accepted.time_seconds + 0.05;
            if end - self.accepted.time_seconds > self.source_step_limit() {
                return Err(rejected("Winding window requires transient subdivision").into());
            }
        } else {
            super::super::replay_profile::harmonic_decision("short-winding-window");
        }
        Ok(None)
    }
}
