use super::*;

#[derive(Clone, Copy)]
pub(super) enum Characteristic {
    Junction(JunctionCurve),
    Regulator((f64, f64)),
    Direct,
}

impl Characteristic {
    pub(super) fn compile(element: &Element) -> Self {
        match element {
            Element::Regulator(model) => Self::Regulator(model.gain_bounds()),
            Element::Rectifier(_) => JunctionCurve::compile(element)
                .map(Self::Junction)
                .unwrap_or(Self::Direct),
            _ => Self::Direct,
        }
    }

    fn junction(self, volts: f64) -> Option<(f64, f64)> {
        match self {
            Self::Junction(curve) => curve.evaluate(volts),
            _ => None,
        }
    }
}

/// Affine portions of a power diode. Use the model at compilation to
/// determine both anchors and incremental conductance. Detector and avalanche
/// regions still use the device law directly.
#[derive(Clone, Copy)]
pub(super) struct JunctionCurve {
    reverse_volts: f64,
    forward_volts: f64,
    knee_amps: f64,
    off_siemens: f64,
    on_siemens: f64,
}

impl JunctionCurve {
    pub(super) fn compile(element: &Element) -> Option<Self> {
        let Element::Rectifier(model) = *element else {
            return None;
        };
        let [_, (_, forward_volts), (_, reverse_volts)] = model.boundaries();
        if !model.leakage_only(forward_volts) {
            return None;
        }
        let (knee_amps, on_siemens) = model.characteristic(forward_volts);
        let (_, off_siemens) = model.characteristic(0.);
        (on_siemens > 0. && off_siemens > 0. && knee_amps >= 0. && on_siemens.is_finite())
            .then_some(Self {
                reverse_volts,
                forward_volts,
                knee_amps,
                off_siemens,
                on_siemens,
            })
    }

    fn evaluate(self, volts: f64) -> Option<(f64, f64)> {
        let (amps, slope) = if volts >= self.forward_volts {
            (
                self.knee_amps + self.on_siemens * (volts - self.forward_volts),
                self.on_siemens,
            )
        } else if volts > self.reverse_volts {
            (volts * self.off_siemens, self.off_siemens)
        } else {
            return None;
        };
        (amps.is_finite() && volts * amps >= 0.).then_some((amps, slope))
    }
}

impl Signal {
    pub(super) fn value(&self, x: &[f64], q: &[f64]) -> f64 {
        let mut mask = self.support;
        let mut sum = 0.;
        if (mask.count_ones() as usize) * 3 < q.len() {
            while mask != 0 {
                let j = mask.trailing_zeros() as usize;
                sum += self.sensitivity[j] * q[j];
                mask &= mask - 1;
            }
        } else if q.len() >= 32 {
            // Independent accumulators for long dense signal responses.
            let mut lanes = [0.; 4];
            for (a, b) in self.sensitivity.chunks_exact(4).zip(q.chunks_exact(4)) {
                for i in 0..4 {
                    lanes[i] += a[i] * b[i];
                }
            }
            sum = lanes.into_iter().sum();
            for i in (q.len() & !3)..q.len() {
                sum += self.sensitivity[i] * q[i];
            }
        } else {
            sum = self
                .sensitivity
                .iter()
                .zip(q)
                .map(|(a, b)| a * b)
                .sum::<f64>();
        }
        self.read(x) + sum
    }
}

// Slow gain samples belong only to this candidate window. Each control
// has its own clock. Rapid changes force an implicit correction at RF rate.
#[derive(Clone, Copy, Default)]
pub(super) struct Control {
    sample: Option<(f64, f64)>,
    slope: f64,
}

impl Control {
    fn predict(&self, time: f64) -> Option<f64> {
        let (last, value) = self.sample?;
        (time - last <= 0.00025).then_some(value + self.slope * (time - last))
    }

    fn synchronize(&mut self, time: f64, value: f64) {
        if let Some((last, old)) = self.sample {
            self.slope = (value - old) / (time - last);
        }
        self.sample = Some((time, value));
    }
}

impl Response {
    #[multiversion::multiversion(targets("x86_64+avx2"))]
    pub(super) fn solve<const DIM: usize>(
        plan: &Response,
        c: &TransientCircuit,
        x: &mut [f64],
        q: &mut [f64],
        phases: &[f64],
        rise: &[f64],
        old: &[f64],

        gauss: bool,
        extrapolate: bool,
        times: [f64; 2],
        controls: &mut [Control],
        factors: &mut Option<crate::solver::linear::SegmentFactors>,
        delta: &mut Vec<f64>,
        mut timing: Option<&mut PortTiming>,
    ) -> Result<()> {
        let n = q.len();
        let mut work = [[0.; DIM]; DIM];
        let jac = work.as_flattened_mut();
        let mut rhs = [0.; DIM];
        let mut support = [0u64; DIM];
        let mut derivatives = [(0usize, 0., 0., 0.); DIM];
        let mut predicted = [None; DIM];
        let mut gains = [0.; DIM];

        for p in &plan.feedback {
            match c.branches[p.branch].element {
                Element::FieldAcShaft {
                    k,
                    omega,
                    pole_pairs,
                    phase,
                } => {
                    let angle =
                        phases[p.branch] + phase + (times[p.stage] - times[0]) * omega * pole_pairs;
                    gains[p.index] = k * omega * angle.sin();
                }
                Element::Mixer { ratio, hertz, .. } => {
                    let phase = phases[p.branch]
                        + std::f64::consts::TAU * hertz * (times[p.stage] - times[0]);
                    gains[p.index] = ratio * phase.cos();
                }
                Element::ControlledGain { .. } if gauss => {
                    predicted[p.index] = controls[p.index].predict(times[p.stage]);
                }
                _ => {}
            }
        }
        if gauss {
            let mut seed = [0.; DIM];
            seed[..n].copy_from_slice(q);
            if plan.seed_link(c, x, &mut seed[..n], &gains).is_some()
                && seed[..n].iter().all(|v| v.is_finite())
            {
                q.copy_from_slice(&seed[..n]);
                predicted.fill(None);
            }
        }
        for iteration in 0..24 {
            let mut active = [0usize; DIM];
            let mut fixed = [0usize; DIM];
            let mut count = 0;
            let mut known = 0;
            let mut converged = true;
            let mut first_rise = [0.; DIM];
            for (port, p) in plan.feedback.iter().enumerate() {
                let i = p.branch;
                let k = p.index;
                let [a, b, s] = &p.inputs;
                let v = if a.nodes == [None, None] {
                    0.
                } else {
                    a.value(x, q)
                };
                let mut equation = |r: usize, target: f64, da: f64, db: f64, ds: f64| {
                    let residual = target - q[r];
                    rhs[r] = residual;
                    if !residual.is_finite() || residual.abs() > 1e-11 + 2e-10 * target.abs() {
                        converged = false;
                    }
                    if da == 0. && db == 0. && ds == 0. {
                        fixed[known] = r;
                        known += 1;
                        return;
                    }
                    active[count] = r;
                    count += 1;
                    derivatives[r] = (port, da, db, ds);
                };
                let e = &c.branches[i].element;
                match *e {
                    Element::Regulator(model) => {
                        let detector = s.value(x, q);
                        let (gain, derivative) = match p.characteristic {
                            Characteristic::Regulator(bounds) => {
                                model.gain_in_bands(detector, bounds)
                            }
                            _ => model.gain(detector),
                        };
                        let out = b.value(x, q);
                        equation(k, v * gain, gain, 0., v * derivative);
                        equation(k + 1, -out * gain, 0., -gain, -out * derivative);
                        equation(k + 2, v * v, 2. * v, 0., 0.);
                    }
                    Element::IdealTransformer { .. }
                    | Element::Mixer { .. }
                    | Element::ControlledGain { .. } => {
                        let (gain, derivative) = match *e {
                            Element::IdealTransformer { gain } => (gain - 1., 0.),
                            Element::Mixer { .. } => (gains[k], 0.),
                            Element::ControlledGain {
                                full_scale,
                                bias,
                                span,
                            } => {
                                if let Some(gain) = predicted[k] {
                                    let out = b.value(x, q);
                                    equation(k, v * gain, gain, 0., 0.);
                                    equation(k + 1, -out * gain, 0., -gain, 0.);
                                    continue;
                                }
                                let u = s.value(x, q) / full_scale;
                                (
                                    bias + span * u.clamp(-1., 1.),
                                    if u.abs() < 1. { span / full_scale } else { 0. },
                                )
                            }
                            _ => unreachable!(),
                        };
                        let out = b.value(x, q);
                        equation(k, v * gain, gain, 0., v * derivative);
                        equation(k + 1, -out * gain, 0., -gain, -out * derivative);
                    }
                    Element::ThermalResistor(m) => {
                        let amps = b.value(x, q);
                        let dr = m.ambient_ohms * m.coefficient_per_kelvin;
                        let rate = plan.heat[i][p.stage];
                        let den = 1. - rate * dr * amps * amps;
                        if den <= 0. {
                            return decline("Unstable feedback in copper loss");
                        }
                        let start = if p.stage == 0 {
                            rise[i]
                        } else {
                            first_rise[k - n / 2]
                        };
                        let temp = (start
                            + rate
                                * (m.ambient_ohms * amps * amps
                                    - m.conductance_watts_per_kelvin * start))
                            / den;
                        first_rise[k] = temp;
                        let slope = 2. * rate * amps * (m.ambient_ohms + dr * temp) / den;
                        equation(k, dr * temp * amps, 0., dr * (temp + amps * slope), 0.);
                    }
                    Element::FieldAcShaft { .. } => {
                        let g = gains[k];
                        equation(k, g * b.value(x, q), 0., g, 0.);
                    }
                    Element::Bipolar(_) | Element::Mosfet(_) | Element::BatteryContact { .. } => {
                        let u = b.value(x, q);
                        // Linear extension at a moving junction limit keeps tentative
                        // Newton voltages out of the exponential overflow region.
                        let (a, b) = if iteration == 0 && !extrapolate {
                            // With no extrapolated seed, use the last physical bias.
                            // The open-port predictor can be several hundred volts
                            // from a conducting base even for a tiny current error.
                            let nodes = &c.layout.mappings[i];
                            let read = |j: usize| nodes[j].map_or(0., |r| old[r]);
                            (read(0) - read(1), read(3) - read(1))
                        } else {
                            match *e {
                                Element::Mosfet(m) => {
                                    let sign = if m.p_channel { -1. } else { 1. };
                                    (
                                        sign * (sign * v)
                                            .max(-m.thermal_volts * (24. + (iteration / 5) as f64)),
                                        u,
                                    )
                                }
                                Element::Bipolar(m) => {
                                    let sign = if m.pnp { -1. } else { 1. };
                                    let nodes = &c.layout.mappings[i];
                                    let read = |j: usize| nodes[j].map_or(0., |r| old[r]);
                                    let forward = sign * (read(3) - read(1));
                                    let reverse = sign * (read(3) - read(0));
                                    // A conducting junction can already be above the
                                    // cold-start limiter. Never clip its last bias.
                                    let limit = m.thermal_volts * (30. + (iteration / 5) as f64);
                                    let be =
                                        (sign * u).min(limit.max(forward + 2. * m.thermal_volts));
                                    let bc = (sign * (u - v))
                                        .min(limit.max(reverse + 2. * m.thermal_volts));
                                    (sign * (be - bc), sign * be)
                                }
                                _ => (v, u),
                            }
                        };
                        let law = e.transport(&[a, 0., 0., b, 0.])?;
                        let [gv, _, gu] = law.main_siemens;
                        equation(k, law.main_amps + gv * (v - a) + gu * (u - b), gv, gu, 0.);
                        if matches!(e, Element::Bipolar(_)) {
                            let [gv, _, gu] = law.control_siemens;
                            equation(
                                k + 1,
                                law.control_amps + gv * (v - a) + gu * (u - b),
                                gv,
                                gu,
                                0.,
                            );
                        }
                        if (a - v).abs() + (b - u).abs() > 1e-12 {
                            converged = false;
                        }
                    }
                    Element::Diode { thermal_volts, .. } => {
                        let limit = thermal_volts * (14. + 2. * iteration as f64);
                        let u = v.min(limit);
                        let stamp = e.passive_stamp(u, 0.).unwrap()?;
                        let slope = -stamp.derivatives[0];
                        equation(
                            k,
                            -stamp.constraint + slope * (v - u) - p.shunt * v,
                            slope - p.shunt,
                            0.,
                            0.,
                        );
                        if u < v {
                            converged = false;
                        }
                    }
                    _ => {
                        let u = if iteration == 0 && !extrapolate && n > 20 {
                            let map = &c.layout.mappings[i];
                            map[0].map_or(0., |r| old[r]) - map[1].map_or(0., |r| old[r])
                        } else {
                            v
                        };
                        let (amps, g) = p
                            .characteristic
                            .junction(u)
                            .unwrap_or_else(|| e.junction_current(u).unwrap());
                        equation(k, amps + g * (v - u) - p.shunt * v, g - p.shunt, 0., 0.);
                        if u != v {
                            converged = false;
                        }
                    }
                }
            }
            if converged {
                if gauss {
                    // Recheck both conjugate port equations before accepting.
                    // Use the same gain on both ports to keep net power zero.
                    for p in &plan.feedback {
                        let k = p.index;
                        if let Element::ControlledGain {
                            full_scale,
                            bias,
                            span,
                        } = c.branches[p.branch].element
                        {
                            let [a, b, s] = &p.inputs;
                            let exact = bias + span * (s.value(x, q) / full_scale).clamp(-1., 1.);
                            gains[k] = exact;
                            if let Some(gain) = predicted[k] {
                                let error = (gain - exact).abs();
                                if !error.is_finite()
                                    || error * a.value(x, q).abs() > 1e-5
                                    || error * b.value(x, q).abs() > 1e-8
                                {
                                    predicted[k] = None;
                                    converged = false;
                                }
                            }
                        }
                    }
                    if !converged {
                        continue;
                    }
                    for p in &plan.feedback {
                        if predicted[p.index].is_none()
                            && matches!(
                                c.branches[p.branch].element,
                                Element::ControlledGain { .. }
                            )
                        {
                            controls[p.index].synchronize(times[p.stage], gains[p.index]);
                        }
                    }
                }
                let recovery = timing.as_ref().map(|_| std::time::Instant::now());
                let y = if plan.correction.is_some() || !plan.expansion.is_empty() {
                    delta.resize(x.len(), 0.);
                    delta.fill(0.);
                    delta.as_mut_slice()
                } else {
                    &mut *x
                };
                for (column, &drive) in plan.columns.iter().zip(q.iter()) {
                    if drive != 0. {
                        column.add(y, drive);
                    }
                }
                if plan.correction.is_some() {
                    plan.recover_feedback(q, delta)?;
                }
                if !plan.expansion.is_empty() {
                    for (v, &(i, s)) in x.iter_mut().zip(plan.expansion.iter()) {
                        *v += s * delta[i];
                    }
                } else if plan.correction.is_some() {
                    for (a, &b) in x.iter_mut().zip(delta.iter()) {
                        *a += b;
                    }
                }
                if let Some(t) = timing {
                    PortTiming::add(recovery, &mut t.recovery);
                }
                return Ok(());
            }
            // A converged Newton iteration never consumes its Jacobian.
            // The common scalar laws only depend on one terminal difference.
            for &r in &active[..count] {
                let (port, da, db, ds) = derivatives[r];
                let [a, b, s] = &plan.feedback[port].inputs;
                let row = &mut jac[r * n..(r + 1) * n];
                if ds == 0. && (da == 0. || db == 0.) {
                    let (slope, signal) = if da == 0. { (db, b) } else { (da, a) };
                    support[r] = signal.support;
                    for (v, &sensitivity) in row.iter_mut().zip(signal.sensitivity.iter()) {
                        *v = -slope * sensitivity;
                    }
                    row[r] += 1.;
                } else {
                    // Include every possible dependency even when two slopes cancel.
                    support[r] = if da != 0. { a.support } else { 0 }
                        | if db != 0. { b.support } else { 0 }
                        | if ds != 0. { s.support } else { 0 };
                    for (j, v) in row.iter_mut().enumerate() {
                        *v = f64::from(j == r)
                            - da * a.sensitivity[j]
                            - db * b.sensitivity[j]
                            - ds * s.sensitivity[j];
                    }
                }
            }
            // Feed forward fixed current/voltage ports. Only rows with
            // actual differential feedback enter the coupled correction.
            if known > 0 {
                for (i, &row) in active[..count].iter().enumerate() {
                    let mut value = rhs[row];
                    for &j in &fixed[..known] {
                        value -= jac[row * n + j] * rhs[j];
                    }
                    // Compact the support with the Jacobian. The fixed ports
                    // can change at every Newton iteration.
                    let mut mask = 0;
                    for (k, &j) in active[..count].iter().enumerate() {
                        let entry = jac[row * n + j];
                        jac[i * count + k] = entry;
                        mask |= u64::from(entry != 0.) << k;
                    }
                    support[i] = mask;
                    rhs[row] = value;
                }
                for &j in &fixed[..known] {
                    q[j] += rhs[j];
                }
                for (i, &j) in active[..count].iter().enumerate() {
                    rhs[i] = rhs[j];
                }
            }
            if count > 0 {
                let matrix = &mut jac[..count * count];
                let values = &mut rhs[..count];
                let linear = timing.as_ref().map(|_| std::time::Instant::now());
                if let Some(cache) = factors {
                    cache.correct::<DIM>(matrix, values, iteration >= 21, &support[..count])?;
                } else {
                    crate::solver::linear::carrier_step::<DIM>(matrix, values, iteration >= 21)?;
                }
                if let Some(t) = timing.as_deref_mut() {
                    PortTiming::add(linear, &mut t.linear);
                }
                for (i, &j) in active[..count].iter().enumerate() {
                    q[j] += rhs[i];
                }
            }
        }
        decline("Port iteration did not settle")
    }
}
