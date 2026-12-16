use super::*;

// Solve the converter supply droop and both mixer stages as a pair.
// Substitute their response into the two detector equations, then
// recover the receiver load. This is only a Newton seed. The full
// residual checks all cross-couplings and conducting protection shunts.
fn pair([[a, b], [c, d]]: [[f64; 2]; 2], [x, y]: [f64; 2]) -> Option<[f64; 2]> {
    let det = a * d - b * c;
    (det.is_finite() && det.abs() > 1e-12).then(|| [(x * d - b * y) / det, (a * y - c * x) / det])
}
impl Response {
    pub(super) fn seed_link(
        &self,
        c: &TransientCircuit,
        x: &[f64],
        q: &mut [f64],
        gains: &[f64],
    ) -> Option<()> {
        let half = self.feedback.len() / 2;
        let mut tx = None;
        let mut rx = None;
        let mut mixer = None;
        let mut detector = None;
        for (i, p) in self.feedback[..half].iter().enumerate() {
            let slot = match c.branches[p.branch].element {
                Element::ControlledGain { .. } if p.inputs[2].support == 0 => &mut tx,
                Element::ControlledGain { .. } => &mut rx,
                Element::Mixer { .. } => &mut mixer,
                Element::Diode { .. } => &mut detector,
                Element::Rectifier(_) | Element::Insulation(_) => continue,
                _ => return None,
            };
            if slot.replace(i).is_some() {
                return None;
            }
        }
        let ports = |i: usize| [&self.feedback[i], &self.feedback[i + half]];
        let source = ports(tx?);
        let carrier = ports(mixer?);
        let junction = ports(detector?);
        let load = ports(rx?);
        let gain = |p: &Feedback, v: f64| {
            let Element::ControlledGain {
                bias,
                span,
                full_scale,
            } = c.branches[p.branch].element
            else {
                unreachable!()
            };
            bias + span * (v / full_scale).clamp(-1., 1.)
        };
        let stages = [0, 1];
        let mut a = [[0.; 2]; 2];
        let mut b = [0.; 2];
        let mut z = [[0.; 2]; 2];
        let mut ratio = [0.; 2];
        let mut mix = [0.; 2];
        for i in stages {
            let [v, out, s] = &source[i].inputs;
            ratio[i] = gain(source[i], s.read(x));
            mix[i] = gains[carrier[i].index];
            let current = &carrier[i].inputs[1];
            let drop = -ratio[i]
                * ratio[i]
                * v.sensitivity[source[i].index + 1]
                * out.sensitivity[carrier[i].index + 1];
            let r = -mix[i] * mix[i] * drop;
            b[i] = mix[i]
                * (carrier[i].inputs[0].read(x)
                    + ratio[i] * (v.read(x) - v.sensitivity[source[i].index + 1] * out.read(x)))
                + r * current.read(x);
            for h in stages {
                a[i][h] = f64::from(h == i) - r * current.sensitivity[carrier[h].index];
                z[i][h] = r * current.sensitivity[junction[h].index];
            }
        }
        // Mixer voltage = open-circuit drive + response to detector currents.
        let open = pair(a, b)?;
        let influence = [pair(a, [z[0][0], z[1][0]])?, pair(a, [z[0][1], z[1][1]])?];
        for i in stages {
            let v = &junction[i].inputs[0];
            b[i] = v.read(x);
            for h in stages {
                b[i] += v.sensitivity[carrier[h].index] * open[h];
                a[i][h] = v.sensitivity[junction[h].index]
                    + v.sensitivity[carrier[0].index] * influence[h][0]
                    + v.sensitivity[carrier[1].index] * influence[h][1];
            }
        }
        let e = &c.branches[junction[0].branch].element;
        let Element::Diode { thermal_volts, .. } = *e else {
            return None;
        };
        let mut amps = [q[junction[0].index], q[junction[1].index]];
        // Both stages share the same exponential law and voltage limiter.
        for it in 0..20 {
            let mut jac = [[0.; 2]; 2];
            let mut rhs = [0.; 2];
            for i in stages {
                let v = b[i] + a[i][0] * amps[0] + a[i][1] * amps[1];
                let w = v.min(thermal_volts * (14. + 2. * it as f64));
                let stamp = e.passive_stamp(w, 0.)?.ok()?;
                let slope = -stamp.derivatives[0];
                rhs[i] = -stamp.constraint + slope * (v - w) - junction[i].shunt * v - amps[i];
                for h in stages {
                    jac[i][h] = f64::from(i == h) - (slope - junction[i].shunt) * a[i][h];
                }
            }
            if rhs[0].abs().max(rhs[1].abs()) < 1e-12 {
                break;
            }
            let du = pair(jac, rhs)?;
            for i in stages {
                amps[i] += du[i];
            }
        }
        q.fill(0.);
        for i in stages {
            q[junction[i].index] = amps[i];
            q[carrier[i].index] = open[i] + influence[0][i] * amps[0] + influence[1][i] * amps[1];
        }
        for i in stages {
            q[carrier[i].index + 1] = -mix[i] * carrier[i].inputs[1].value(x, q);
            q[source[i].index + 1] = -ratio[i] * source[i].inputs[1].value(x, q);
            q[source[i].index] = ratio[i] * source[i].inputs[0].value(x, q);
            let [v, out, s] = &load[i].inputs;
            ratio[i] = gain(load[i], s.value(x, q));
            let r = -ratio[i] * ratio[i] * v.sensitivity[load[i].index + 1];
            b[i] = ratio[i] * v.value(x, q) + r * out.read(x);
            for h in stages {
                a[i][h] = f64::from(i == h) - r * out.sensitivity[load[h].index];
            }
        }
        // Close the load supply loop using the recovered control voltage.
        let volts = pair(a, b)?;
        for i in stages {
            q[load[i].index] = volts[i];
        }
        for i in stages {
            q[load[i].index + 1] = -ratio[i] * load[i].inputs[1].value(x, q);
        }
        Some(())
    }
}
