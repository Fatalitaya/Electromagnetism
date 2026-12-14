//! Reconstruct a damped mode plus the slow Radau polynomial. The two
//! network solves supply the slow curvature independently of the mode.
use super::*;

#[derive(Clone, Copy, Default)]
pub(in crate::solver::transient) struct Signal {
    pub(in crate::solver::transient) mean: f64,
    pub(in crate::solver::transient) square: f64,
    pub(in crate::solver::transient) peak: f64,
}

#[derive(Clone, Copy, Default)]
pub(in crate::solver::transient) struct Record {
    pub(in crate::solver::transient) low: [Signal; 2],
    pub(in crate::solver::transient) high: [Signal; 2],
    pub(in crate::solver::transient) work: Option<[(f64, f64); 2]>,
}

#[derive(Clone, Copy)]
struct Sample {
    t: f64,
    c: f64,
    s: f64,
    current: f64,
}
impl Sample {
    fn at(theta: f64, decay: f64, t: f64) -> Self {
        let (s, c) = (theta * t).sin_cos();
        let gain = (-decay * t).exp();
        Self {
            t,
            c: c * gain,
            s: s * gain,
            current: 0.0,
        }
    }
    fn wave(self, [x, y]: [f64; 2]) -> f64 {
        x * self.c + y * self.s
    }
}

#[derive(Default, Clone, Copy)]
struct Exchange {
    last: f64,
    absorbed: f64,
    returned: f64,
}
impl Exchange {
    fn advance(&mut self, v: f64, scale: f64) {
        let start = self.last;
        if start * v < 0.0 {
            self.returned += 0.5 * scale * start * start;
            self.absorbed += 0.5 * scale * v * v;
        } else {
            let work = 0.5 * scale * (v - start) * (v + start);
            self.absorbed += work.max(0.0);
            self.returned += (-work).max(0.0);
        }
        self.last = v;
    }
}

// A quadratic slow component and one damped sinusoid on t in [0, 1].
#[derive(Clone, Copy, Default)]
struct Curve {
    start: f64,
    end: f64,
    bend: f64,
    wave: [f64; 2],
}

impl Curve {
    fn chord(self) -> Self {
        Self { bend: 0., ..self }
    }
    fn at(self, s: Sample) -> f64 {
        self.start
            + (self.end - self.start) * s.t
            + s.wave(self.wave)
            + self.bend * s.t * (s.t - 1.)
    }
    fn bounds(self) -> (f64, f64) {
        // Convex hull of the quadratic Bezier control points, widened
        // by the largest possible wave amplitude on this interval.
        let control = 0.5 * (self.start + self.end - self.bend);
        let amp = self.wave[0].hypot(self.wave[1]);
        (
            self.start.min(self.end).min(control) - amp,
            self.start.max(self.end).max(control) + amp,
        )
    }
    fn slow_mean(self) -> f64 {
        0.5 * (self.start + self.end) - self.bend / 6.
    }
}

struct Integrals {
    moments: [[f64; 2]; 3],
    cc: f64,
    cs: f64,
    ss: f64,
}

impl Integrals {
    fn new(moments: [[f64; 2]; 3], theta: f64, decay: f64, end: Sample) -> Self {
        // cos^2, cos*sin and sin^2 from the constant and double-frequency
        // terms. Both terms have twice the amplitude decay rate.
        let dc = if decay == 0. {
            1.
        } else {
            (-2. * decay).exp_m1() / (-2. * decay)
        };
        let x = end.c * end.c - end.s * end.s - 1.;
        let y = 2. * end.c * end.s;
        let inv = 0.5 / (theta * theta + decay * decay);
        let cos = (-decay * x + theta * y) * inv;
        let sin = (-theta * x - decay * y) * inv;
        Self {
            moments,
            cc: 0.5 * (dc + cos),
            cs: 0.5 * sin,
            ss: 0.5 * (dc - cos),
        }
    }

    fn product(&self, a: Curve, b: Curve) -> f64 {
        let cross = |p: Curve, [x, y]: [f64; 2]| {
            let [u, v, w] = self.moments.map(|[c, s]| c * x + s * y);
            p.start * u + (p.end - p.start - p.bend) * v + p.bend * w
        };
        let [x, y] = a.wave;
        let [u, v] = b.wave;
        a.slow_mean() * b.slow_mean()
            + (a.end - a.start) * (b.end - b.start) / 12.
            + a.bend * b.bend / 180.
            + cross(a, b.wave)
            + cross(b, a.wave)
            + self.cc * x * u
            + self.cs * (x * v + y * u)
            + self.ss * y * v
    }

    fn signal(&self, p: Curve, peak: f64) -> Signal {
        let [c, s] = self.moments[0];
        Signal {
            mean: p.slow_mean() + c * p.wave[0] + s * p.wave[1],
            square: self.product(p, p).max(0.),
            peak,
        }
    }

    fn work(&self, curves: [Curve; 4], samples: &[Sample], h: f64, passive: bool) -> (f64, f64) {
        let [v, i, u, j] = curves;
        let net = h * (self.product(v, i) + self.product(u, j));
        let range = |a: Curve, b: Curve| {
            let (l, r) = a.bounds();
            let (p, q) = b.bounds();
            (
                (l * p).min(l * q).min(r * p).min(r * q),
                (l * p).max(l * q).max(r * p).max(r * q),
            )
        };
        let mut exchange = 0.;
        if !passive {
            let (a, b) = range(v, i);
            let (c, d) = range(u, j);
            if a + c < 0. && b + d > 0. {
                // Only the smaller direction requires sampling. Preserve
                // exact net work even for sign changes inside a grid cell.
                if split_power() {
                    exchange = directional_exchange(samples, net, h, |s| {
                        v.at(s) * i.at(s) + u.at(s) * j.at(s)
                    });
                } else {
                    let sign = if net < 0. { 1. } else { -1. };
                    let n = samples.len() - 1;
                    for (k, &s) in samples.iter().enumerate() {
                        let weight = simpson_weight(k, n);
                        exchange +=
                            weight * (sign * (v.at(s) * i.at(s) + u.at(s) * j.at(s))).max(0.);
                    }
                    exchange *= h / (3. * n as f64);
                }
            }
        }
        (exchange + net.max(0.), exchange + (-net).max(0.))
    }
}

#[derive(Clone, Copy)]
struct TurningPoint(f64, f64);
impl TurningPoint {
    fn new(start: f64) -> Self {
        Self(start, start)
    }
    // Refine a grid extremum by fitting a parabola through three samples.
    fn next(&mut self, v: f64) -> Option<f64> {
        let Self(a, b) = *self;
        *self = Self(b, v);
        ((v - b) * (b - a) < 0.).then(|| b - 0.125 * (v - a).powi(2) / (v + a - 2. * b))
    }
}

fn split_power() -> bool {
    crate::solver::experiment::options().game_windows && !radau::reference_replay()
}

fn directional_exchange(
    samples: &[Sample],
    net: f64,
    h: f64,
    watts: impl Fn(Sample) -> f64,
) -> f64 {
    let dt = 2. * h / (samples.len() - 1) as f64;
    let direction = usize::from(net >= 0.);
    samples
        .windows(3)
        .step_by(2)
        .map(|cell| {
            let power = [cell[0], cell[1], cell[2]].map(&watts);
            Collocation::Lobatto.directional_work(dt, power)[direction]
        })
        .sum()
}

fn simpson_weight(i: usize, n: usize) -> f64 {
    if i == 0 || i == n {
        1.
    } else if i % 2 == 1 {
        4.
    } else {
        2.
    }
}

impl Binding {
    pub(in crate::solver::transient) fn reconstruct(
        &self,
        r: &Ripple,
        circuit: &TransientCircuit,
        a: &dc::DcOperatingPoint,
        b: &dc::DcOperatingPoint,
        h: f64,
    ) -> Vec<Option<Record>> {
        let n = circuit.branches.len();
        let mut waves = vec![[[0.0; 2]; 2]; n];
        for k in 0..2 {
            self.project(
                r,
                |item| [item.wave[0][k], item.wave[1][k]],
                |i, ch, v| waves[i][ch][k] = v,
            );
        }

        reconstruct(r.theta, r.decay, Some(r), circuit, a, b, h, &waves, None)
    }
}

pub(in crate::solver::transient) fn reconstruct(
    theta: f64,
    decay: f64,
    ripple: Option<&Ripple>,
    circuit: &TransientCircuit,
    a: &dc::DcOperatingPoint,
    b: &dc::DcOperatingPoint,
    h: f64,
    waves: &[[[f64; 2]; 2]],
    secondary: Option<&[[[f64; 2]; 2]]>,
) -> Vec<Option<Record>> {
    let n = circuit.branches.len();
    let crossing = ripple.and_then(|r| r.crossing.as_ref());
    // Even grid for composite Simpson quadrature, at least 12 samples
    // per cycle. No device evaluation or network solve at these nodes.
    let samples: Vec<_> = if let Some(local) = crossing {
        local
            .samples
            .iter()
            .enumerate()
            .map(|(k, &[c, s, current])| Sample {
                c,
                s,
                current,
                t: k as f64 / (local.samples.len() - 1) as f64,
            })
            .collect()
    } else {
        let n = 2 * ((theta).ceil() as usize).max(4);
        (0..=n)
            .map(|i| Sample::at(theta, decay, i as f64 / n as f64))
            .collect()
    };
    let intervals = samples.len() - 1;
    let nodes = if crossing.is_some() {
        [samples[0], samples[intervals / 3], samples[intervals]]
    } else {
        [0.0, 1.0 / 3.0, 1.0].map(|t| Sample::at(theta, decay, t))
    };
    let mut moments = [[0.0; 2]; 3];
    if crossing.is_none() {
        // Exact zeroth through second moments of exp((-decay+i theta)t).
        let inv = 1.0 / (theta * theta + decay * decay);
        let divide = |x: f64, y: f64| {
            [
                (-decay * x + theta * y) * inv,
                (-theta * x - decay * y) * inv,
            ]
        };
        moments[0] = divide(nodes[2].c - 1.0, nodes[2].s);
        for k in 1..3 {
            let [x, y] = moments[k - 1];
            moments[k] = divide(nodes[2].c - k as f64 * x, nodes[2].s - k as f64 * y);
        }
    } else {
        for (j, s) in samples.iter().enumerate() {
            let mut a = simpson_weight(j, intervals) / (3. * intervals as f64);
            for pair in &mut moments {
                pair[0] += a * s.c;
                pair[1] += a * s.s;
                a *= s.t;
            }
        }
    }
    let integrals = crossing
        .is_none()
        .then(|| Integrals::new(moments, theta, decay, nodes[2]));
    let rate = theta.hypot(decay);
    let mut records = vec![None; n];
    for (i, &wave) in waves.iter().enumerate() {
        if wave == [[0.0; 2]; 2] {
            continue;
        }
        let old = &circuit.accepted.operating_point.branches[i];
        let branch = &circuit.branches[i];
        let mut record = Record::default();
        for channel in 0..2 {
            let amp = wave[channel];
            let extra = if channel == 1
                && let Some(local) = crossing
            {
                if i == local.diode {
                    1.0
                } else if ripple
                    .is_some_and(|r| i == r.storage[3].branch || i == r.storage[4].branch)
                {
                    -amp[1] * local.orientation
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let value_at = |s: Sample| s.wave(amp) + extra * s.current;
            if amp == [0.0; 2] && extra == 0.0 {
                continue;
            }
            let [left, mid, right] = [old, &a.branches[i], &b.branches[i]]
                .map(|p| if channel == 0 { p.voltage } else { p.current });
            let start = left - value_at(nodes[0]);
            let end = right - value_at(nodes[2]);
            let bend = Collocation::Radau.curvature(start, mid - value_at(nodes[1]), end);
            let scale = match branch.element {
                Element::Capacitor { farads } if channel == 0 => Some(farads),
                Element::Inductor { henries } if channel == 1 => Some(henries),
                _ => None,
            };
            let shaft = matches!(branch.element, Element::AcShaft { .. }) && channel == 1;
            let curve = Curve {
                start,
                end,
                bend,
                wave: amp,
            };
            let mut work = [Exchange {
                last: left,
                ..Default::default()
            }; 2];
            let mut signals = [Signal::default(); 2];
            let norm = 1.0 / (3.0 * intervals as f64);
            if let Some(basis) = &integrals {
                let mut peaks = [left.abs().max(right.abs()); 2];
                // When the drift dominates the largest possible derivative
                // of the damped mode, both trajectories are monotone.
                if (end - start).abs() <= bend.abs() + rate * amp[0].hypot(amp[1]) {
                    let mut turns = [TurningPoint::new(left); 2];
                    for &sample in &samples[1..] {
                        let low = curve.chord().at(sample);
                        let high = low + bend * sample.t * (sample.t - 1.);
                        for (k, value) in [low, high].into_iter().enumerate() {
                            peaks[k] = peaks[k].max(value.abs());
                            if let Some(v) = turns[k].next(value) {
                                peaks[k] = peaks[k].max(v.abs());
                                if let Some(s) = scale {
                                    work[k].advance(v, s);
                                }
                            }
                        }
                    }
                }
                signals = [
                    basis.signal(curve.chord(), peaks[0]),
                    basis.signal(curve, peaks[1]),
                ];
            } else {
                // Near commutation the local diode solution is sampled and
                // no longer follows a single sinusoid. Integrate that grid.
                let mut turns = [TurningPoint::new(left); 2];
                for (j, &sample) in samples.iter().enumerate() {
                    let t = sample.t;
                    let low = start + (end - start) * t + value_at(sample);
                    let high = low + bend * t * (t - 1.0);
                    let weight = simpson_weight(j, intervals);
                    for (k, value) in [low, high].into_iter().enumerate() {
                        let sig = &mut signals[k];
                        sig.mean += weight * value;
                        sig.square += weight * value * value;
                        sig.peak = sig.peak.max(value.abs());
                        if let Some(vertex) = turns[k].next(value)
                            && j >= 2
                        {
                            sig.peak = sig.peak.max(vertex.abs());
                            if let Some(s) = scale {
                                work[k].advance(vertex, s);
                            }
                        }
                        if shaft && !split_power() {
                            let p =
                                value * (old.voltage + t * (b.branches[i].voltage - old.voltage));
                            work[k].absorbed += weight * p.max(0.0);
                            work[k].returned += weight * (-p).max(0.0);
                        }
                    }
                }
                for s in &mut signals {
                    s.mean *= norm;
                    s.square *= norm;
                }
            }
            record.low[channel] = signals[0];
            record.high[channel] = signals[1];
            if let Some(scale) = scale {
                for w in &mut work {
                    w.advance(right, scale);
                }
                record.work = Some(work.map(|w| (w.absorbed, w.returned)));
            } else if shaft {
                if let Some(basis) = &integrals {
                    let voltage = Curve {
                        start: old.voltage,
                        end: b.branches[i].voltage,
                        bend: Collocation::Radau.curvature(
                            old.voltage,
                            a.branches[i].voltage,
                            b.branches[i].voltage,
                        ),
                        wave: [0.; 2],
                    };
                    let zero = Curve::default();
                    record.work = Some([curve.chord(), curve].map(|current| {
                        basis.work([voltage, current, zero, zero], &samples, h, false)
                    }));
                    continue;
                }
                let vb = Collocation::Radau.curvature(
                    old.voltage,
                    a.branches[i].voltage,
                    b.branches[i].voltage,
                );
                let voltage = [old.voltage, b.branches[i].voltage - old.voltage - vb, vb];
                record.work = Some(std::array::from_fn(|k| {
                    let current_bend = if k == 0 { 0.0 } else { bend };
                    let net = h * voltage
                        .iter()
                        .enumerate()
                        .map(|(j, v)| {
                            let f = j as f64;
                            v * (start / (f + 1.0)
                                + (end - start - current_bend) / (f + 2.0)
                                + current_bend / (f + 3.0)
                                + amp[0] * moments[j][0]
                                + amp[1] * moments[j][1])
                        })
                        .sum::<f64>();
                    // Integrate net shaft work exactly for the reconstructed
                    // trajectory. Only the smaller directional work needs
                    // quadrature across current reversals.
                    let exchange = if split_power() {
                        directional_exchange(&samples, net, h, |sample| {
                            let t = sample.t;
                            let amps = start
                                + (end - start) * t
                                + value_at(sample)
                                + current_bend * t * (t - 1.);
                            amps * (voltage[0] + t * (voltage[1] + t * voltage[2]))
                        })
                    } else {
                        (work[k].absorbed.min(work[k].returned) * h * norm).max(0.)
                    };
                    (exchange + net.max(0.0), exchange + (-net).max(0.0))
                }));
            }
        }
        if let (Some(second), Some(basis)) = (secondary, &integrals)
            && matches!(
                branch.element,
                Element::Meter { .. } | Element::Windings(_) | Element::Resistor { .. }
            )
        {
            let winding = matches!(branch.element, Element::Windings(_));
            let waves = [wave[0], wave[1], second[i][0], second[i][1]];
            let channels = [0, 1, 2, 3].map(|k| {
                let [start, mid, end] = [old, &a.branches[i], &b.branches[i]].map(|p| match k {
                    0 => p.voltage,
                    1 => p.current,
                    2 if winding => p.local_values[3] - p.local_values[5],
                    3 if winding => p.local_values[4],
                    _ => 0.,
                });
                let v = start - nodes[0].wave(waves[k]);
                let w = end - nodes[2].wave(waves[k]);
                Curve {
                    start: v,
                    end: w,
                    bend: Collocation::Radau.curvature(v, mid - nodes[1].wave(waves[k]), w),
                    wave: waves[k],
                }
            });
            let passive = matches!(branch.element, Element::Resistor { .. });
            let pair =
                [channels.map(Curve::chord), channels].map(|p| basis.work(p, &samples, h, passive));
            record.work = Some(pair);
        }
        records[i] = Some(record);
    }
    records
}
