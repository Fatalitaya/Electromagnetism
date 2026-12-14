//! Trial step prediction and replay diagnostics for shunt-damped LC paths.
//! Reconstruct linear exterior drives from solved ports over a step or cycle.
use super::{Collocation, Element, TransientCircuit, dc};
use crate::topology::chokes::ChokeMode;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    sync::OnceLock,
};

fn flag(name: &str, cached: &'static OnceLock<bool>) -> bool {
    *cached.get_or_init(|| std::env::var(name).as_deref() == Ok("1"))
}

pub(crate) fn predicting() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("EM_CHOKE_PREDICT").as_deref() != Ok("0"))
}

/// Predict the same trapezoid defects that the game checks after a Lobatto
/// solve. Assume a weakly damped LC mode with constant exterior inputs only
/// for choosing h. No predicted value is delivered or used for acceptance.
pub(super) fn storage_error(
    c: &TransientCircuit,
    mode: &ChokeMode,
    accuracy: super::Accuracy,
    h: f64,
    swing: f64,
) -> f64 {
    let Some(model) = Model::new(c, mode) else {
        return 0.;
    };
    let tau = (model.l * model.f).sqrt();
    let theta = h / tau;
    if model.decay * tau > 0.02 || theta > 2. {
        return 0.;
    }
    let k = model.knot(c, mode);
    let impedance = model.l / tau;
    let v = k.vi;
    let u = impedance * k.cap_amps;
    // A sudden change of drive can invalidate the last accepted swing.
    if !(0.5 * swing..=1.5 * swing).contains(&v.hypot(u)) {
        return 0.;
    }
    // v + i*u rotates by (d + i*t)/(d - i*t). Integrating the two
    // components gives changes in flux and charge. The endpoint trapezoid
    // gives d times each change, so its defect is (1-d) times the change.
    let defect = theta * theta / 12.;
    let d = 1. - defect;
    let t = theta * 0.5;
    let scale = h / (d * d + t * t);
    let flux = scale * (d * v - t * u);
    let charge = scale * (d * u + t * v) / impedance;
    let flux_error = defect * flux.abs() / (accuracy.flux + 0.01 * (model.l * k.i + flux).abs());
    let charge_error = |initial: f64, change: f64| {
        defect * change.abs() / (accuracy.charge + 0.01 * (initial + change).abs())
    };
    let mut score = flux_error.max(charge_error(model.f * k.vc, charge));
    // Other shunted capacitors can carry the same ripple on a different
    // DC bias. Predict their zero crossings only for a single mode and
    // matching currents. A false match can only shorten the proposed step.
    if c.layout.chokes.modes.len() == 1 && k.cap_amps.abs() > accuracy.current {
        for &(i, _) in &c.layout.chokes.shunted {
            if i == mode.capacitor {
                continue;
            }
            let Element::Capacitor { farads } = c.branches[i].element else {
                continue;
            };
            let old = &c.accepted.operating_point.branches[i];
            if (old.current.abs() - k.cap_amps.abs()).abs()
                > accuracy.current + 0.01 * k.cap_amps.abs()
            {
                continue;
            }
            let change = if old.current.is_sign_positive() == k.cap_amps.is_sign_positive() {
                charge
            } else {
                -charge
            };
            score = score.max(charge_error(farads * old.voltage, change));
        }
    }
    score
}

fn tracing() -> bool {
    ACTIVE.get()
}

#[derive(Default, Debug)]
struct Stats {
    matched_trials: u64,
    underdamped_trials: u64,
    inductance_h: f64,
    capacitance_f: f64,
    lead_ohms: f64,
    parallel_ohms: f64,
    radau: u64,
    lobatto: u64,
    lobatto_fallback: u64,
    propagation_over_budget: u64,
    predicted_over_budget: u64,
    step_clamps: u64,
    minimum_limit_s: Option<f64>,
    max_swing_v: f64,
    analytic_samples: u64,
    max_endpoint_voltage_error_v: f64,
    max_endpoint_current_error_a: f64,
    max_rms_current_error_a: f64,
    max_peak_voltage_error_v: f64,
    max_stored_energy_error_j: f64,
    cycle_windows: u64,
    cycle_windows_within_budget: u64,
    cycle_max_voltage_error_v: f64,
    cycle_max_current_error_a: f64,
    cycle_max_port_work_error_j: f64,
}

type ModeIds = [[u64; 2]; 4];
thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static STATS: RefCell<BTreeMap<ModeIds, Stats>> = RefCell::new(BTreeMap::new());
    static WINDOWS: RefCell<BTreeMap<ModeIds, Vec<Knot>>> = RefCell::new(BTreeMap::new());
}

fn ids(c: &TransientCircuit, m: &ChokeMode) -> ModeIds {
    [m.inductor, m.capacitor, m.parallel, m.lead].map(|i| c.branches[i].id.0)
}

pub(crate) struct ReplayTrace;

pub(crate) fn trace_replay() -> ReplayTrace {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    ACTIVE.set(flag("EM_CHOKE_TRACE", &ENABLED));
    ReplayTrace
}

impl Drop for ReplayTrace {
    fn drop(&mut self) {
        if !ACTIVE.replace(false) {
            return;
        }
        WINDOWS.with_borrow_mut(BTreeMap::clear);
        let all = STATS.with_borrow_mut(std::mem::take);
        eprintln!("choke_modes_observed={}", all.len());
        for (ids, stats) in all {
            eprintln!("choke_L_C_Rparallel_Rlead={ids:?} {stats:?}");
        }
    }
}

pub(super) fn begin_trial(c: &TransientCircuit) {
    if tracing() {
        STATS.with_borrow_mut(|all| {
            for mode in &c.layout.chokes.modes {
                let s = all.entry(ids(c, mode)).or_default();
                s.matched_trials += 1;
                s.underdamped_trials += u64::from(c.underdamped_choke(mode));
                if let Element::Inductor { henries } = c.branches[mode.inductor].element {
                    s.inductance_h = henries;
                }
                if let Element::Capacitor { farads } = c.branches[mode.capacitor].element {
                    s.capacitance_f = farads;
                }
                s.lead_ohms = c.resistance(mode.lead);
                s.parallel_ohms = c.resistance(mode.parallel);
            }
        });
    }
}

pub(super) fn lobatto_fallback(c: &TransientCircuit) {
    if tracing() {
        STATS.with_borrow_mut(|all| {
            for mode in &c.layout.chokes.modes {
                if c.underdamped_choke(mode) {
                    all.entry(ids(c, mode)).or_default().lobatto_fallback += 1;
                }
            }
        });
    }
}

pub(super) fn clamp(c: &TransientCircuit, m: &ChokeMode, limit: f64) {
    if tracing() {
        STATS.with_borrow_mut(|all| {
            let s = all.entry(ids(c, m)).or_default();
            s.step_clamps += 1;
            s.minimum_limit_s = Some(s.minimum_limit_s.map_or(limit, |v| v.min(limit)));
        });
    }
}

/// dc + exp(-decay*t) (cosine*cos(omega*t) + sine*sin(omega*t))
#[derive(Clone, Copy)]
struct Signal {
    initial: f64,
    cosine: f64,
    sine: f64,
}

/// Mean of exp(-a*t) times cos(b*t) and sin(b*t) from 0 to h.
pub(super) fn harmonic_mean(decay: f64, omega: f64, h: f64) -> (f64, f64) {
    let x = -decay * h;
    let y = omega * h;
    if x.abs() + y.abs() < 1e-4 {
        let (mut re, mut im) = (1.0, 0.0);
        let (mut sum_re, mut sum_im) = (1.0, 0.0);
        for n in 2..=6 {
            (re, im) = ((x * re - y * im) / n as f64, (x * im + y * re) / n as f64);
            sum_re += re;
            sum_im += im;
        }
        return (sum_re, sum_im);
    }
    let re = x.exp_m1() - 2.0 * x.exp() * (0.5 * y).sin().powi(2);
    let im = x.exp() * y.sin();
    let denominator = x * x + y * y;
    (
        (x * re + y * im) / denominator,
        (x * im - y * re) / denominator,
    )
}

impl Signal {
    fn at(self, decay: f64, omega: f64, h: f64) -> f64 {
        let exp = (-decay * h).exp();
        let real = (-decay * h).exp_m1() - 2.0 * exp * (0.5 * omega * h).sin().powi(2);
        self.initial + self.cosine * real + self.sine * exp * (omega * h).sin()
    }

    fn rms(self, decay: f64, omega: f64, h: f64, slope: f64) -> f64 {
        let (c, s) = harmonic_mean(decay, omega, h);
        let (c2, s2) = harmonic_mean(2.0 * decay, 2.0 * omega, h);
        let (d2, _) = harmonic_mean(2.0 * decay, 0.0, h);
        let dc = self.initial - self.cosine;
        let mean_square = dc * dc
            + 2.0 * dc * (self.cosine * c + self.sine * s)
            + 0.5 * (self.cosine.powi(2) + self.sine.powi(2)) * d2
            + 0.5 * (self.cosine.powi(2) - self.sine.powi(2)) * c2
            + self.cosine * self.sine * s2;
        // Integrate the cross term between the ramp and damped phasor.
        // For z = (-decay + i*omega)*h, integral_0^1 x exp(z*x) dx
        // equals (exp(z) - integral_0^1 exp(z*x) dx) / z.
        let x = -decay * h;
        let y = omega * h;
        let (tc, ts) = if x.hypot(y) < 1e-4 {
            (0.5 + x / 3. + (x * x - y * y) / 8., y / 3. + x * y / 4.)
        } else {
            let (sin, cos) = y.sin_cos();
            let re = x.exp() * cos - c;
            let im = x.exp() * sin - s;
            let norm = x * x + y * y;
            ((x * re + y * im) / norm, (x * im - y * re) / norm)
        };
        let ramp = slope * h;
        (mean_square + ramp * (dc + 2. * (self.cosine * tc + self.sine * ts) + ramp / 3.))
            .max(0.)
            .sqrt()
    }

    fn peak(self, decay: f64, omega: f64, h: f64) -> f64 {
        let first = (omega * self.sine - decay * self.cosine)
            .atan2(omega * self.cosine + decay * self.sine)
            .rem_euclid(std::f64::consts::PI)
            / omega;
        let mut peak = self.initial.abs().max(self.at(decay, omega, h).abs());
        // Later extrema of each sign are closer to the DC asymptote.
        for t in [first, first + std::f64::consts::PI / omega] {
            if t <= h {
                peak = peak.max(self.at(decay, omega, t).abs());
            }
        }
        peak
    }
}

/// Exterior voltage and current are prescribed independently. Current is
/// positive into the capacitor node. Internal signs follow the L--lead--C path.
#[derive(Clone, Copy)]
struct Knot {
    seconds: f64,
    lead_ohms: f64,
    parallel_ohms: f64,
    i: f64,
    vc: f64,
    vi: f64,
    cap_amps: f64,
    port_volts: f64,
    port_amps: f64,
}

struct Model {
    l: f64,
    f: f64,
    rs: f64,
    rp: f64,
    si: f64,
    sv: f64,
    matrix: [f64; 4],
    determinant: f64,
    decay: f64,
    omega: f64,
}

impl Model {
    fn new(c: &TransientCircuit, m: &ChokeMode) -> Option<Self> {
        let ind = &c.branches[m.inductor];
        let cap = &c.branches[m.capacitor];
        let lead = &c.branches[m.lead];
        let Element::Inductor { henries: l } = ind.element else {
            return None;
        };
        let Element::Capacitor { farads: f } = cap.element else {
            return None;
        };
        let rs = c.resistance(m.lead);
        let rp = c.resistance(m.parallel);
        let private = if c.choke_terminal(m) == 1 {
            ind.negative
        } else {
            ind.positive
        };
        let output = if lead.positive == private {
            lead.negative
        } else {
            lead.positive
        };
        let si = if ind.negative == private { 1.0 } else { -1.0 };
        let sv = if cap.positive == output { 1.0 } else { -1.0 };
        let r = rp / (rp + rs);
        let matrix = [-r * rs / l, -r / l, r / f, -r / (rp * f)];
        let determinant = r / (l * f);
        let decay = -0.5 * (matrix[0] + matrix[3]);
        let omega = (determinant - decay * decay).sqrt();
        Some(Self {
            l,
            f,
            rs,
            rp,
            si,
            sv,
            matrix,
            determinant,
            decay,
            omega,
        })
    }

    fn knot(&self, c: &TransientCircuit, m: &ChokeMode) -> Knot {
        self.knot_at(&c.accepted.operating_point, m, c.accepted.time_seconds)
    }

    fn knot_at(&self, point: &dc::DcOperatingPoint, m: &ChokeMode, seconds: f64) -> Knot {
        let points = &point.branches;
        let i = self.si * points[m.inductor].current;
        let vi = self.si * points[m.inductor].voltage;
        let vc = self.sv * points[m.capacitor].voltage;
        let cap_amps = self.sv * points[m.capacitor].current;
        let lead_amps = i + vi / self.rp;
        Knot {
            seconds,
            lead_ohms: self.rs,
            parallel_ohms: self.rp,
            i,
            vc,
            vi,
            cap_amps,
            port_volts: vi + self.rs * lead_amps + vc,
            port_amps: cap_amps - lead_amps,
        }
    }

    fn drive(&self, first: Knot, last: Knot, h: f64) -> (f64, f64) {
        let di = -(last.port_amps - first.port_amps) / h;
        (di, (last.port_volts - first.port_volts) / h - self.rs * di)
    }

    /// With a linear drive, equilibrium moves at a constant rate. Subtract its
    /// ramp to recover the same homogeneous equations for the derivatives.
    fn signals(&self, k: Knot, i_slope: f64, vc_slope: f64) -> [Signal; 3] {
        let [a, b, g, d] = self.matrix;
        let di = k.vi / self.l - i_slope;
        let dv = k.cap_amps / self.f - vc_slope;
        let signal = |initial: f64, slope: f64, cosine: f64| Signal {
            initial,
            cosine,
            sine: (slope + self.decay * cosine) / self.omega,
        };
        [
            signal(k.i, di, (d * di - b * dv) / self.determinant),
            signal(k.vc, dv, (a * dv - g * di) / self.determinant),
            signal(k.vi, self.l * (a * di + b * dv), k.vi - self.l * i_slope),
        ]
    }
}

/// Propagate the two storage coordinates with a ramp at each exterior port.
/// Only the exterior inputs come from the next stage. In particular, the
/// second segment starts from the independently propagated midpoint.
impl Model {
    fn advance(&self, first: Knot, input: Knot, h: f64) -> (Knot, f64) {
        let (di, dv) = self.drive(first, input, h);
        let [current, capacitor, inductor] = self.signals(first, di, dv);
        let i = current.at(self.decay, self.omega, h) + di * h;
        let vc = capacitor.at(self.decay, self.omega, h) + dv * h;
        let vi = inductor.at(self.decay, self.omega, h);
        let cap_amps = input.port_amps + i + vi / self.rp;
        let rms = current.rms(self.decay, self.omega, h, di);
        (
            Knot {
                i,
                vc,
                vi,
                cap_amps,
                ..input
            },
            h * rms * rms,
        )
    }
}

/// Fit the Lobatto storage rows to the free damped mode. The correction
/// vanishes for a ramp. The coupled system still solves the port voltages
/// and injection currents, which are checked with two independent ramps.
pub(super) struct FittedStep {
    pub rows: Vec<[[f64; 2]; 2]>,
    pub inductor: usize,
    pub capacitor: usize,
}

impl FittedStep {
    pub(super) fn new(c: &TransientCircuit, h: f64, accuracy: super::Accuracy) -> Option<Self> {
        if !crate::solver::experiment::options().predictors
            || !accuracy.gameplay()
            || super::radau::reference_replay()
            || cfg!(feature = "window-observations")
        {
            return None;
        }
        let [m] = c.layout.chokes.modes.as_slice() else {
            return None;
        };
        let credit = c
            .accepted
            .integration_budget
            .credits()
            .get(m.inductor)?
            .choke(c.choke_terminal(m));
        if !credit.fit_allowed {
            return None;
        }
        let model = Model::new(c, m)?;
        if !(0.04..=0.75).contains(&(h * model.omega))
            || [m.lead, m.parallel].iter().any(|&i| {
                matches!(c.branches[i].element,
                Element::ThermalResistor(r) if r.coefficient_per_kelvin != 0.)
            })
        {
            return None;
        }
        let left = model.knot(c, m);
        let points = [0.5 * h, h].map(|dt| model.advance(left, left, dt).0);
        let mut rows = vec![[[0.; 2]; 2]; c.branches.len()];
        for (s, [a, b]) in Collocation::Lobatto.weights().into_iter().enumerate() {
            let initial = [0.5, -1.][s];
            let defect = |start: f64, mid: f64, end: f64, rate: f64, old_rate: f64| {
                (a * (mid - start) + b * (end - start)) / h - rate - initial * old_rate
            };
            rows[m.inductor][s][0] = model.si
                * model.l
                * defect(
                    left.i,
                    points[0].i,
                    points[1].i,
                    points[s].vi / model.l,
                    left.vi / model.l,
                );
            rows[m.capacitor][s][0] = model.sv
                * model.f
                * defect(
                    left.vc,
                    points[0].vc,
                    points[1].vc,
                    points[s].cap_amps / model.f,
                    left.cap_amps / model.f,
                );
        }
        Some(Self {
            rows,
            inductor: m.inductor,
            capacitor: m.capacitor,
        })
    }

    pub(super) fn work(
        &self,
        mid: &dc::DcOperatingPoint,
        end: &dc::DcOperatingPoint,
        h: f64,
    ) -> f64 {
        let power = |point: &dc::DcOperatingPoint, s: usize| {
            point.branches[self.inductor].current * self.rows[self.inductor][s][0]
                + point.branches[self.capacitor].voltage * self.rows[self.capacitor][s][0]
        };
        h * (4. * power(mid, 0) + power(end, 1)) / 6.
    }
}

pub(super) struct Propagation {
    pub voltage_error: f64,
    #[cfg(not(feature = "window-observations"))]
    pub amp_seconds: f64,
    pub inductor: usize,
    pub capacitor: usize,
    pub flux: f64,
    pub charge: f64,
    #[cfg(not(feature = "window-observations"))]
    pub square_amps_seconds: f64,
}

pub(super) fn propagate(
    c: &TransientCircuit,
    mode: &ChokeMode,
    mid: &dc::DcOperatingPoint,
    end: &dc::DcOperatingPoint,
    h: f64,
) -> Option<Propagation> {
    let model = Model::new(c, mode)?;
    if !(0.01..=1.5).contains(&(model.omega * h))
        || [mode.parallel, mode.lead].iter().any(|&i| {
            matches!(c.branches[i].element, Element::ThermalResistor(m) if m.coefficient_per_kelvin != 0.)
        }) {
        return None;
    }
    let left = model.knot(c, mode);
    let middle = model.knot_at(mid, mode, left.seconds + 0.5 * h);
    let right = model.knot_at(end, mode, left.seconds + h);
    let (coarse, _) = model.advance(left, right, h);
    let (first, a) = model.advance(left, middle, 0.5 * h);
    let (fine, b) = model.advance(first, right, 0.5 * h);
    let square = a + b;
    // Reject the reduction on curved drives, unmodelled coupling or
    // inconsistent port recovery. The ordinary storage checks then apply.
    let agrees = |x: Knot, y: Knot| {
        (x.i - y.i).abs() <= 1e-7 + 0.001 * y.i.abs()
            && (x.vc - y.vc).abs() <= 0.001 + 0.001 * y.vc.abs()
            && (x.vi - y.vi).abs() <= 0.001 + 0.001 * y.vi.abs()
            && (x.cap_amps - y.cap_amps).abs() <= 1e-7 + 0.001 * y.cap_amps.abs()
    };
    let rms = (square / h).sqrt();
    let sampled = Collocation::Lobatto
        .mean(left.i.powi(2), middle.i.powi(2), right.i.powi(2))
        .sqrt();
    let dt = 0.5 * h;
    let (cos, sin) = harmonic_mean(model.decay, model.omega, dt);
    let mean_current = |start, stop| {
        let (di, dv) = model.drive(start, stop, dt);
        let current = model.signals(start, di, dv)[0];
        current.initial + (cos - 1.) * current.cosine + sin * current.sine + 0.5 * di * dt
    };
    let mean = 0.5 * (mean_current(left, middle) + mean_current(first, right));
    let (lo, hi) = super::game::dense_bounds_with(Collocation::Lobatto, left.i, middle.i, right.i);
    if !mean.is_finite() || rms + 1e-12 < mean.abs() || rms > lo.abs().max(hi.abs()) + 1e-10 {
        return None;
    }
    let stored = 0.5 * (model.l * right.i.powi(2) + model.f * right.vc.powi(2));
    let defect = 0.5
        * (model.l * (fine.i - right.i) * (fine.i + right.i)
            + model.f * (fine.vc - right.vc) * (fine.vc + right.vc));
    if !agrees(coarse, fine)
        || !agrees(first, middle)
        || !agrees(fine, right)
        || !(defect.abs() <= 1e-10 + 0.001 * stored)
        || !(rms.is_finite() && (rms - sampled).abs() <= 1e-7 + 0.001 * sampled)
    {
        return None;
    }
    Some(Propagation {
        #[cfg(not(feature = "window-observations"))]
        // Return the signed moment in the original branch orientation.
        amp_seconds: model.si * h * mean,
        voltage_error: (coarse.vi - fine.vi).abs()
            + (fine.vi - right.vi).abs()
            + (model.l / model.f).sqrt() * ((coarse.i - fine.i).abs() + (fine.i - right.i).abs()),
        inductor: mode.inductor,
        capacitor: mode.capacitor,
        flux: model.si * model.l * fine.i,
        charge: model.sv * model.f * fine.vc,
        #[cfg(not(feature = "window-observations"))]
        square_amps_seconds: square.max(h * mean * mean),
    })
}

/// Hold out all interior port inputs for an entire observed oscillation.
/// Each endpoint supplies only the exterior voltage and injection; the
/// internal state starts from the first accepted knot.
pub(crate) fn accepted(c: &TransientCircuit) {
    if !tracing() {
        return;
    }
    for mode in &c.layout.chokes.modes {
        let Some(model) = Model::new(c, mode) else {
            continue;
        };
        if !(model.omega.is_finite() && model.omega > 0.0) {
            continue;
        }
        let period = std::f64::consts::TAU / model.omega;
        let k = model.knot(c, mode);
        let key = ids(c, mode);
        WINDOWS.with_borrow_mut(|windows| {
            let knots = windows.entry(key).or_default();
            if let Some(last) = knots.last() {
                let dt = k.seconds - last.seconds;
                if dt <= 0.0
                    || dt > period / 8.0
                    || last.lead_ohms != k.lead_ohms
                    || last.parallel_ohms != k.parallel_ohms
                {
                    knots.clear();
                } else if dt < period / 128.0 {
                    return;
                }
            }
            knots.push(k);
            let first = knots[0];
            let h = k.seconds - first.seconds;
            if h < period {
                return;
            }
            let (i_slope, vc_slope) = model.drive(first, k, h);
            let [i, vc, vi] = model.signals(first, i_slope, vc_slope);
            let mut score = 0.0_f64;
            let mut voltage_error = 0.0_f64;
            let mut current_error = 0.0_f64;
            let mut work = 0.0;
            let mut work_error = 0.0;
            let mut previous_power =
                first.port_volts * (first.i + first.vi / model.rp) + first.port_amps * first.vc;
            let mut previous_error = 0.0;
            let mut previous_t = 0.0;
            for actual in &knots[1..] {
                let t = actual.seconds - first.seconds;
                let ip = i.at(model.decay, model.omega, t) + i_slope * t;
                let vcp = vc.at(model.decay, model.omega, t) + vc_slope * t;
                let vip = vi.at(model.decay, model.omega, t);
                let id = (ip - actual.i).abs();
                let vcd = (vcp - actual.vc).abs();
                let vid = (vip - actual.vi).abs();
                current_error = current_error.max(id);
                voltage_error = voltage_error.max(vcd).max(vid);
                score = score
                    .max(id / (1e-6 + 0.01 * actual.i.abs()))
                    .max(vcd / (0.01 + 0.01 * actual.vc.abs()))
                    .max(vid / (0.01 + 0.01 * actual.vi.abs()));
                let fraction = t / h;
                let u = first.port_volts + (k.port_volts - first.port_volts) * fraction;
                let j = first.port_amps + (k.port_amps - first.port_amps) * fraction;
                let power = actual.port_volts * (actual.i + actual.vi / model.rp)
                    + actual.port_amps * actual.vc;
                let power_error = u * (ip + vip / model.rp) + j * vcp - power;
                let half_dt = 0.5 * (t - previous_t);
                work += half_dt * (power + previous_power);
                work_error += half_dt * (power_error + previous_error);
                previous_t = t;
                previous_power = power;
                previous_error = power_error;
            }
            STATS.with_borrow_mut(|all| {
                let s = all.entry(key).or_default();
                s.cycle_windows += 1;
                s.cycle_max_voltage_error_v = s.cycle_max_voltage_error_v.max(voltage_error);
                s.cycle_max_current_error_a = s.cycle_max_current_error_a.max(current_error);
                s.cycle_max_port_work_error_j = s.cycle_max_port_work_error_j.max(work_error.abs());
                if score.is_finite() && score <= 1.0 && work_error.abs() <= 1e-9 + 0.01 * work.abs()
                {
                    s.cycle_windows_within_budget += 1;
                }
            });
            knots.clear();
            knots.push(k);
        });
    }
}

pub(super) fn observe(
    c: &TransientCircuit,
    m: &ChokeMode,
    rule: Collocation,
    h: f64,
    theta: f64,
    swing: f64,
    adaptive: bool,
    mid: &dc::DcOperatingPoint,
    end: &dc::DcOperatingPoint,
) {
    if !tracing() {
        return;
    }
    let Some(model) = Model::new(c, m) else {
        return;
    };
    let knot = model.knot(c, m);
    let Knot { i, vc: _, vi, .. } = knot;
    let Model {
        l,
        f,
        si,
        sv,
        decay,
        omega,
        ..
    } = model;
    STATS.with_borrow_mut(|all| {
        let stats = all.entry(ids(c, m)).or_default();
        match rule {
            Collocation::Lobatto => stats.lobatto += 1,
            Collocation::Radau => stats.radau += 1,
        }
        stats.max_swing_v = stats.max_swing_v.max(swing);
        let over = |amplitude| {
            let previous = c.accepted.integration_budget.credits().get(m.inductor);
            let terminal = c.choke_terminal(m);
            let mut predicted = previous.map(|p| p.choke(terminal)).unwrap_or_default();
            c.choke_propagation_error(rule, h, theta, amplitude, &mut predicted, adaptive, None)
                .is_some_and(|(error, allowance)| error > allowance)
        };
        stats.propagation_over_budget += u64::from(over(swing));
        if let Some(previous) = c.accepted.integration_budget.credits().get(m.inductor) {
            stats.predicted_over_budget +=
                u64::from(over(previous.choke(c.choke_terminal(m)).swing_volts));
        }
        if !(omega.is_finite() && omega > 0.0) {
            return;
        }
        let right = model.knot_at(end, m, knot.seconds + h);
        let (di, dv) = model.drive(knot, right, h);
        let [current, voltage, inductor_voltage] = model.signals(knot, di, dv);
        let ir = si * end.branches[m.inductor].current;
        let vr = sv * end.branches[m.capacitor].voltage;
        let predicted_i = current.at(decay, omega, h) + di * h;
        let predicted_v = voltage.at(decay, omega, h) + dv * h;
        let endpoint_v =
            inductor_voltage.at(decay, omega, h) - si * end.branches[m.inductor].voltage;
        let reference_rms = rule
            .mean(i * i, mid.branches[m.inductor].current.powi(2), ir * ir)
            .sqrt();
        let (low, high) = super::game::dense_bounds_with(
            rule,
            vi,
            si * mid.branches[m.inductor].voltage,
            si * end.branches[m.inductor].voltage,
        );
        let predicted_peak = inductor_voltage.peak(decay, omega, h);
        let rms_error = current.rms(decay, omega, h, di) - reference_rms;
        let energy_error = 0.5
            * (l * (predicted_i - ir) * (predicted_i + ir)
                + f * (predicted_v - vr) * (predicted_v + vr));
        if [
            predicted_i,
            predicted_v,
            endpoint_v,
            rms_error,
            predicted_peak,
            energy_error,
        ]
        .iter()
        .all(|v| v.is_finite())
        {
            stats.analytic_samples += 1;
            stats.max_endpoint_voltage_error_v = stats
                .max_endpoint_voltage_error_v
                .max(endpoint_v.abs())
                .max((predicted_v - vr).abs());
            stats.max_endpoint_current_error_a = stats
                .max_endpoint_current_error_a
                .max((predicted_i - ir).abs());
            stats.max_rms_current_error_a = stats.max_rms_current_error_a.max(rms_error.abs());
            stats.max_peak_voltage_error_v = stats
                .max_peak_voltage_error_v
                .max((predicted_peak - low.abs().max(high.abs())).abs());
            stats.max_stored_energy_error_j =
                stats.max_stored_energy_error_j.max(energy_error.abs());
        }
    });
}
