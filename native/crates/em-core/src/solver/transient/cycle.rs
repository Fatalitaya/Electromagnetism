//! Accepted phase intervals for a periodically driven rectifier domain. Integrals
//! are measured between phase boundaries on the transient trajectory.
use super::*;
use crate::observation::BranchMoments;
use crate::solver::{SolveError, cooperative::checkpoint};
use std::sync::Arc;

const BINS: usize = 512;

#[derive(Clone, Default)]
pub(super) struct History {
    examined: bool,
    recording: Option<Recording>,
}

#[derive(Clone)]
struct Recording {
    origin: f64,
    step: f64,
    index: u64,
    consecutive: u8,
    verified: bool,
    previous: Arc<Vec<Arc<Bin>>>,
    current: Arc<Vec<Arc<Bin>>>,
    sums: Arc<Vec<Moments>>,
    qualified_residual: f64,
}

#[derive(Clone, Default)]
struct Moments {
    volts: f64,
    amps: f64,
    square_volts: f64,
    square_amps: f64,
    peak_volts: f64,
    peak_amps: f64,
    absorbed: f64,
    returned: f64,
    dissipated: f64,
    torque: f64,
}

impl Moments {
    fn append(&mut self, m: &BranchMoments) {
        self.volts += m.voltage_seconds;
        self.amps += m.current_seconds;
        self.square_volts += m.voltage_squared_seconds;
        self.square_amps += m.current_squared_seconds;
        self.peak_volts = self.peak_volts.max(m.peak_voltage);
        self.peak_amps = self.peak_amps.max(m.peak_current);
        self.absorbed += m.absorbed_joules;
        self.returned += m.returned_joules;
        self.dissipated += m.dissipated_joules;
        self.torque += m.torque_seconds;
    }

    fn agrees(&self, old: &Self, h: f64, thermal: bool) -> bool {
        close(self.volts, old.volts, 0.002 * h)
            && close(self.amps, old.amps, 2e-7 * h)
            && close(
                self.square_volts.sqrt(),
                old.square_volts.sqrt(),
                0.002 * h.sqrt(),
            )
            && close(
                self.square_amps.sqrt(),
                old.square_amps.sqrt(),
                2e-7 * h.sqrt(),
            )
            && close(self.peak_volts, old.peak_volts, 0.002)
            && close(self.peak_amps, old.peak_amps, 2e-7)
            && close(self.absorbed, old.absorbed, 2e-10)
            && close(self.returned, old.returned, 2e-10)
            && (thermal || close(self.dissipated, old.dissipated, 2e-10))
            && close(self.torque, old.torque, 1e-6 * h)
    }
}

fn close(a: f64, b: f64, floor: f64) -> bool {
    (a - b).abs() <= floor + 0.004 * a.abs().max(b.abs())
}

struct Bin {
    endpoint: Vec<f64>,
    moments: Arc<Vec<Moments>>,
    storage: Vec<f64>,
}

impl TransientCircuit {
    pub(crate) fn cycle_ready(&self) -> bool {
        self.qualification
            .bridge
            .recording
            .as_ref()
            .is_some_and(|r| r.verified)
    }

    pub(crate) fn discard_cycle(&mut self) {
        if self.cycle_ready() {
            self.qualification.bridge = Default::default();
        }
    }

    pub(crate) fn cycle_boundary(&self) -> f64 {
        self.qualification
            .bridge
            .recording
            .as_ref()
            .filter(|r| !r.verified)
            .map_or(f64::INFINITY, |r| r.origin + (r.index + 1) as f64 * r.step)
    }

    /// Begin recording at an accepted physical boundary. The caller clips the
    /// first transient trial to the first phase bin, including after a restart.
    pub(crate) fn prepare_cycle_history(&mut self) {
        let history = &mut self.qualification.bridge;
        if !history.examined {
            history.examined = true;
            // Bin moments certify meter readings. A newly subscribed waveform
            // needs the full transient path to verify samples between bins.
            if !self.accepted.sampler.channels.is_empty() {
                return;
            }
            let mut clock = None;
            let mut junction = false;
            for b in self.branches.iter() {
                match b.element {
                    Element::Rectifier(_) => junction = true,
                    Element::AcShaft { .. } => {
                        let hz = b.element.source_clock().unwrap().0.abs();
                        if hz == 0.0 || clock.is_some_and(|c| c != (b.clock_id(), hz)) {
                            return;
                        }
                        clock = Some((b.clock_id(), hz));
                    }
                    Element::Resistor { .. }
                    | Element::ThermalResistor(_)
                    | Element::Windings(_)
                    | Element::Capacitor { .. }
                    | Element::Inductor { .. }
                    | Element::Meter { .. } => {}
                    _ => return,
                }
            }
            let Some((_, hz)) = clock else { return };
            let step = 1.0 / (hz * BINS as f64);
            let origin = self.accepted.time_seconds;
            if !junction || self.layout.size > 512 || !step.is_finite() || origin + step <= origin {
                return;
            }
            history.recording = Some(Recording {
                origin,
                step,
                index: 0,
                consecutive: 0,
                verified: false,
                previous: Default::default(),
                current: Default::default(),
                sums: Arc::new(vec![Default::default(); self.branches.len()]),
                qualified_residual: 0.0,
            });
        }
    }

    pub(crate) fn record_cycle_step(&mut self, next: &AcceptedState) {
        let history = &mut self.qualification.bridge;
        let Some(r) = &mut history.recording else {
            return;
        };
        if r.verified {
            return;
        }
        for (sum, m) in Arc::make_mut(&mut r.sums)
            .iter_mut()
            .zip(&next.measurements.branches)
        {
            sum.append(m);
        }
        let boundary = r.origin + (r.index + 1) as f64 * r.step;
        if next.time_seconds < boundary {
            return;
        }
        if next.time_seconds > boundary {
            history.recording = None;
            history.examined = false;
            return;
        }
        let mut endpoint = vec![0.0; self.layout.size];
        let mut storage = Vec::with_capacity(self.branches.len());
        for (i, b) in next.operating_point.branches.iter().enumerate() {
            for (&row, &v) in self.layout.mappings[i].iter().zip(&b.local_values) {
                if let Some(row) = row {
                    endpoint[row] = v;
                }
            }
            storage.push(b.stored_joules);
        }
        let moments = std::mem::replace(
            &mut r.sums,
            Arc::new(vec![Default::default(); self.branches.len()]),
        );
        Arc::make_mut(&mut r.current).push(Arc::new(Bin {
            endpoint,
            moments,
            storage,
        }));
        r.index += 1;
        // After three stable comparisons, advance one more bin with the full
        // transient equations. This checks the first predicted prefix against
        // the actual state before allowing any periodic trajectory to commit.
        let verifying_prefix = r.consecutive >= 3;
        if !verifying_prefix && r.current.len() != BINS {
            return;
        }
        let passed = r.current.iter().zip(r.previous.iter()).all(|(a, b)| {
            a.endpoint
                .iter()
                .zip(&b.endpoint)
                .zip(&self.layout.unknown_units)
                .all(|((&x, &y), u)| match u {
                    crate::model::UnknownUnit::Ampere => close(x, y, 2e-7),
                    crate::model::UnknownUnit::Volt => close(x, y, 0.002),
                    crate::model::UnknownUnit::Kelvin => true,
                    _ => false,
                })
                && self.branches.iter().enumerate().all(|(i, branch)| {
                    let thermal = branch.element.thermal_node().is_some();
                    (thermal || close(a.storage[i], b.storage[i], 2e-10))
                        && a.moments[i].agrees(&b.moments[i], r.step, thermal)
                })
        });
        if verifying_prefix {
            if passed {
                r.verified = true;
                r.qualified_residual = next.energy.balance_residual_joules();
            } else {
                *history = History::default();
            }
            return;
        }
        r.consecutive = if !r.previous.is_empty() && passed {
            r.consecutive + 1
        } else {
            0
        };
        r.previous = std::mem::take(&mut r.current);
        r.qualified_residual = next.energy.balance_residual_joules();
    }

    pub(super) async fn cycle_trial(
        &self,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Trial, SolveError> {
        let r = self.qualification.bridge.recording.as_ref().unwrap();
        let fallback =
            || SolveError::Subdivide(rejected("Periodic bridge requires transient integration"));
        let old = &self.accepted;
        let mut out = old.clone();
        let mut time = old.time_seconds;
        let mut x = vec![0.0; self.layout.size];
        let mut temperatures: Vec<_> = self
            .branches
            .iter()
            .zip(&old.operating_point.branches)
            .map(|(b, p)| {
                b.element
                    .thermal_node()
                    .map_or(0.0, |(_, j)| p.local_values[j])
            })
            .collect();
        let phases = self.phases_after(old, end - time).await?;
        let mut index = ((time - r.origin) / r.step).floor() as u64;
        while time < end {
            checkpoint().await;
            let left = r.origin + index as f64 * r.step;
            let right = r.origin + (index + 1) as f64 * r.step;
            if right <= time {
                index += 1;
                continue;
            }
            let next = end.min(right);
            let h = next - time;
            let a = ((time - left) / (right - left)).clamp(0.0, 1.0);
            let b = ((next - left) / (right - left)).clamp(a, 1.0);
            let slot = index as usize % BINS;
            let bin = &r.previous[slot];
            let before = &r.previous[(slot + BINS - 1) % BINS].endpoint;
            let after = &bin.endpoint;
            let coordinate = |row: Option<usize>, fraction: f64| {
                row.map_or(0.0, |j| before[j] + fraction * (after[j] - before[j]))
            };
            let mut signals = Vec::with_capacity(out.sampler.channels.len());
            for ch in &out.sampler.channels {
                let v = |f| {
                    coordinate(self.layout.rows[&ch.channel.positive], f)
                        - coordinate(self.layout.rows[&ch.channel.negative], f)
                };
                signals.push((v(a), v(b) - v(a), 0.0));
            }
            out.sampler
                .polynomial_interval(time, next, &signals)
                .await?;
            for (i, (branch, sum)) in self.branches.iter().zip(bin.moments.iter()).enumerate() {
                let map = &self.layout.mappings[i];
                let voltage = |f| coordinate(map[0], f) - coordinate(map[1], f);
                let current = |f| coordinate(map[2], f);
                let weight = h / r.step;
                let m = &mut out.measurements.branches[i];
                let full = a == 0.0 && b == 1.0;
                let (v0, v1, i0, i1) = (voltage(a), voltage(b), current(a), current(b));
                let square = |l: f64, r: f64| (l * l + l * r + r * r) / 3.0;
                if full {
                    m.voltage_seconds += sum.volts * weight;
                    m.current_seconds += sum.amps * weight;
                    m.voltage_squared_seconds += sum.square_volts * weight;
                    m.current_squared_seconds += sum.square_amps * weight;
                } else {
                    m.voltage_seconds += h * 0.5 * (v0 + v1);
                    m.current_seconds += h * 0.5 * (i0 + i1);
                    m.voltage_squared_seconds += h * square(v0, v1);
                    m.current_squared_seconds += h * square(i0, i1);
                }
                m.peak_voltage = m.peak_voltage.max(if full {
                    sum.peak_volts
                } else {
                    v0.abs().max(v1.abs())
                });
                m.peak_current = m.peak_current.max(if full {
                    sum.peak_amps
                } else {
                    i0.abs().max(i1.abs())
                });
                m.periodicity.integrate(v0, v1, h)?;
                m.torque_seconds += sum.torque * weight;
                let (abs, ret) = (sum.absorbed * weight, sum.returned * weight);
                let mut loss = sum.dissipated * weight;
                if let Some((model, row)) = branch.element.thermal_node() {
                    let theta = temperatures[i];
                    let capacity = model.heat_capacity_joules_per_kelvin;
                    let cooling = model.conductance_watts_per_kelvin;
                    let upper = theta + h * sum.peak_volts * sum.peak_amps / capacity;
                    if model
                        .trip_kelvin
                        .is_some_and(|t| model.ambient_kelvin + upper >= t)
                    {
                        return Err(fallback());
                    }
                    let net = (abs - ret) / h;
                    let change =
                        (net - cooling * theta) * (-(-h * cooling / capacity).exp_m1()) / cooling;
                    temperatures[i] += change;
                    loss = (abs - ret - capacity * change).max(0.0);
                    if temperatures[i] < 0.0
                        || (model.coefficient_per_kelvin
                            * (temperatures[i] - coordinate(map[row], b)))
                        .abs()
                            > 0.002
                    {
                        return Err(fallback());
                    }
                }
                m.absorbed_joules += abs;
                m.returned_joules += ret;
                m.dissipated_joules += loss;
                m.total_absorbed_joules += abs;
                m.total_returned_joules += ret;
                m.total_dissipated_joules += loss;
                out.energy.dissipated_joules += loss;
                if matches!(branch.element, Element::AcShaft { .. }) {
                    out.energy.source_supplied_joules += ret;
                    out.energy.source_absorbed_joules += abs;
                }
            }
            if next == end {
                for (j, v) in x.iter_mut().enumerate() {
                    *v = coordinate(Some(j), b);
                }
            }
            time = next;
            index += 1;
        }
        // Restore the algebraic endpoint from the predicted charge and flux. This also
        // applies the actual hot resistances before a subsequent topology edit.
        let mut storage = InitialConditions::new();
        for (i, branch) in self.branches.iter().enumerate() {
            if let Some((_, row)) = branch.element.thermal_node() {
                x[self.layout.mappings[i][row].unwrap()] = temperatures[i];
            }
            let values = self.layout.local(i, &x);
            if let Some((state, _, _)) =
                branch
                    .element
                    .transfer_storage(Some((&branch.element, &values)), false, None)?
            {
                storage.insert(branch.id, state);
            }
        }
        let initialized = Self::initialize_at(
            self.branches.as_ref().clone(),
            Some(&storage),
            end,
            &phases,
            None,
            Some(self.layout.clone()),
        )
        .map_err(|_| fallback())?;
        let point = initialized.accepted.operating_point;
        for (i, p) in point.branches.iter().enumerate() {
            let values = self.layout.local(i, &x);
            if !close(p.voltage, values[0] - values[1], 0.005) || !close(p.current, values[2], 5e-7)
            {
                return Err(fallback());
            }
        }
        out.energy.stored_joules = point.branches.iter().map(|p| p.stored_joules).sum();
        let electrical: f64 = self
            .branches
            .iter()
            .zip(&point.branches)
            .filter(|(b, _)| b.element.thermal_node().is_none())
            .map(|(_, p)| p.stored_joules)
            .sum();
        if !out.energy.is_finite()
            || (out.energy.balance_residual_joules() - r.qualified_residual).abs()
                > accuracy.energy + accuracy.relative * electrical
        {
            return Err(fallback());
        }
        out.operating_point = point;
        out.source_phases = phases;
        out.time_seconds = end;
        Ok(Trial::single(out, 0.0))
    }
}
