//! Integrate the weakly conducting leg while the two other phases carry
//! the bus current. The network corrects the slow drift at both Radau nodes.
use super::*;

pub(in crate::solver::transient::bridge) const MAX_PHASE: f64 = 28.0;
pub(super) const MAX_FORWARD: f64 = 0.46;

pub(super) struct Crossing {
    pub samples: Vec<[f64; 3]>,
    pub diode: usize,
    pub orientation: f64,
    pub swing: f64,
    pub drift: f64,
}

impl Ripple {
    pub(super) fn resolve(
        &mut self,
        binding: &Binding,
        seed: &AcceptedState,
        h: f64,
        emf_slope: f64,
        resistance: f64,
    ) -> Option<()> {
        let p = self.phase;
        let points = &seed.operating_point.branches;
        let legs = &binding.junctions;
        let up = &legs[p];
        let down = &legs[p + 3];
        let vp = points[up.diode].voltage;
        let vn = points[down.diode].voltage;
        let (near, sign, initial) = if vp > vn {
            (up, 1.0, vp)
        } else {
            (down, -1.0, vn)
        };
        if self.theta > MAX_PHASE || vp.min(vn) > -10.0 || initial >= MAX_FORWARD {
            return None;
        }
        let far = if vp > vn { down } else { up };
        let l = binding.coefficients.shaft_inductance[p];
        let mode = &binding.free_phases;
        let voltage = |phase| {
            let m = mode.iter().find(|m| m.phase == phase)?;
            Some(points[m.inductor].voltage * m.direction)
        };
        let v = voltage(p)?;
        let load = binding.load.as_ref()?;
        let common_slope =
            -(voltage(self.upper)? - voltage(self.lower - 3)?) / (4.0 * l * load.siemens);
        let cap = 2.0 * up.farads;
        let anchor = points[near.diode].current;
        let dc = 0.5
            * (up.orientation * points[up.capacitor].current
                - down.orientation * points[down.capacitor].current)
            - up.farads * emf_slope;
        // Align both Radau nodes with the Simpson grid. Subcycle the
        // local oscillator three times per measurement interval.
        let n = 6 * ((self.theta / 1.08).ceil() as usize);
        let dt = h / (3 * n) as f64;
        let drift = common_slope + sign * emf_slope;
        let rate = |t: f64, [z, i]: [f64; 2]| -> Option<[f64; 3]> {
            // z is the differential capacitor voltage after removing the
            // linear EMF drift. i is the change in idle winding current.
            let volts = initial + drift * t + sign * z;
            let opposite = vp.min(vn) + (common_slope - sign * emf_slope) * t - sign * z;
            if !(opposite < -REVERSE_MARGIN_VOLTS && opposite > -far.model.knee_volts + 1.0) {
                return None;
            }
            if !(volts < MAX_FORWARD && volts > -near.model.knee_volts + 1.0) {
                return None;
            }
            let j = Rectifier::FORWARD_SATURATION_AMPERES
                * (volts / Rectifier::FORWARD_THERMAL_VOLTS).exp_m1()
                - anchor;
            // Bound the explicit step by the local junction RC time.
            if dt * (j + anchor) > 0.8 * cap * Rectifier::FORWARD_THERMAL_VOLTS {
                return None;
            }
            Some([
                (2.0 * dc + i - sign * j) / cap,
                (v - (z + resistance * i) / 1.5) / l,
                j,
            ])
        };

        let mut values = Vec::with_capacity(n + 1);
        let mut x = [0.0; 2];
        let mut swing = 0.0_f64;
        for k in 0..=3 * n {
            let t = k as f64 * dt;
            let a = rate(t, x)?;
            if k % 3 == 0 {
                values.push([x[0], x[1], a[2]]);
            }
            swing = swing.max(x[1].abs());
            if k == 3 * n {
                break;
            }
            let shift = |d: [f64; 3], f: f64| [x[0] + dt * f * d[0], x[1] + dt * f * d[1]];
            let b = rate(t + dt * 0.5, shift(a, 0.5))?;
            let c = rate(t + dt * 0.5, shift(b, 0.5))?;
            let d = rate(t + dt, shift(c, 1.0))?;
            for j in 0..2 {
                x[j] += dt * (a[j] + 2.0 * (b[j] + c[j]) + d[j]) / 6.0;
            }
        }
        // Supply only the nonlinear defect. The full network already
        // includes the constant and linear parts of the initial state.
        let stages = [values[n / 3], values[n]];
        for (k, item) in self.storage.iter_mut().enumerate() {
            let (delta, flux_rate) = if k < 3 {
                let m = &mode[k];
                let f = m.direction * if p == m.phase { 1.0 } else { -0.5 };
                item.wave = [[-f / 1.5, -f * resistance / 1.5], [0.0, f]];
                (
                    stages.map(|[_, i, _]| l * f * i),
                    stages.map(|[z, i, _]| -f * (z + resistance * i) / 1.5),
                )
            } else {
                let f = if k == 3 {
                    up.orientation
                } else {
                    -down.orientation
                };
                item.wave = [[f, 0.0], [0.0, f * 0.5]];
                (
                    stages.map(|[z, _, _]| up.farads * f * z),
                    stages.map(|[_, i, j]| 0.5 * f * (i - sign * j)),
                )
            };
            let initial_rate = if k < 3 {
                let m = &mode[k];
                m.direction * if p == m.phase { v } else { -0.5 * v }
            } else {
                dc * if k == 3 {
                    up.orientation
                } else {
                    -down.orientation
                }
            };
            let delta = [
                delta[0] - h * initial_rate / 3.0,
                delta[1] - h * initial_rate,
            ];
            item.derivative = std::array::from_fn(|s| {
                let [a, b] = radau::INVERSE[s];
                (a * delta[0] + b * delta[1]) / h - flux_rate[s]
            });
            item.trapezoid = delta[1] - 0.5 * h * flux_rate[1];
        }
        self.crossing = Some(Crossing {
            samples: values,
            diode: near.diode,
            orientation: sign,
            swing,
            drift: drift * h,
        });
        Some(())
    }
}
