//! Compute readings, energy and waveforms over accepted time windows. Represent missing readings
//! explicitly.

use crate::{model::element::rejected, solver::dc::BranchOperatingPoint};
use em_protocol::contract::{Diagnostic, Reading};

pub mod periodicity;
pub mod waveform;

/// Only game meters keep a sub-ULP carry across windows. Physical work and the
/// snapshot remain f64 joules. Q64.64 has an exact binary conversion factor.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct MeterCounter {
    units: i128,
    fraction: f64,
}

impl MeterCounter {
    const SCALE: f64 = (1_u128 << 64) as f64;

    fn joules(self) -> f64 {
        (self.units as f64 + self.fraction) / Self::SCALE
    }

    fn add(&mut self, joules: f64) -> Option<()> {
        let scaled = joules * Self::SCALE;
        if !(0.0..i128::MAX as f64).contains(&scaled) {
            return None;
        }
        let fraction = self.fraction + scaled.fract();
        self.units = self
            .units
            .checked_add(scaled as i128)?
            .checked_add(fraction as i128)?;
        self.fraction = fraction.fract();
        Some(())
    }
}

/// Use the backward Euler ledger's endpoint quadrature. Peaks are maxima among accepted samples.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BranchMoments {
    // Trial-local sequence of junction regions visited by port stages.
    // Never included in wire observations or snapshot fields.
    pub(crate) commutations: u64,
    /// Optional benchmark receiver lock-in (clock, cosine integral, sine integral).
    pub pilot_quadrature: Option<[f64; 3]>,
    pub torque_seconds: f64,
    pub voltage_seconds: f64,
    pub current_seconds: f64,
    pub voltage_squared_seconds: f64,
    pub current_squared_seconds: f64,
    pub peak_voltage: f64,
    pub peak_current: f64,
    pub absorbed_joules: f64,
    pub returned_joules: f64,
    pub dissipated_joules: f64,
    pub total_absorbed_joules: f64,
    pub total_returned_joules: f64,
    pub total_dissipated_joules: f64,
    pub periodicity: periodicity::Periodicity,
}

impl BranchMoments {
    pub fn fields(&self) -> [f64; 12] {
        [
            self.voltage_seconds,
            self.current_seconds,
            self.voltage_squared_seconds,
            self.current_squared_seconds,
            self.peak_voltage,
            self.peak_current,
            self.absorbed_joules,
            self.returned_joules,
            self.dissipated_joules,
            self.total_absorbed_joules,
            self.total_returned_joules,
            self.total_dissipated_joules,
        ]
    }

    pub fn from_fields(v: [f64; 12], duration: f64) -> Result<Self, Diagnostic> {
        if v.iter().any(|x| !x.is_finite())
            || v[2..].iter().any(|x| *x < 0.0)
            || !duration.is_finite()
            || duration < 0.0
            || (duration == 0.0 && v[..9].iter().any(|x| *x != 0.0))
            || (0..3).any(|i| v[6 + i] > v[9 + i])
        {
            return Err(rejected("Invalid observation moments"));
        }
        if duration > 0.0 {
            for (sum, square, peak) in [(v[0], v[2], v[4]), (v[1], v[3], v[5])] {
                let mean = sum / duration;
                let rms = (square / duration).sqrt();
                if !mean.is_finite()
                    || !rms.is_finite()
                    || mean.abs() > rms + 1e-10 * rms.max(1.0)
                    || rms > peak + 1e-10 * peak.max(1.0)
                {
                    return Err(rejected("Observation moments violate mean/RMS/peak bounds"));
                }
            }
        }
        Ok(Self {
            commutations: 0,
            pilot_quadrature: None,
            torque_seconds: 0.0,
            voltage_seconds: v[0],
            current_seconds: v[1],
            voltage_squared_seconds: v[2],
            current_squared_seconds: v[3],
            peak_voltage: v[4],
            peak_current: v[5],
            absorbed_joules: v[6],
            returned_joules: v[7],
            dissipated_joules: v[8],
            total_absorbed_joules: v[9],
            total_returned_joules: v[10],
            total_dissipated_joules: v[11],
            periodicity: periodicity::Periodicity::default(),
        })
    }

    pub(crate) fn seed_meter(&self, counters: &mut [MeterCounter; 3]) -> bool {
        for (counter, &base) in counters.iter_mut().zip(&self.fields()[9..]) {
            if counter.joules() != base {
                *counter = MeterCounter::default();
                if counter.add(base).is_none() {
                    return false;
                }
            }
        }
        true
    }

    pub(crate) fn finish_meter(&mut self, counters: &mut [MeterCounter; 3]) -> bool {
        let mut next = *counters;
        for (counter, &increment) in next.iter_mut().zip(&self.fields()[6..9]) {
            if counter.add(increment).is_none() {
                return false;
            }
        }
        *counters = next;
        [
            self.total_absorbed_joules,
            self.total_returned_joules,
            self.total_dissipated_joules,
        ] = next.map(MeterCounter::joules);
        true
    }

    fn fresh_window(&self) -> Self {
        Self {
            pilot_quadrature: self.pilot_quadrature.map(|[time, ..]| [time, 0.0, 0.0]),
            periodicity: self.periodicity,
            total_absorbed_joules: self.total_absorbed_joules,
            total_returned_joules: self.total_returned_joules,
            total_dissipated_joules: self.total_dissipated_joules,
            ..Self::default()
        }
    }

    pub(crate) fn integrate(
        &mut self,
        before: &BranchOperatingPoint,
        after: &BranchOperatingPoint,
        h: f64,
    ) -> Result<(), Diagnostic> {
        self.integrate_stage(before, after, h, h, None)
    }

    pub(crate) fn integrate_stage(
        &mut self,
        before: &BranchOperatingPoint,
        after: &BranchOperatingPoint,
        h: f64,
        physical_seconds: f64,
        work: Option<(f64, f64)>,
    ) -> Result<(), Diagnostic> {
        self.accumulate_sample::<true>(
            [before.voltage, before.current],
            [after.voltage, after.current],
            h,
            physical_seconds,
            after.observed_watts,
            after.dissipated_watts,
            work,
        )?;
        self.validate_moments()
    }

    pub(crate) fn integrate_constant(
        &mut self,
        point: &BranchOperatingPoint,
        signal: [f32; 2],
        seconds: f64,
    ) -> Result<(), Diagnostic> {
        let signal = signal.map(f64::from);
        self.accumulate_sample::<true>(
            signal,
            signal,
            seconds,
            seconds,
            point.observed_watts,
            point.dissipated_watts,
            None,
        )?;
        self.validate_moments()
    }

    /// Time advances by the stage spacing, whereas moments and work use quadrature weights.
    #[inline]
    pub(crate) fn accumulate_sample<const SAMPLE_PEAKS: bool>(
        &mut self,
        [old_voltage, old_current]: [f64; 2],
        [voltage, current]: [f64; 2],
        h: f64,
        physical_seconds: f64,
        observed_watts: f64,
        dissipated_watts: f64,
        work: Option<(f64, f64)>,
    ) -> Result<(), Diagnostic> {
        if let Some([time, cosine, sine]) = &mut self.pilot_quadrature {
            let start = *time;
            *time += physical_seconds;
            // Clip the stage quadrature weight at the measurement window start.
            if *time > 0.01 && physical_seconds > 0.0 {
                let weight = h * ((*time - start.max(0.01)) / physical_seconds);
                let (s, c) = (std::f64::consts::TAU * 50.0 * *time).sin_cos();
                *cosine += weight * voltage * c;
                *sine += weight * voltage * s;
            }
        }
        self.periodicity
            .integrate(old_voltage, voltage, physical_seconds)?;
        self.voltage_seconds += h * voltage;
        self.current_seconds += h * current;
        self.voltage_squared_seconds += h * voltage * voltage;
        self.current_squared_seconds += h * current * current;
        if SAMPLE_PEAKS {
            self.peak_voltage = self.peak_voltage.max(old_voltage.abs()).max(voltage.abs());
            self.peak_current = self.peak_current.max(old_current.abs()).max(current.abs());
        }
        let (absorbed, returned) =
            work.unwrap_or_else(|| (h * observed_watts.max(0.0), h * (-observed_watts).max(0.0)));
        self.record_work(absorbed, returned, h * dissipated_watts);
        Ok(())
    }

    pub(crate) fn validate_moments(&self) -> Result<(), Diagnostic> {
        if self.fields().iter().any(|v| !v.is_finite()) || !self.torque_seconds.is_finite() {
            return Err(rejected("Non-finite observation candidate"));
        }
        Ok(())
    }

    /// Directional work and heat in joules, including analytically integrated windows.
    pub(crate) fn record_work(&mut self, absorbed: f64, returned: f64, dissipated: f64) {
        self.absorbed_joules += absorbed;
        self.returned_joules += returned;
        self.dissipated_joules += dissipated;
        self.total_absorbed_joules += absorbed;
        self.total_returned_joules += returned;
        self.total_dissipated_joules += dissipated;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Measurements {
    pub window_start: f64,
    /// Return observations in the operating point's stable branch order.
    pub branches: Vec<BranchMoments>,
}

impl Measurements {
    pub fn new(time: f64, count: usize) -> Self {
        Self {
            window_start: time,
            branches: vec![BranchMoments::default(); count],
        }
    }

    /// Start a trial without copying the previous window's integrals and peaks.
    pub(crate) fn trial_window(&self, time: f64) -> Self {
        Self {
            window_start: time,
            branches: self
                .branches
                .iter()
                .map(BranchMoments::fresh_window)
                .collect(),
        }
    }

    pub fn reset_window(&mut self, time: f64) {
        self.window_start = time;
        self.branches.iter_mut().for_each(|m| *m = m.fresh_window());
    }

    /// Join adjacent windows on one trajectory. The trial seed already includes prefix lifetime
    /// totals and frequency history.
    pub(crate) fn prepend_window(&mut self, prefix: &Self) -> Result<(), Diagnostic> {
        self.window_start = prefix.window_start;
        for (next, old) in self.branches.iter_mut().zip(&prefix.branches) {
            if let (Some(next), Some(old)) = (&mut next.pilot_quadrature, old.pilot_quadrature) {
                next[1] += old[1];
                next[2] += old[2];
            }
            // record_cycle_step has consumed the staged sequence. Keep only
            // physical readings in accepted and restored state.
            next.commutations = 0;
            next.torque_seconds += old.torque_seconds;
            next.voltage_seconds += old.voltage_seconds;
            next.current_seconds += old.current_seconds;
            next.voltage_squared_seconds += old.voltage_squared_seconds;
            next.current_squared_seconds += old.current_squared_seconds;
            next.peak_voltage = next.peak_voltage.max(old.peak_voltage);
            next.peak_current = next.peak_current.max(old.peak_current);
            next.absorbed_joules += old.absorbed_joules;
            next.returned_joules += old.returned_joules;
            next.dissipated_joules += old.dissipated_joules;
            // Different summation orders can round a window total slightly above the lifetime
            // total for the same interval.
            next.total_absorbed_joules = next.total_absorbed_joules.max(next.absorbed_joules);
            next.total_returned_joules = next.total_returned_joules.max(next.returned_joules);
            next.total_dissipated_joules = next.total_dissipated_joules.max(next.dissipated_joules);
            if !next.torque_seconds.is_finite() || next.fields().iter().any(|v| !v.is_finite()) {
                return Err(rejected("Non-finite merged observation window"));
            }
        }
        Ok(())
    }

    pub fn readings(
        &self,
        end: f64,
        points: &[BranchOperatingPoint],
    ) -> Result<Vec<Reading>, Diagnostic> {
        let duration = end - self.window_start;
        if duration <= 0.0 || self.branches.len() != points.len() {
            return Err(rejected("No accepted measurement window"));
        }
        self.branches
            .iter()
            .zip(points)
            .map(|(m, p)| {
                BranchMoments::from_fields(m.fields(), duration)?;
                Ok(Reading {
                    source: em_protocol::contract::ReadingSource::Branch,
                    branch: p.id,
                    window_start: self.window_start,
                    window_end: end,
                    end_voltage: p.voltage,
                    end_current: p.current,
                    mean_voltage: m.voltage_seconds / duration,
                    rms_voltage: (m.voltage_squared_seconds / duration).sqrt(),
                    peak_voltage: m.peak_voltage,
                    mean_current: m.current_seconds / duration,
                    rms_current: (m.current_squared_seconds / duration).sqrt(),
                    peak_current: m.peak_current,
                    active_power: (m.absorbed_joules - m.returned_joules) / duration,
                    absorbed_energy: m.absorbed_joules,
                    returned_energy: m.returned_joules,
                    dissipated_energy: m.dissipated_joules,
                    frequency: m.periodicity.reading(duration).map(|r| r.0),
                    phase: m.periodicity.reading(duration).map(|r| r.1),
                    temperature_kelvin: None,
                    torque_newton_metres: None,
                    total_absorbed_energy: m.total_absorbed_joules,
                    total_returned_energy: m.total_returned_joules,
                    total_dissipated_energy: m.total_dissipated_joules,
                })
            })
            .collect()
    }
}

/// Electrical energy is recorded in joules. Heat leaves the electrical boundary as dissipation.
/// Backward Euler damping is accounted for separately.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EnergyLedger {
    pub initial_stored_joules: f64,
    pub stored_joules: f64,
    /// Sum work from all prescribed power boundaries, including shafts. Branch identities and
    /// lifetime moments retain the source of each contribution.
    pub source_supplied_joules: f64,
    pub source_absorbed_joules: f64,
    pub dissipated_joules: f64,
    pub numerical_damping_joules: f64,
    /// Signed work done on the system by a parameter edit at fixed charge or flux.
    pub parameter_work_joules: f64,
    /// Energy carried out of the system by explicit removal of a storage element.
    pub removed_joules: f64,
}

impl EnergyLedger {
    /// Use the same ordering as branch work. Energy returned by a source enters the circuit.
    pub(crate) fn record_external_work(&mut self, absorbed_joules: f64, returned_joules: f64) {
        self.source_absorbed_joules += absorbed_joules;
        self.source_supplied_joules += returned_joules;
    }

    pub(crate) fn integrate_external_power(&mut self, watts: f64, seconds: f64) {
        self.record_external_work(seconds * watts.max(0.0), seconds * (-watts).max(0.0));
    }

    pub fn balance_residual_joules(&self) -> f64 {
        self.source_supplied_joules - self.source_absorbed_joules + self.parameter_work_joules
            - (self.stored_joules - self.initial_stored_joules)
            - self.dissipated_joules
            - self.numerical_damping_joules
            - self.removed_joules
    }

    pub(crate) fn is_finite(&self) -> bool {
        [
            self.initial_stored_joules,
            self.stored_joules,
            self.source_supplied_joules,
            self.source_absorbed_joules,
            self.dissipated_joules,
            self.numerical_damping_joules,
            self.parameter_work_joules,
            self.removed_joules,
            self.balance_residual_joules(),
        ]
        .iter()
        .all(|v| v.is_finite())
    }
}
