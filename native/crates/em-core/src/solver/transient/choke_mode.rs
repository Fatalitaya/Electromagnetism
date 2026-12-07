//! Replay diagnostics for shunt-damped LC paths. The reference port model
//! freezes exterior drive and injection over a single collocation step.
use super::{Collocation, Element, TransientCircuit, dc};
use crate::topology::chokes::ChokeMode;
use std::{cell::RefCell, collections::BTreeMap, sync::OnceLock};

fn flag(name: &str, cached: &'static OnceLock<bool>) -> bool {
    *cached.get_or_init(|| std::env::var(name).as_deref() == Ok("1"))
}

pub(crate) fn predicting() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    flag("EM_CHOKE_PREDICT", &ENABLED)
}

fn tracing() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    flag("EM_CHOKE_TRACE", &ENABLED)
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
}

type ModeIds = [[u64; 2]; 4];
thread_local! {
    static STATS: RefCell<BTreeMap<ModeIds, Stats>> = RefCell::new(BTreeMap::new());
}

fn ids(c: &TransientCircuit, m: &ChokeMode) -> ModeIds {
    [m.inductor, m.capacitor, m.parallel, m.lead].map(|i| c.branches[i].id.0)
}

pub(crate) fn finish_profile() {
    if tracing() {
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
fn harmonic_mean(decay: f64, omega: f64, h: f64) -> (f64, f64) {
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

    fn rms(self, decay: f64, omega: f64, h: f64) -> f64 {
        let (c, s) = harmonic_mean(decay, omega, h);
        let (c2, s2) = harmonic_mean(2.0 * decay, 2.0 * omega, h);
        let (d2, _) = harmonic_mean(2.0 * decay, 0.0, h);
        let dc = self.initial - self.cosine;
        let mean_square = dc * dc
            + 2.0 * dc * (self.cosine * c + self.sine * s)
            + 0.5 * (self.cosine.powi(2) + self.sine.powi(2)) * d2
            + 0.5 * (self.cosine.powi(2) - self.sine.powi(2)) * c2
            + self.cosine * self.sine * s2;
        mean_square.max(0.0).sqrt()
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

pub(super) fn observe(
    c: &TransientCircuit,
    m: &ChokeMode,
    rule: Collocation,
    h: f64,
    theta: f64,
    swing: f64,
    mid: &dc::DcOperatingPoint,
    end: &dc::DcOperatingPoint,
) {
    if !tracing() {
        return;
    }
    let old = &c.accepted.operating_point.branches;
    let cap = &c.branches[m.capacitor];
    let lead = &c.branches[m.lead];
    let ind = &c.branches[m.inductor];
    let Element::Inductor { henries: l } = ind.element else {
        return;
    };
    let Element::Capacitor { farads: f } = cap.element else {
        return;
    };
    let rs = c.resistance(m.lead);
    let rp = c.resistance(m.parallel);
    // Orient i from the exterior inductor pin through the private L/R/lead
    // junction. Orient capacitor voltage from the lead end to its other pin.
    let junction = if ind.positive == lead.positive || ind.positive == lead.negative {
        ind.positive
    } else {
        ind.negative
    };
    let output = if lead.positive == junction {
        lead.negative
    } else {
        lead.positive
    };
    let si = if ind.negative == junction { 1.0 } else { -1.0 };
    let sv = if cap.positive == output { 1.0 } else { -1.0 };
    let i = si * old[m.inductor].current;
    let vc = sv * old[m.capacitor].voltage;
    let vi = si * old[m.inductor].voltage;
    let di = vi / l;
    let dv = sv * old[m.capacitor].current / f;
    let r = rp / (rp + rs);
    // For constant exterior voltage and external current into the capacitor
    // node, x''=A*x' for x=[i_L,v_C]. The accepted derivatives account for
    // both exterior inputs, including any parallel load on the capacitor.
    let a = -r * rs / l;
    let b = -r / l;
    let g = r / f;
    let d = -r / (rp * f);
    let det = r / (l * f);
    let decay = -0.5 * (a + d);
    let omega = (det - decay * decay).sqrt();
    STATS.with_borrow_mut(|all| {
        let stats = all.entry(ids(c, m)).or_default();
        match rule {
            Collocation::Lobatto => stats.lobatto += 1,
            Collocation::Radau => stats.radau += 1,
        }
        stats.max_swing_v = stats.max_swing_v.max(swing);
        let over = |amplitude| {
            c.choke_propagation_error(rule, h, theta, amplitude)
                .is_some_and(|(error, allowance)| error > allowance)
        };
        stats.propagation_over_budget += u64::from(over(swing));
        if let Some(previous) = c.accepted.integration_budget.credits().get(m.inductor) {
            stats.predicted_over_budget += u64::from(over(previous.choke_swing_volts));
        }
        if !(omega.is_finite() && omega > 0.0) {
            return;
        }
        let state = |initial: f64, derivative: f64, cosine: f64| Signal {
            initial,
            cosine,
            sine: (derivative + decay * cosine) / omega,
        };
        let current = state(i, di, (d * di - b * dv) / det);
        let voltage = state(vc, dv, (a * dv - g * di) / det);
        let inductor_voltage = state(vi, l * (a * di + b * dv), vi);
        let ir = si * end.branches[m.inductor].current;
        let vr = sv * end.branches[m.capacitor].voltage;
        let predicted_i = current.at(decay, omega, h);
        let predicted_v = voltage.at(decay, omega, h);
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
        let rms_error = current.rms(decay, omega, h) - reference_rms;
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
