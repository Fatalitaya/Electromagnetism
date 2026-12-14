//! Superpose commensurate linear steady-state solutions. Keep the original transient
//! whenever the accepted state has a homogeneous component or a waveform is requested.
use super::*;
use std::sync::Arc;

pub(super) struct Spectrum {
    tones: Vec<(usize, Arc<Response>)>,
    highest: usize,
}

impl Spectrum {
    pub(super) fn first_response(&self) -> &Arc<Response> {
        &self.tones[0].1
    }

    pub(super) async fn compile(c: &TransientCircuit) -> Result<Self, &'static str> {
        if radau::reference_replay() {
            return Err("reference-transient");
        }
        if c.layout.size > 128
            || !c.branches.iter().all(|b| {
                matches!(
                    b.element,
                    Element::SineVoltageSource { offset: 0.0, .. }
                        | Element::Resistor { .. }
                        | Element::Inductor { .. }
                        | Element::Capacitor { .. }
                )
            })
        {
            return Err("multi-harmonic-devices");
        }
        let mut sources: Vec<_> = c
            .branches
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.element.source_clock().map(|(hz, _)| (hz, i)))
            .collect();
        sources.sort_by(|a, b| a.0.total_cmp(&b.0));
        sources.dedup_by(|a, b| a.0 == b.0);
        // The lowest supplied frequency need not be the fundamental
        // (e.g. 50 and 60 Hz). Require exact commensurability so that phase
        // cannot drift across cached windows. Bound the cost of root finding.
        let lowest = sources.first().ok_or("missing-clock")?.0;
        let base_hz = (1..=8)
            .map(|divisor| lowest / f64::from(divisor))
            .find(|&base| {
                base >= 1.0
                    && sources.iter().all(|(hz, _)| {
                        let order = (hz / base).round();
                        (1.0..=8.0).contains(&order) && base * order == *hz
                    })
            })
            .ok_or("unrelated-clocks")?;
        let mut tones = Vec::new();
        for (hz, index) in sources {
            let response = Response::compile(c, index, hz, true, true)
                .await
                .map_err(|_| "response-solve")?;
            tones.push(((hz / base_hz).round() as usize, response));
        }
        Ok(Self {
            highest: tones.last().unwrap().0,
            tones,
        })
    }

    fn wave(&self, c: &TransientCircuit, mut pick: impl FnMut(&Response) -> Phasor) -> Wave {
        let mut terms = vec![Phasor::default(); self.highest + 1];
        for (order, response) in &self.tones {
            let (s, co) =
                c.accepted.source_phases[&c.branches[response.source].clock_id()].sin_cos();
            let z = pick(response);
            terms[*order] = Phasor {
                real: z.real * co - z.imaginary * s,
                imaginary: z.real * s + z.imaginary * co,
            };
        }
        Wave(terms)
    }

    pub(super) fn eligible(&self, c: &TransientCircuit) -> bool {
        c.accepted.sampler.channels.is_empty()
            && c.branches.iter().enumerate().all(|(i, _)| {
                let p = &c.accepted.operating_point.branches[i];
                (0..3).all(|j| {
                    self.wave(c, |r| r.waves[i].local[j])
                        .matches_initial(p.local_values[j])
                })
            })
    }

    pub(super) async fn trial(
        &self,
        c: &TransientCircuit,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Option<Trial>, SolveError> {
        if !self.eligible(c) {
            return Ok(None);
        }
        let omega = self.first_response().omega / self.tones[0].0 as f64;
        let old = &c.accepted;
        let dt = end - old.time_seconds;
        let span = dt * omega;
        if !(span > 0.0 && span * self.highest as f64 <= 32.0 * TAU) {
            return Ok(None);
        }
        let mut candidate = old.clone();
        let mut x = Vec::with_capacity(c.layout.size);
        for row in 0..c.layout.size {
            x.push(self.wave(c, |r| r.values[row]).at(span));
        }
        for (i, b) in c.branches.iter().enumerate() {
            checkpoint().await;
            let v = self.wave(c, |r| r.waves[i].voltage);
            let current = self.wave(c, |r| r.waves[i].local[2]);
            let power = v.product(&current);
            let tolerance = accuracy.energy / c.branches.len() as f64;
            let Some((absorbed, returned)) = power.directional(span, omega, tolerance) else {
                return Ok(None);
            };
            let m = &mut candidate.measurements.branches[i];
            let Some(v_peak) = v.peak(span, 0.01 * accuracy.voltage) else {
                return Ok(None);
            };
            let Some(i_peak) = current.peak(span, 0.01 * accuracy.current) else {
                return Ok(None);
            };
            m.peak_voltage = m.peak_voltage.max(v_peak);
            m.peak_current = m.peak_current.max(i_peak);
            m.voltage_seconds += v.integral(0.0, span) / omega;
            m.current_seconds += current.integral(0.0, span) / omega;
            m.voltage_squared_seconds += (v.product(&v).integral(0.0, span) / omega).max(0.0);
            m.current_squared_seconds +=
                (current.product(&current).integral(0.0, span) / omega).max(0.0);
            m.absorbed_joules += absorbed;
            m.total_absorbed_joules += absorbed;
            m.returned_joules += returned;
            m.total_returned_joules += returned;
            if matches!(b.element, Element::Resistor { .. }) {
                m.dissipated_joules += absorbed;
                m.total_dissipated_joules += absorbed;
                candidate.energy.dissipated_joules += absorbed;
            } else if matches!(b.element, Element::SineVoltageSource { .. }) {
                candidate.energy.source_absorbed_joules += absorbed;
                candidate.energy.source_supplied_joules += returned;
            }
            let slices = (span * self.highest as f64 * 32.0 / TAU).ceil().max(1.0) as usize;
            let mut prev = v.at(0.0);
            for j in 1..=slices {
                let next = v.at(span * j as f64 / slices as f64);
                m.periodicity.integrate(prev, next, dt / slices as f64)?;
                prev = next;
            }
            if m.fields().iter().any(|x| !x.is_finite()) {
                return Ok(None);
            }
        }
        candidate.operating_point = dc::point(&c.branches, end, &c.layout, &x).await?.into();
        candidate.energy.stored_joules = candidate
            .operating_point
            .branches
            .iter()
            .map(|p| p.stored_joules)
            .sum();
        let residual =
            candidate.energy.balance_residual_joules() - old.energy.balance_residual_joules();
        if !candidate.energy.is_finite() || residual.abs() > accuracy.energy {
            return Ok(None);
        }
        candidate.time_seconds = end;
        candidate.source_phases = c.phases_after(old, dt).await?;
        Ok(Some(Trial::single(candidate, 0.0)))
    }
}

// Real periodic signal in peak-amplitude exp(+j k theta) coordinates, including DC.
struct Wave(Vec<Phasor>);

impl Wave {
    fn at(&self, phase: f64) -> f64 {
        self.0
            .iter()
            .enumerate()
            .map(|(k, z)| z.at((k as f64 * phase).sin_cos()))
            .sum()
    }

    fn matches_initial(&self, value: f64) -> bool {
        let scale = self.0.iter().map(|p| p.peak()).sum::<f64>();
        (value - self.at(0.0)).abs() <= 1024.0 * f64::EPSILON * (1.0 + scale)
    }

    fn integral(&self, lo: f64, hi: f64) -> f64 {
        let width = hi - lo;
        let mid = lo + width * 0.5;
        self.0[0].real * width
            + self.0[1..]
                .iter()
                .enumerate()
                .map(|(index, z)| {
                    let k = (index + 1) as f64;
                    z.at((k * mid).sin_cos()) * (2.0 * (0.5 * k * width).sin() / k)
                })
                .sum::<f64>()
    }

    fn product(&self, other: &Self) -> Self {
        let mut terms = vec![Phasor::default(); self.0.len() + other.0.len() - 1];
        for (k, a) in self.0.iter().enumerate() {
            for (j, b) in other.0.iter().enumerate() {
                let sum = &mut terms[k + j];
                sum.real += 0.5 * (a.real * b.real - a.imaginary * b.imaginary);
                sum.imaginary += 0.5 * (a.real * b.imaginary + a.imaginary * b.real);
                let difference = &mut terms[k.abs_diff(j)];
                difference.real += 0.5 * (a.real * b.real + a.imaginary * b.imaginary);
                if k != j {
                    let sign = if k > j { 1.0 } else { -1.0 };
                    difference.imaginary +=
                        sign * 0.5 * (a.imaginary * b.real - a.real * b.imaginary);
                }
            }
        }
        Self(terms)
    }

    fn curvature(&self) -> f64 {
        self.0
            .iter()
            .enumerate()
            .map(|(k, z)| (k * k) as f64 * z.peak())
            .sum()
    }

    fn peak(&self, span: f64, tolerance: f64) -> Option<f64> {
        let curvature = self.curvature();
        let mut stack = vec![(0.0, span, self.at(0.0).abs(), self.at(span).abs())];
        let mut peak = 0.0_f64;
        for _ in 0..8192 {
            let Some((a, b, left, right)) = stack.pop() else {
                return Some(peak);
            };
            peak = peak.max(left).max(right);
            let width = b - a;
            // Linear interpolation differs from the signal by at most max|f''| * width^2 / 8.
            if left.max(right) + curvature * width * width / 8.0 <= peak + tolerance {
                continue;
            }
            let mid = a + 0.5 * width;
            if mid == a || mid == b {
                return None;
            }
            let value = self.at(mid).abs();
            stack.push((a, mid, left, value));
            stack.push((mid, b, value, right));
        }
        None
    }

    fn directional(&self, span: f64, omega: f64, tolerance: f64) -> Option<(f64, f64)> {
        let curvature = self.curvature();
        let mut stack = vec![(0.0, span, self.at(0.0), self.at(span))];
        let (mut absorbed, mut returned) = (0.0, 0.0);
        for _ in 0..8192 {
            let Some((a, b, left, right)) = stack.pop() else {
                return Some((absorbed, returned));
            };
            let width = b - a;
            let error = curvature * width * width / 8.0;
            let min = left.min(right) - error;
            let max = left.max(right) + error;
            if min >= 0.0 || max <= 0.0 || max.min(-min) <= tolerance * omega / span {
                let work = self.integral(a, b) / omega;
                if !work.is_finite() {
                    return None;
                }
                absorbed += work.max(0.0);
                returned += (-work).max(0.0);
                continue;
            }
            let mid = a + width * 0.5;
            if mid == a || mid == b {
                return None;
            }
            let value = self.at(mid);
            stack.push((a, mid, left, value));
            stack.push((mid, b, value, right));
        }
        None
    }
}
