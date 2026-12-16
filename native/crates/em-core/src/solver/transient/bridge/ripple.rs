//! A damped free phase between commutations of a loaded six-pulse bridge.
use super::*;
mod commutation;
mod trajectory;
pub(super) use commutation::MAX_PHASE;
pub(in crate::solver::transient) use trajectory::{Record, reconstruct};

// Use the short-step estimator while commutating. A longer step must
// resolve the source and retain the same conducting pair over its envelope.
pub(in crate::solver::transient) const SHORT_ANGLE: f64 = 1.65;
pub(super) const MAX_ANGLE: f64 = if cfg!(feature = "window-observations") {
    SHORT_ANGLE
} else {
    208.0
};
const REVERSE_MARGIN_VOLTS: f64 = 0.5;

// Integrate a constant plus the phase mode about the step midpoint.
// The odd part is fixed by the endpoints. Recover the even component
// from the departure of the interior sample from the chord.
#[cfg(not(feature = "window-observations"))]
pub(in crate::solver::transient) struct Moments {
    odd: f64,
    even: f64,
    offset: f64,
    mean: f64,
    cos_variance: f64,
    sin_square: f64,
}
#[cfg(not(feature = "window-observations"))]
impl Moments {
    pub(in crate::solver::transient) fn new(theta: f64) -> Self {
        let t = theta * 0.5;
        let (s, c) = t.sin_cos();
        let (u, v) = (t / 3.0).sin_cos();
        let sinc = s / t;
        let sin_square = 0.5 * (1.0 - sinc * c);
        Self {
            odd: 0.5 / s,
            even: 1.0 / (v - c),
            offset: u - s / 3.0,
            mean: sinc - c,
            cos_variance: (1.0 - sin_square - sinc * sinc).max(0.0),
            sin_square,
        }
    }
    pub(in crate::solver::transient) fn integrate(&self, a: f64, b: f64, k: f64) -> (f64, f64) {
        let y = (b - a) * self.odd;
        let x = (y * self.offset - 2.0 * k / 9.0) * self.even;
        let mean = 0.5 * (a + b) + x * self.mean;
        (
            mean,
            mean * mean + self.cos_variance * x * x + self.sin_square * y * y,
        )
    }
}

#[derive(Clone, Copy, Default)]
pub(in crate::solver::transient) struct StorageMode {
    pub(in crate::solver::transient) branch: usize,
    pub(in crate::solver::transient) derivative: [f64; 2],
    pub(in crate::solver::transient) trapezoid: f64,
    curvature: [f64; 2],
    wave: [[f64; 2]; 2],
}

pub(in crate::solver::transient) struct Ripple {
    pub(in crate::solver::transient) storage: [StorageMode; 5],
    pub(in crate::solver::transient) theta: f64,
    pub(in crate::solver::transient) clear: bool,
    crossing: Option<commutation::Crossing>,
    decay: f64,
    phase: usize,
    upper: usize,
    lower: usize,
}
impl Binding {
    pub(in crate::solver::transient) fn still_conducting(
        &self,
        r: &Ripple,
        seed: &dc::DcOperatingPoint,
        points: &[dc::DcOperatingPoint; 2],
    ) -> bool {
        if let Some(local) = &r.crossing {
            let n = local.samples.len() - 1;
            for (s, pt) in points.iter().enumerate() {
                let [z, i, _] = local.samples[if s == 0 { n / 3 } else { n }];
                let Some(m) = self.free_phases.iter().find(|m| m.phase == r.phase) else {
                    return false;
                };
                let diff = m.direction
                    * (pt.branches[m.inductor].current - seed.branches[m.inductor].current)
                    - i;
                let prediction = seed.branches[local.diode].voltage
                    + local.orientation * z
                    + local.drift * if s == 0 { 1.0 / 3.0 } else { 1.0 };
                let error = pt.branches[local.diode].voltage - prediction;
                if !(diff.abs() <= 1e-7 && error.abs() <= 0.002) {
                    return false;
                }
            }
        } else if r.theta > SHORT_ANGLE {
            // A three-point polynomial cannot bound a multi-cycle swing.
            // Subtract the fast part first and bound its entire envelope.
            for (slot, k) in [(r.phase, 3), (r.phase + 3, 4)] {
                let leg = &self.junctions[slot];
                let [x, y] = r.storage[k].wave[0];
                let slow = |pt: &dc::DcOperatingPoint, t: f64| {
                    let (s, c) = (r.theta * t).sin_cos();
                    pt.branches[leg.diode].voltage
                        - leg.orientation * (-r.decay * t).exp() * (x * c + y * s)
                };
                let (lo, hi) = game::dense_bounds_with(
                    Collocation::Radau,
                    slow(seed, 0.0),
                    slow(&points[0], 1.0 / 3.0),
                    slow(&points[1], 1.0),
                );
                let amplitude = x.hypot(y);
                if hi + amplitude > -REVERSE_MARGIN_VOLTS
                    || lo - amplitude < -leg.model.knee_volts + 1.0
                {
                    return false;
                }
            }
        }
        self.junctions.iter().enumerate().all(|(i, j)| {
            let [left, mid, end] = [seed, &points[0], &points[1]].map(|p| &p.branches[j.diode]);
            if i == r.upper || i == r.lower {
                let minimum = game::dense_bounds_with(
                    Collocation::Radau,
                    left.current,
                    mid.current,
                    end.current,
                )
                .0;
                if r.theta > SHORT_ANGLE {
                    let [x, y] = r.storage[if i == r.upper { 3 } else { 4 }].wave[1];
                    // Allow for the sampled excursion and the opposite crest.
                    // The forward junction must remain on its conducting branch.
                    minimum
                        > 1e-3 + 3.0 * r.crossing.as_ref().map_or_else(|| x.hypot(y), |c| c.swing)
                } else {
                    minimum > 1e-3
                }
            } else {
                let (min, max) = game::dense_bounds_with(
                    Collocation::Radau,
                    left.voltage,
                    mid.voltage,
                    end.voltage,
                );
                let limit = if r.crossing.as_ref().is_some_and(|c| c.diode == j.diode) {
                    commutation::MAX_FORWARD
                } else {
                    0.0
                };
                max < limit && min > -j.model.knee_volts + 1.0
            }
        })
    }

    pub(in crate::solver::transient) fn ripple_curvature(
        &self,
        r: &Ripple,
        n: usize,
    ) -> Vec<[f64; 2]> {
        let mut curves = vec![[0.0; 2]; n];
        self.project(r, |item| item.curvature, |i, k, v| curves[i][k] = v);
        curves
    }

    // The same KCL map distributes curvature and both harmonic components.
    fn project(
        &self,
        r: &Ripple,
        component: impl Fn(&StorageMode) -> [f64; 2],
        mut set: impl FnMut(usize, usize, f64),
    ) {
        let mut flows = [0.0; 6];
        for (slot, j) in [(r.phase, 3), (r.phase + 3, 4)] {
            let leg = &self.junctions[slot];
            flows[slot] = leg.orientation * component(&r.storage[j])[1];
            set(leg.diode, 0, leg.orientation * component(&r.storage[j])[0]);
        }
        for (slot, other) in [(r.upper, r.phase), (r.lower, r.phase + 3)] {
            flows[slot] = -flows[other];
            set(self.junctions[slot].diode, 1, flows[slot]);
        }
        for edge in &self.edges {
            set(edge.branch, 1, dot(&edge.flow, &flows));
        }
        for (p, &i) in self.shafts.iter().enumerate() {
            set(i, 1, flows[p + 3] - flows[p]);
        }
        for item in &r.storage {
            let [volts, amps] = component(item);
            set(item.branch, 0, volts);
            set(item.branch, 1, amps);
        }
    }
}

impl TransientCircuit {
    // With one floating phase and equal source inductances, the conducting
    // phases each carry half the return ripple. The reverse-biased junctions
    // see opposite swings across their parallel capacitances.
    pub(in crate::solver::transient) fn bridge_ripple(
        &self,
        seed: &AcceptedState,
        h: f64,
        predict_only: bool,
    ) -> Option<Ripple> {
        let binding = self.plans.get()?.bridge.as_ref()?;
        if binding.load.as_ref()?.capacitor.is_some()
            || binding.free_phases.len() != 3
            || !seed.sampler.channels.is_empty()
            || radau::reference_replay()
            || radau::reduced_bridge_enabled()
        {
            return None;
        }
        let l = binding.coefficients.shaft_inductance;
        if l[0] != l[1] || l[1] != l[2] {
            return None;
        }
        let points = &seed.operating_point.branches;
        let legs = &binding.junctions;
        let on = |i: usize| points[legs[i].diode].current > 1e-3;
        let mode = binding.free_phases.iter().find(|mode| {
            let p = mode.phase;
            let a = (p + 1) % 3;
            let b = (p + 2) % 3;
            (on(a) && on(b + 3) || on(b) && on(a + 3))
                && [p, p + 3].iter().all(|&i| {
                    let v = points[legs[i].diode].voltage;
                    let limit = if mode.radians_per_second * h > SHORT_ANGLE {
                        commutation::MAX_FORWARD
                    } else {
                        -0.25
                    };
                    v < limit && v > -legs[i].model.knee_volts + 1.0
                })
        })?;
        let w = mode.radians_per_second;
        let theta = w * h;
        if !(0.001..=MAX_ANGLE).contains(&theta) {
            return None;
        }
        if theta > SHORT_ANGLE
            && binding.shafts.iter().any(|&i| {
                let Element::AcShaft {
                    omega, pole_pairs, ..
                } = self.branches[i].element
                else {
                    return true;
                };
                (omega * pole_pairs * h).abs() > 0.02
            })
        {
            return None;
        }
        let p = mode.phase;
        let pos = &legs[p];
        let neg = &legs[p + 3];
        if pos.farads != neg.farads {
            return None;
        }
        let slew = |j: &Junction| Some(j.orientation * points[j.capacitor?].current / j.farads);
        let slope = |i: usize| {
            let shaft = &self.branches[i];
            let Element::AcShaft {
                k,
                omega,
                pole_pairs,
                phase,
            } = shaft.element
            else {
                unreachable!()
            };
            k * omega * omega * pole_pairs * (seed.source_phases[&shaft.clock_id()] + phase).cos()
        };
        let emf = binding.shafts.map(slope);
        // The measured slew includes the slow line EMF. Fitting this part to
        // the fast mode biases the phase over thousands of oscillations.
        let bias = emf[p] - 0.5 * (emf[(p + 1) % 3] + emf[(p + 2) % 3]);
        let d = 0.5 * (slew(pos)? - slew(neg)?) - bias;
        let v = mode.direction * points[mode.inductor].voltage;
        let a = (p + 1) % 3;
        let b = (p + 2) % 3;
        let (upper, lower) = if on(a) && on(b + 3) {
            (a, b + 3)
        } else {
            (b, a + 3)
        };
        // Refer resistive losses to unit current in the idle winding. The two
        // return inductors are in parallel, so 2 L_eff = 3 L.
        let mut flow = [0.0; 6];
        flow[p] = 0.5;
        flow[p + 3] = -0.5;
        flow[upper] = -0.5;
        flow[lower] = 0.5;
        let mut resistance = 0.0;
        for edge in &binding.edges {
            if let Element::ThermalResistor(m) = self.branches[edge.branch].element {
                resistance += dot(&edge.flow, &flow).powi(2)
                    * m.ambient_ohms
                    * (1.0 + m.coefficient_per_kelvin * points[edge.branch].local_values[3]);
            }
        }
        for i in [upper, lower] {
            let j = &legs[i];
            resistance += 0.25 / j.model.characteristic(points[j.diode].voltage).1;
        }
        let alpha = resistance / (3.0 * l[p]);
        let ratio = alpha / w;
        if !(0.0..0.001).contains(&ratio) {
            return None;
        }
        let q = (-d / 1.5 - alpha * v) / w;
        // The small damping ratio makes the relative frequency shift
        // below 5e-7. Retain the exponential decay in both stage integrals.
        let phases = [theta / 3.0, theta].map(|t| {
            let (s, c) = t.sin_cos();
            let scale = (-ratio * t).exp();
            (s * scale, c * scale)
        });
        // Storage enters with a minus sign, so add the interpolated
        // derivative minus the analytical one to the residual.
        let correction = |x: f64, y: f64| {
            let inc = phases.map(|(s, c)| {
                (x * (s + ratio * (1.0 - c)) + y * (1.0 - c - ratio * s))
                    / (theta * (1.0 + ratio * ratio))
            });
            let trap = h * (inc[1] - 0.5 * (x + x * phases[1].1 + y * phases[1].0));
            let defect = std::array::from_fn(|i| {
                let [a, b] = radau::INVERSE[i];
                a * inc[0] + b * inc[1] - (x * phases[i].1 + y * phases[i].0)
            });
            (defect, trap)
        };
        let bend = |x: f64, y: f64| {
            let offset = phases.map(|(s, c)| x * (c - 1.0) + y * s);
            1.5 * offset[1] - 4.5 * offset[0]
        };
        // Integrate a damped sinusoidal voltage/current into the conjugate
        // current/voltage. The constant of integration belongs to the slow part.
        let primitive = |[x, y]: [f64; 2], scale: f64| {
            let norm = w * scale * (1.0 + ratio * ratio);
            [-(y + ratio * x) / norm, (x - ratio * y) / norm]
        };
        let mut out = [StorageMode::default(); 5];
        for (i, m) in binding.free_phases.iter().enumerate() {
            let f = m.direction * if m.phase == p { 1.0 } else { -0.5 };
            let (defect, trap) = correction(f * v, f * q);
            out[i] = StorageMode {
                branch: m.inductor,
                derivative: defect,
                trapezoid: trap,
                wave: [[f * v, f * q], primitive([f * v, f * q], l[p])],
                curvature: [bend(f * v, f * q), bend(-f * q, f * v) / (w * l[p])],
            };
        }
        for (i, j, f) in [(3, pos, 1.0), (4, neg, -1.0)] {
            let k = f * j.orientation * j.farads;
            let (defect, trap) = correction(k * d, k * (1.5 * w * v + ratio * d));
            out[i] = StorageMode {
                branch: j.capacitor?,
                derivative: defect,
                trapezoid: trap,
                wave: [
                    primitive([k * d, k * (1.5 * w * v + ratio * d)], j.farads),
                    [k * d, k * (1.5 * w * v + ratio * d)],
                ],
                curvature: [
                    bend(-k * 1.5 * w * v, k * d) / (w * j.farads),
                    bend(k * d, k * 1.5 * w * v),
                ],
            };
        }
        let clear = [(p, 3), (p + 3, 4)].into_iter().all(|(i, k)| {
            let [x, y] = out[k].wave[0];
            let center = points[legs[i].diode].voltage - legs[i].orientation * x;
            center + x.hypot(y) < -REVERSE_MARGIN_VOLTS
                && center - x.hypot(y) > -legs[i].model.knee_volts + 1.0
        });
        let mut ripple = Ripple {
            crossing: None,
            clear,
            decay: ratio * theta,
            theta,
            storage: out,
            phase: p,
            upper,
            lower,
        };
        if !predict_only && !clear && theta > SHORT_ANGLE {
            ripple.clear = ripple.resolve(binding, seed, h, bias, resistance).is_some();
        }
        Some(ripple)
    }
}
