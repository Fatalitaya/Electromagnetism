//! For a feed-forward modulator, the supply droop and both ideal gain
//! equations are linear at each physical phase. Eliminate their feedback
//! through the mixer load before iterating the two conducting junctions.
//! The enclosing solver checks all original rows and the undamped
//! correction after recovering both physical stages.
use super::*;

// Per stage, three converters each have a voltage drive and a current
// drive. Each controlled gain reads one additional control voltage.
// The remaining two inputs and drives belong to the junctions.
const DRIVES: usize = 8;
const INPUTS: usize = 10;
type Row = [f64; 4];
type Drives = [f64; MAX_DRIVES];

#[derive(Clone, Copy)]
struct Port {
    branch: usize,
    input: usize,
    drive: usize,
}
impl Port {
    fn stage(self, s: usize) -> Self {
        Self {
            input: self.input + s * INPUTS,
            drive: self.drive + s * DRIVES,
            ..self
        }
    }
    fn gain(self, c: &TransientCircuit, v: f64) -> f64 {
        let Element::ControlledGain {
            full_scale,
            bias,
            span,
        } = c.branches[self.branch].element
        else {
            unreachable!()
        };
        bias + span * (v / full_scale).clamp(-1., 1.)
    }
}

pub(super) struct Link {
    source: Port,
    mixer: Port,
    load: Port,
    junctions: [Port; 4],
}

fn solve_pair(a: [[f64; 2]; 2], b: [f64; 2]) -> Option<[f64; 2]> {
    let [[p, q], [r, s]] = a;
    let det = p * s - q * r;
    if !det.is_finite() || det.abs() <= 1e-10 * (1. + (p * s).abs() + (q * r).abs()) {
        return None;
    }
    Some([(s * b[0] - q * b[1]) / det, (p * b[1] - r * b[0]) / det])
}

impl Link {
    pub(super) fn compile(
        c: &TransientCircuit,
        devices: &StageDevices,
        transfer: &[f64],
    ) -> Option<Self> {
        if transfer.len() != 4 * INPUTS * DRIVES {
            return None;
        }
        let line = |i| &transfer[i * 2 * DRIVES..(i + 1) * 2 * DRIVES];
        let mut mixer = None;
        let mut source = None;
        let mut load = None;
        let mut diodes = Vec::new();
        let (mut input, mut drive) = (0, 0);
        for &branch in &devices.nonlinear {
            let port = Port {
                branch,
                input,
                drive,
            };
            match c.branches[branch].element {
                Element::Mixer { .. } if mixer.is_none() => {
                    mixer = Some(port);
                    input += 2;
                    drive += 2;
                }
                Element::ControlledGain { .. } => {
                    if input + 2 >= INPUTS {
                        return None;
                    }
                    let independent =
                        (0..2).all(|s| line(port.stage(s).input + 2).iter().all(|&v| v == 0.));
                    let slot = if independent { &mut source } else { &mut load };
                    if slot.replace(port).is_some() {
                        return None;
                    }
                    input += 3;
                    drive += 2;
                }
                Element::Diode { .. } | Element::Rectifier(_) | Element::Insulation(_) => {
                    diodes.push(port);
                    input += 1;
                    drive += 1;
                }
                _ => return None,
            }
        }
        if input != INPUTS || drive != DRIVES {
            return None;
        }
        let (source, mixer, load) = (source?, mixer?, load?);
        let [a, b]: [Port; 2] = diodes.try_into().ok()?;
        let junctions = [a, b, a.stage(1), b.stage(1)];
        let driven = |k| k % DRIVES == mixer.drive || junctions.iter().any(|j| j.drive == k);
        let only = |i, allowed: &dyn Fn(usize) -> bool| {
            line(i)
                .iter()
                .enumerate()
                .all(|(k, &v)| v == 0. || allowed(k))
        };
        // Test the actual transfer support, including both stage couplings.
        // A different grounding, feedback path or additional converter may
        // invalidate the reduction. Do not discard small nonzero entries.
        for s in 0..2 {
            let p = source.stage(s);
            let m = mixer.stage(s);
            let l = load.stage(s);
            if !only(p.input, &|k| k == p.drive + 1)
                || !only(p.input + 1, &|k| k == m.drive + 1)
                || !only(m.input, &|k| k == p.drive)
                || !only(m.input + 1, &driven)
                || !only(l.input, &|k| k == l.drive + 1 || driven(k))
                || !only(l.input + 1, &|k| k % DRIVES == load.drive)
                || !only(l.input + 2, &driven)
            {
                return None;
            }
        }
        if junctions.iter().any(|j| !only(j.input, &driven)) {
            return None;
        }
        Some(Self {
            source,
            mixer,
            load,
            junctions,
        })
    }

    pub(super) fn predict(
        &self,
        c: &TransientCircuit,
        response: &Response,
        open: &[f64],
        reference: &Drives,
        gains: &Drives,
        limits: Drives,
    ) -> Option<(Drives, Drives)> {
        let line = |i| &response.transfer[i * 2 * DRIVES..(i + 1) * 2 * DRIVES];
        let source = self.source;
        let mixer = self.mixer;
        let mix = [mixer, mixer.stage(1)];
        let primary = [source, source.stage(1)];
        let gain = primary.map(|p| p.gain(c, open[p.input + 2]));
        // Eliminate the converter supply current, source voltage and mixer
        // supply current. The two remaining output voltages are affine in
        // the four junction conduction currents.
        let mut matrix = [[0.; 2]; 2];
        let mut rhs = [0.; 2];
        let mut feedback = [0.; 2];
        for s in 0..2 {
            let p = primary[s];
            let m = mix[s];
            let g = gain[s];
            let r = gains[m.drive];
            let supply = line(p.input)[p.drive + 1];
            let output = line(p.input + 1)[m.drive + 1];
            let coupling = line(m.input)[p.drive];
            let i = -g * open[p.input + 1] - reference[p.drive + 1];
            let v = g * (open[p.input] + supply * i) - reference[p.drive];
            let free = r * (open[m.input] + coupling * v) - reference[m.drive];
            let k = -r * coupling * g * g * supply * output;
            feedback[s] = -k * r;
            rhs[s] = free + k * (-r * open[m.input + 1] - reference[m.drive + 1]);
            matrix[s] = mix.map(|j| -feedback[s] * line(m.input + 1)[j.drive]);
            matrix[s][s] += 1.;
        }
        let offset = solve_pair(matrix, rhs)?;
        let mut response_v = [[0.; 4]; 2];
        for (j, d) in self.junctions.iter().enumerate() {
            let column = solve_pair(
                matrix,
                [0, 1].map(|s| feedback[s] * line(mix[s].input + 1)[d.drive]),
            )?;
            for s in 0..2 {
                response_v[s][j] = column[s];
            }
        }
        let mut v0 = [0.; 4];
        let mut impedance = [[0.; 4]; 4];
        for (i, d) in self.junctions.iter().enumerate() {
            let z = line(d.input);
            v0[i] = open[d.input] + z[mix[0].drive] * offset[0] + z[mix[1].drive] * offset[1];
            for (j, e) in self.junctions.iter().enumerate() {
                impedance[i][j] = z[e.drive]
                    + z[mix[0].drive] * response_v[0][j]
                    + z[mix[1].drive] * response_v[1][j];
            }
        }
        let (currents, correction) = self.solve_junctions(c, reference, limits, v0, impedance)?;
        // Push the undamped junction correction through the eliminated
        // equations. Use directional derivatives, not differences of
        // two almost equal operating points.
        let mut q = [0.; MAX_DRIVES];
        let mut delta = [0.; MAX_DRIVES];
        for (j, d) in self.junctions.iter().enumerate() {
            q[d.drive] = currents[j];
            delta[d.drive] = correction[j];
        }
        for s in 0..2 {
            q[mix[s].drive] = offset[s] + dot(response_v[s], currents);
            delta[mix[s].drive] = dot(response_v[s], correction);
        }
        let change = |i: usize, q: &Drives| line(i).iter().zip(q).map(|(z, v)| z * v).sum::<f64>();
        let read = |i: usize, q: &Drives| open[i] + change(i, q);
        for s in 0..2 {
            let p = primary[s];
            let m = mix[s];
            let r = gains[m.drive];
            q[m.drive + 1] = -r * read(m.input + 1, &q) - reference[m.drive + 1];
            delta[m.drive + 1] = -r * change(m.input + 1, &delta);
            q[p.drive + 1] = -gain[s] * read(p.input + 1, &q) - reference[p.drive + 1];
            delta[p.drive + 1] = -gain[s] * change(p.input + 1, &delta);
            q[p.drive] = gain[s] * read(p.input, &q) - reference[p.drive];
            delta[p.drive] = gain[s] * change(p.input, &delta);
            if (q[m.drive] + reference[m.drive] - r * read(m.input, &q)).abs() > 1e-12 {
                return None;
            }
        }
        // The receiver senses the junction response without loading it.
        // Its two output voltages share a linear system with their
        // directional derivatives, including supply droop and clipping.
        let load = [self.load, self.load.stage(1)];
        let gain = load.map(|l| l.gain(c, read(l.input + 2, &q)));
        for s in 0..2 {
            let l = load[s];
            let g = gain[s];
            let drop = line(l.input)[l.drive + 1];
            rhs[s] = g
                * (read(l.input, &q) + drop * (-g * open[l.input + 1] - reference[l.drive + 1]))
                - reference[l.drive];
            matrix[s] = load.map(|other| g * g * drop * line(l.input + 1)[other.drive]);
            matrix[s][s] += 1.;
        }
        let voltage = solve_pair(matrix, rhs)?;
        for s in 0..2 {
            q[load[s].drive] = voltage[s];
        }
        let mut di = [0.; 2];
        for s in 0..2 {
            let l = load[s];
            let g = gain[s];
            let current = read(l.input + 1, &q);
            q[l.drive + 1] = -g * current - reference[l.drive + 1];
            let supply = read(l.input, &q);
            if (q[l.drive] + reference[l.drive] - g * supply).abs() > 1e-12 {
                return None;
            }
            let Element::ControlledGain {
                full_scale, span, ..
            } = c.branches[l.branch].element
            else {
                unreachable!()
            };
            let dg = if read(l.input + 2, &q).abs() < full_scale {
                change(l.input + 2, &delta) * span / full_scale
            } else {
                0.
            };
            di[s] = -dg * current;
            rhs[s] =
                dg * supply + g * (change(l.input, &delta) + line(l.input)[l.drive + 1] * di[s]);
        }
        let dv = solve_pair(matrix, rhs)?;
        for s in 0..2 {
            delta[load[s].drive] = dv[s];
        }
        for s in 0..2 {
            let l = load[s];
            delta[l.drive + 1] = di[s] - gain[s] * change(l.input + 1, &delta);
        }
        q.iter()
            .chain(&delta)
            .all(|v| v.is_finite())
            .then_some((q, delta))
    }

    // The junction equations have the form I = f(V_open + Z I).
    // Currents are increments relative to the initial extrapolated drive.
    fn solve_junctions(
        &self,
        c: &TransientCircuit,
        reference: &Drives,
        mut limits: Drives,
        v0: Row,
        impedance: [Row; 4],
    ) -> Option<(Row, Row)> {
        let mut currents = [0.; 4];
        for _ in 0..12 {
            let _iteration = progress::newton_iteration();
            let mut jac = [0.; 16];
            let mut residual = [0.; 4];
            let mut balanced = true;
            for (i, d) in self.junctions.iter().enumerate() {
                let v = v0[i] + dot(impedance[i], currents);
                if !v.is_finite() {
                    return None;
                }
                let (amps, slope, limited) =
                    junction(&c.branches[d.branch].element, v, &mut limits[d.drive])?;
                residual[i] = amps - reference[d.drive] - currents[i];
                balanced &= !limited && residual[i].abs() <= 2e-14;
                for j in 0..4 {
                    jac[4 * i + j] = -slope * impedance[i][j];
                }
                jac[5 * i] += 1.;
            }
            if !balanced {
                linear::carrier_step::<4>(&mut jac, &mut residual, false).ok()?;
                for i in 0..4 {
                    currents[i] += residual[i];
                }
                continue;
            }
            linear::carrier_step::<4>(&mut jac, &mut residual, true).ok()?;

            return Some((currents, residual));
        }
        None
    }
}

fn dot(a: Row, b: Row) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]
}
