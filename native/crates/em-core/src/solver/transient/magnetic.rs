//! Experimental single-mode continuation between commutations of a winding-fed
//! bridge. Fit only equal, accepted Radau steps inside the current window.
use super::*;
use std::sync::Arc;

type Pair = [f64; 2];
type Wave = [Pair; 4];

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct History {
    end: f64,
    h: f64,
    previous: Vec<Arc<dc::DcOperatingPoint>>,
    mode: Option<Arc<Mode>>,
}

#[derive(Clone, Debug, PartialEq)]
struct Mode {
    omega: f64,
    alpha: f64,
    propagated_angle: f64,
    wave: Vec<Wave>,
}

pub(super) struct Step {
    pub theta: f64,
    pub decay: f64,
    pub rows: Vec<[Pair; 2]>,
    pub trap: Vec<Pair>,
    pub waves: Vec<[Pair; 2]>,
    pub secondary: Vec<[Pair; 2]>,
    next: Arc<Mode>,
}

fn enabled(c: &TransientCircuit, accuracy: Accuracy) -> bool {
    c.layout.game_observations.magnetic_bridge
        && accuracy.gameplay()
        && !cfg!(feature = "window-observations")
        && crate::solver::experiment::options().magnetic
        && (!crate::solver::experiment::options().predictors
            || c.solve_budget.path == game::SolvePath::Magnetic)
        && !radau::reference_replay()
        && c.accepted.sampler.channels.is_empty()
        && c.branches.len() <= 128
        && c.branches.iter().all(|b| {
            matches!(
                b.element,
                Element::Inductor { .. }
                    | Element::Windings(_)
                    | Element::AcShaft { .. }
                    | Element::Meter { .. }
                    | Element::Capacitor { .. }
                    | Element::Rectifier(_)
                    | Element::ThermalResistor(_)
                    | Element::Resistor { .. }
            )
        })
}

impl History {
    pub(super) fn advance(
        c: &TransientCircuit,
        end: f64,
        rule: Collocation,
        accuracy: Accuracy,
        step: Option<&Step>,
    ) -> Option<Arc<Self>> {
        if rule != Collocation::Radau || !enabled(c, accuracy) {
            return None;
        }
        let seed = &c.accepted;
        let h = end - seed.time_seconds;
        let mut previous = Vec::new();
        if step.is_none() {
            if !(1e-9..=2e-6).contains(&h) {
                return None;
            }
            previous.push(seed.operating_point.clone());
            if let Some(his) = &seed.integration_budget.magnetic
                && his.h == h
                && his.end == seed.time_seconds
            {
                previous.extend(his.previous.iter().take(3).cloned());
            }
        }
        Some(Arc::new(Self {
            end,
            h,
            previous,
            mode: step.map(|s| s.next.clone()),
        }))
    }

    pub(super) fn propagating(&self) -> bool {
        self.mode.is_some()
    }

    pub(super) fn limit(&self) -> Option<f64> {
        self.mode
            .as_ref()
            .map(|m| (128. / m.omega).min(0.02 / m.alpha))
    }

    fn fit(&self, c: &TransientCircuit) -> Option<Mode> {
        if self.previous.len() != 4
            || self
                .previous
                .iter()
                .any(|p| p.branches.len() != c.branches.len())
        {
            return None;
        }
        let pts: [&dc::DcOperatingPoint; 5] = std::array::from_fn(|k| {
            if k == 0 {
                c.accepted.operating_point.as_ref()
            } else {
                self.previous[k - 1].as_ref()
            }
        });
        let diff = |x: [f64; 5]| -> [f64; 3] {
            std::array::from_fn(|j| (x[j] - x[j + 1]) - (x[j + 1] - x[j + 2]))
        };
        let mut best = None;
        let mut peak = 0.01;
        for (i, branch) in c.branches.iter().enumerate() {
            if !matches!(branch.element, Element::Capacitor { .. }) {
                continue;
            }
            let v = diff(pts.map(|p| p.branches[i].voltage));
            let j = diff(pts.map(|p| p.branches[i].current));
            let swing = v.iter().copied().map(f64::abs).fold(0., f64::max);
            if swing <= peak {
                continue;
            }
            let det = j[2] * v[1] - j[1] * v[2];
            let norm = (v[0] * j[1] - j[0] * v[1]) / det;
            let r = 0.5 * (v[0] * j[2] - v[2] * j[0]) / det;
            let b = (norm - r * r).sqrt();
            if !(0.12..0.85).contains(&b) || !(0.95..1.).contains(&r) {
                continue;
            }
            peak = swing;
            best = Some((r, b, norm));
        }
        // z = (6+2x)/(6-4x+x^2), x = h*(-alpha+i*omega).
        // Invert the Radau stability function before estimating physical decay.
        let (r, b, norm) = best?;
        let re = 1. + 10. * r - 2. * (r * r - b * b);
        let im = 10. * b - 4. * r * b;
        let sr = ((re.hypot(im) + re) * 0.5).sqrt();
        let si = im / (2. * sr);
        let alpha = -((2. * r + 1. - sr) * r + (2. * b - si) * b) / (norm * self.h);
        let omega = ((2. * b - si) * r - (2. * r + 1. - sr) * b) / (norm * self.h);
        if !(0.0..=1000.).contains(&alpha) || !(1e5..=1e7).contains(&omega) {
            return None;
        }
        // The second difference cancels the local linear drift. Divide its
        // complex amplitude by (1-1/z)^2 to recover the endpoint wave.
        let a = 1. - r / norm;
        let d = b / norm;
        let dr = a * a - d * d;
        let di = 2. * a * d;
        let measure = |x| {
            let [p, q, _] = diff(x);
            let k = (q * norm - r * p) / b;
            let den = dr * dr + di * di;
            [(p * dr + k * di) / den, (p * di - k * dr) / den]
        };
        let mut wave = Vec::new();
        for (i, branch) in c.branches.iter().enumerate() {
            let mut v = measure(pts.map(|p| p.branches[i].voltage));
            if matches!(branch.element, Element::AcShaft { .. }) {
                v = [0.; 2];
            }
            let current = measure(pts.map(|p| p.branches[i].current));
            let secondary = if matches!(branch.element, Element::Windings(_)) {
                measure(pts.map(|p| p.branches[i].local_values[4]))
            } else {
                [0.; 2]
            };
            let secondary_v = if matches!(branch.element, Element::Windings(_)) {
                measure(pts.map(|p| {
                    let x = &p.branches[i].local_values;
                    x[3] - x[5]
                }))
            } else {
                [0.; 2]
            };
            wave.push([v, current, secondary, secondary_v]);
        }
        // For an isolated linear mode its energy decays twice as fast as
        // its amplitude. Use both quadratures to remove phase dependence.
        let mut loss = 0.;
        let mut storage = 0.;
        for (i, branch) in c.branches.iter().enumerate() {
            let [v, j, q, _] = wave[i];
            let old = &c.accepted.operating_point.branches[i];
            for k in 0..2 {
                match branch.element {
                    Element::Capacitor { farads } => storage += farads * v[k].powi(2),
                    Element::Inductor { henries } => storage += henries * j[k].powi(2),
                    Element::Windings(m) => {
                        storage += 2. * m.energy(j[k], q[k]);
                        loss += m.primary_ohms * j[k].powi(2) + m.secondary_ohms * q[k].powi(2);
                    }
                    Element::Resistor { ohms } | Element::Meter { ohms, .. } => {
                        loss += ohms * j[k].powi(2)
                    }
                    Element::ThermalResistor(_) => loss += v[k] * j[k],
                    Element::Rectifier(m) => loss += m.characteristic(old.voltage).1 * v[k].powi(2),
                    _ => {}
                }
            }
        }
        let fitted = alpha;
        let alpha = loss / storage;
        if !(0.0..=1000.).contains(&alpha) || (alpha - fitted).abs() > alpha.max(1.) {
            return None;
        }
        if crate::solver::experiment::options().diagnostics {
            eprintln!(
                "magnetic mode fit t={} h={} omega={} alpha={} fitted={fitted} peak={}",
                self.end, self.h, omega, alpha, peak
            );
        }
        Some(Mode {
            omega,
            alpha,
            propagated_angle: 0.,
            wave,
        })
    }
}

impl Step {
    pub(super) fn predict(c: &TransientCircuit, h: f64, accuracy: Accuracy) -> Option<Self> {
        let history = c.accepted.integration_budget.magnetic.as_ref()?;
        if history.end != c.accepted.time_seconds || !enabled(c, accuracy) || h < 1e-7 {
            return None;
        }
        let mode = history
            .mode
            .clone()
            .or_else(|| history.fit(c).map(Arc::new))?;
        // A fitted frequency is local to this conducting state. Re-identify
        // from fresh samples after a period or a failed macro-step. Repeated
        // subdivision must be able to reach ordinary collocation.
        if mode.wave.len() != c.branches.len()
            || mode.propagated_angle >= std::f64::consts::TAU
            || h < history.h
        {
            return None;
        }
        let theta = mode.omega * h;
        let decay = mode.alpha * h;
        if !(0.05..=128.).contains(&theta) || decay > 0.02 {
            return None;
        }
        let at = [1. / 3., 1.].map(|t| {
            let (s, k) = (theta * t).sin_cos();
            let e = (-decay * t).exp();
            [k * e, s * e]
        });
        let rotate = |[x, y]: Pair, [k, s]: Pair| [x * k + y * s, y * k - x * s];
        let mut rows = vec![[[0.; 2]; 2]; c.branches.len()];
        let mut trap = vec![[0.; 2]; c.branches.len()];
        let mut waves = Vec::new();
        let mut secondary = Vec::new();
        let mut next = (*mode).clone();
        next.propagated_angle += theta;
        for (i, branch) in c.branches.iter().enumerate() {
            let [v, j, q, u] = mode.wave[i];
            secondary.push([u, q]);
            let old = &c.accepted.operating_point.branches[i];
            let visible = |[x, y]: Pair, floor: f64, value: f64| {
                x.abs() + y.abs() > 1e-4 * value.abs() + floor
            };
            let observed = matches!(
                branch.element,
                Element::Capacitor { .. }
                    | Element::Windings(_)
                    | Element::Inductor { .. }
                    | Element::AcShaft { .. }
                    | Element::Meter { .. }
            ) || visible(v, 1e-6, old.voltage)
                || visible(j, 1e-10, old.current);
            waves.push(if observed { [v, j] } else { [[0.; 2]; 2] });
            next.wave[i] = mode.wave[i].map(|w| rotate(w, at[1]));
            let mut storage = [[0.; 2]; 2];
            for k in 0..2 {
                match branch.element {
                    Element::Inductor { henries } => storage[0][k] = henries * j[k],
                    Element::Capacitor { farads } => storage[0][k] = farads * v[k],
                    Element::Windings(m) => (storage[0][k], storage[1][k]) = m.fluxes(j[k], q[k]),
                    _ => {}
                }
            }
            for (p, w) in storage.into_iter().enumerate() {
                if w == [0.; 2] {
                    continue;
                }
                let phase = at.map(|t| rotate(w, t));
                let rate = |[x, y]: Pair| theta * y - decay * x;
                let delta = phase.map(|v| v[0] - w[0]);
                trap[i][p] = delta[1] - 0.5 * (rate(w) + rate(phase[1]));
                for s in 0..2 {
                    let [a, b] = radau::INVERSE[s];
                    rows[i][s][p] = (a * delta[0] + b * delta[1] - rate(phase[s])) / h;
                }
            }
        }
        Some(Self {
            theta,
            decay,
            rows,
            trap,
            waves,
            secondary,
            next: Arc::new(next),
        })
    }

    pub(super) fn clear(&self, c: &TransientCircuit, points: &[dc::DcOperatingPoint; 2]) -> bool {
        let [a, b] = points;
        c.branches.iter().enumerate().all(|(i, branch)| {
            let old = &c.accepted.operating_point.branches[i];
            let first = &a.branches[i];
            let last = &b.branches[i];
            if let Some((m, r)) = branch.element.thermal_node()
                && let Some(trip) = m.trip_kelvin
            {
                let (_, hi) = game::dense_bounds_with(
                    Collocation::Radau,
                    old.local_values[r],
                    first.local_values[r],
                    last.local_values[r],
                );
                if hi + m.ambient_kelvin >= trip - 0.1 {
                    return false;
                }
            }
            if let Element::Rectifier(m) = branch.element {
                let [x, y] = self.waves[i][0];
                let amp = x.hypot(y);
                let value = |t: f64| {
                    let (s, k) = (self.theta * t).sin_cos();
                    (-self.decay * t).exp() * (x * k + y * s)
                };
                let (lo, hi) = game::dense_bounds_with(
                    Collocation::Radau,
                    old.voltage - x,
                    first.voltage - value(1. / 3.),
                    last.voltage - value(1.),
                );
                if [lo - amp, hi + amp].into_iter().any(|v| {
                    branch
                        .element
                        .surge_margin(v, m.characteristic(v).0)
                        .is_some_and(|margin| margin >= 0.0)
                }) {
                    return false;
                }
                return (hi + amp < -0.15 && lo - amp > -m.knee_volts + 1.)
                    || (lo - amp > 0.7 && amp < 0.001);
            }
            true
        })
    }

    pub(super) fn work(
        &self,
        c: &TransientCircuit,
        a: &dc::DcOperatingPoint,
        b: &dc::DcOperatingPoint,
        h: f64,
    ) -> f64 {
        self.rows
            .iter()
            .enumerate()
            .map(|(i, rows)| {
                let power = |p: &dc::BranchOperatingPoint, r: Pair| match c.branches[i].element {
                    Element::Windings(_) => p.current * r[0] + p.local_values[4] * r[1],
                    Element::Inductor { .. } => p.current * r[0],
                    Element::Capacitor { .. } => p.voltage * r[0],
                    _ => 0.,
                };
                h * (0.75 * power(&a.branches[i], rows[0]) + 0.25 * power(&b.branches[i], rows[1]))
            })
            .sum()
    }
}
