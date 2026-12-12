//! Accepted phase intervals for a periodically driven rectifier domain. Integrals
//! are measured between phase boundaries on the transient trajectory.
use super::*;
use crate::observation::BranchMoments;
use crate::solver::{SolveError, cooperative::checkpoint};
use std::sync::{Arc, OnceLock};

const BINS: usize = 512;


fn extended_junctions_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("EM_PERIODIC_JUNCTIONS").as_deref() == Ok("1"))
}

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
    junction_regions: u8,
    last_region: u8,
    transitions: u32,
}

impl Moments {
    fn observe_junction(&mut self, element: &Element, voltage: f64) {
        // Record which parts of the original junction law the accepted trajectory
        // visits. Nearly equal averages can hide a different commutation pattern.
        let region = match element {
            Element::Rectifier(m) if voltage <= -(m.knee_volts + 0.04) => 4,
            Element::Rectifier(_) | Element::Diode { .. } if voltage > 0.0 => 2,
            Element::Rectifier(_) | Element::Diode { .. } => 1,
            _ => return,
        };
        if self.last_region != 0 && self.last_region != region {
            self.transitions += 1;
        }
        self.last_region = region;
        self.junction_regions |= region;
    }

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
        self.junction_regions == old.junction_regions
            && self.last_region == old.last_region
            && self.transitions == old.transitions
            && close(self.volts, old.volts, 0.002 * h)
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
    seconds: f64,
    endpoint: Vec<f64>,
    moments: Arc<Vec<Moments>>,
    storage: Vec<f64>,
}

impl Recording {
    fn boundary(&self, index: u64) -> f64 {
        self.origin + index as f64 * self.step
    }

    fn last_bin(&self, t: f64) -> u64 {
        let index = ((t - self.origin) / self.step).floor() as u64;
        if self.boundary(index) > t {
            index.saturating_sub(1)
        } else if self.boundary(index + 1) <= t {
            index + 1
        } else { index }
    }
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

    pub(crate) fn cycle_boundary(&self, end: f64) -> f64 {
        let Some(r) = &self.qualification.bridge.recording else { return end };
        if !r.verified || self.accepted.time_seconds != r.boundary(r.index) {
            return end.min(r.boundary(r.index + 1));
        }
        let last = r.boundary(r.last_bin(end));
        if last > self.accepted.time_seconds { last } else { end }
    }

    pub(super) fn whole_cycle_bins(&self, end: f64) -> bool {
        self.qualification.bridge.recording.as_ref().is_some_and(|r| {
            r.verified && self.accepted.time_seconds == r.boundary(r.index)
                && r.boundary(r.last_bin(end)) == end
        })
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
                    Element::Diode { .. } if extended_junctions_enabled() => junction = true,
                    Element::SineVoltageSource { .. } if !extended_junctions_enabled() => return,
                    Element::AcShaft { .. } | Element::SineVoltageSource { .. } => {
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
        if r.verified && self.accepted.time_seconds == r.boundary(r.index) {
            let last = r.last_bin(next.time_seconds);
            if next.time_seconds == r.boundary(last) {
                r.index = last;
                return;
            }
        }
        for (i, (sum, m)) in Arc::make_mut(&mut r.sums)
            .iter_mut()
            .zip(&next.measurements.branches)
            .enumerate()
        {
            sum.append(m);
            let element = &self.branches[i].element;
            sum.observe_junction(element, self.accepted.operating_point.branches[i].voltage);
            sum.observe_junction(element, next.operating_point.branches[i].voltage);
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
        let seconds = next.time_seconds - (r.origin + r.index as f64 * r.step);
        let bin = Arc::new(Bin { seconds, endpoint, moments, storage });
        let slot = r.index as usize % BINS;
        r.index += 1;
        let agrees = |a: &Bin, b: &Bin| {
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
        };
        if r.verified {
            // Both parts of this bin came from accepted transient steps, possibly
            // in separate requests. Check their combined trajectory before replay resumes.
            if !agrees(&bin, &r.previous[slot]) {
                *history = History::default();
            }
            return;
        }
        Arc::make_mut(&mut r.current).push(bin);
        // Three stable complete cycles are followed by one independently solved phase bin.
        let verifying_prefix = r.consecutive >= 3;
        if !verifying_prefix && r.current.len() != BINS { return; }
        let passed = r.current.iter().zip(r.previous.iter()).all(|(a, b)| agrees(a, b));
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
        let fallback = || {
            SolveError::Subdivide(rejected("Periodic bridge requires transient integration"))
        };
        let old = &self.accepted;
        // Peaks and directional energy are recorded for complete bins. Neither is
        // recoverable for a partial interval from those totals and two endpoints.
        if !self.whole_cycle_bins(end) { return Err(fallback()); }
        if !old.sampler.channels.is_empty() { return Err(fallback()); }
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
        let mut index = r.index;
        while time < end {
            checkpoint().await;
            let left = r.origin + index as f64 * r.step;
            let right = r.origin + (index + 1) as f64 * r.step;
            let next = end.min(right);
            let h = next - time;
            if time != left || next != right || h <= 0.0 { return Err(fallback()); }
            let slot = index as usize % BINS;
            let bin = &r.previous[slot];
            let before = &r.previous[(slot + BINS - 1) % BINS].endpoint;
            let after = &bin.endpoint;
            let coordinate = |row: Option<usize>, fraction: f64| {
                row.map_or(0.0, |j| before[j] + fraction * (after[j] - before[j]))
            };
            for (i, (branch, sum)) in self.branches.iter().zip(bin.moments.iter()).enumerate() {
                let map = &self.layout.mappings[i];
                let voltage = |f| coordinate(map[0], f) - coordinate(map[1], f);
                let weight = h / bin.seconds;
                let m = &mut out.measurements.branches[i];
                m.voltage_seconds += sum.volts * weight;
                m.current_seconds += sum.amps * weight;
                m.voltage_squared_seconds += sum.square_volts * weight;
                m.current_squared_seconds += sum.square_amps * weight;
                m.peak_voltage = m.peak_voltage.max(sum.peak_volts);
                m.peak_current = m.peak_current.max(sum.peak_amps);
                m.periodicity.integrate(voltage(0.0), voltage(1.0), h)?;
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
                    // Positive absorbed power bounds heating from above. Free cooling
                    // bounds the temperature from below throughout this interval.
                    let lower = theta * (-h * cooling / capacity).exp();
                    let reference = [coordinate(map[row], 0.0), coordinate(map[row], 1.0)];
                    let drift = (upper - reference[0].min(reference[1])).abs()
                        .max((lower - reference[0].max(reference[1])).abs());
                    if !temperatures[i].is_finite() || temperatures[i] < 0.0
                        || !drift.is_finite() || model.coefficient_per_kelvin * drift > 0.002 {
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
                if matches!(branch.element, Element::AcShaft { .. } | Element::SineVoltageSource { .. }) {
                    out.energy.source_supplied_joules += ret;
                    out.energy.source_absorbed_joules += abs;
                }
            }
            if next == end {
                for (j, v) in x.iter_mut().enumerate() {
                    *v = after[j];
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
