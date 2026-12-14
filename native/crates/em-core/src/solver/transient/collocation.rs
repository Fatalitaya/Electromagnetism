use super::*;
use crate::topology::chokes::ChokeMode;

/// Two implicit stage values and their collocation polynomial. Radau IIA damps
/// stiff decays. Lobatto IIIA also uses the accepted derivative at the left boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Collocation {
    Radau,
    Lobatto,
}
impl Collocation {
    pub(super) fn node(self) -> f64 {
        match self {
            Self::Radau => 1.0 / 3.0,
            Self::Lobatto => 0.5,
        }
    }

    pub(crate) fn curvature(self, v: f64, u: f64, w: f64) -> f64 {
        match self {
            Self::Radau => 1.5 * (w - v) - 4.5 * (u - v),
            Self::Lobatto => 2.0 * (w - v) - 4.0 * (u - v),
        }
    }

    pub(crate) fn mean(self, v: f64, u: f64, w: f64) -> f64 {
        match self {
            Self::Radau => 0.25 * (3.0 * u + w),
            Self::Lobatto => (v + 4.0 * u + w) / 6.0,
        }
    }

    /// Integrate the two directions of the quadratic power interpolant.
    /// Simpson is exact between consecutive roots. Solving for the smaller
    /// root via the product avoids cancellation near a stage boundary.
    pub(super) fn directional_work(self, h: f64, [v, u, w]: [f64; 3]) -> [f64; 2] {
        let a = self.curvature(v, u, w);
        let b = w - v - a;
        let net = h * self.mean(v, u, w);
        let mut work = [net.max(0.), (-net).max(0.)];
        let disc = b * b - 4. * a * v;
        if disc <= 0. {
            return work;
        }
        let q = -0.5 * (b + disc.sqrt().copysign(b));
        let mut roots = [if a == 0. { 1. } else { q / a }, v / q];
        if roots[1] < roots[0] {
            roots.swap(0, 1);
        }
        let power = |t: f64| v + t * (b + t * a);
        let mut left = 0.;
        let mut exchange = 0.;
        for right in roots.into_iter().filter(|&t| t > 0. && t < 1.).chain([1.]) {
            let area = h * (right - left) / 6.
                * (power(left) + 4. * power(0.5 * (left + right)) + power(right));
            exchange += if net < 0. { area } else { -area }.max(0.);
            left = right;
        }
        for value in &mut work {
            *value += exchange;
        }
        work
    }

    pub(super) fn weights(self) -> [[f64; 2]; 2] {
        match self {
            Self::Radau => radau::INVERSE,
            Self::Lobatto => [[2.0, 0.5], [-8.0, 4.0]],
        }
    }
}

impl TransientCircuit {
    pub(super) fn choke_terminal(&self, mode: &ChokeMode) -> usize {
        let negative = self.branches[mode.inductor].negative;
        let lead = &self.branches[mode.lead];
        usize::from(lead.positive == negative || lead.negative == negative)
    }

    pub(super) fn resistance(&self, i: usize) -> f64 {
        match self.branches[i].element {
            Element::Resistor { ohms } => ohms,
            Element::ThermalResistor(m) => {
                m.ambient_ohms
                    * (1.0
                        + m.coefficient_per_kelvin
                            * self.accepted.operating_point.branches[i].local_values[3])
            }
            _ => f64::NAN,
        }
    }

    pub(super) fn underdamped_choke(&self, mode: &ChokeMode) -> bool {
        let Element::Inductor { henries } = self.branches[mode.inductor].element else {
            return false;
        };
        let Element::Capacitor { farads } = self.branches[mode.capacitor].element else {
            return false;
        };
        let impedance = (henries / farads).sqrt();
        self.resistance(mode.lead) / impedance + impedance / self.resistance(mode.parallel) < 2.0
    }

    pub(super) fn use_lobatto(&self, h: f64) -> bool {
        // Accumulated Radau damping biases the phase and end voltage of
        // tuned AM receivers. Keep the same stiff-shunt guard for both.
        let oscillatory = (!self.layout.game_observations.mixer_drives.is_empty()
            && !radau::reference_replay())
            || self
                .layout
                .chokes
                .modes
                .iter()
                .any(|mode| self.underdamped_choke(mode));
        // Check other capacitors in this domain as well. On the negative real
        // axis the Lobatto stability function starts growing at -sqrt(12).
        oscillatory
            && !self.layout.chokes.shunted.iter().any(|(i, shunts)| {
                let Element::Capacitor { farads } = self.branches[*i].element else {
                    return false;
                };
                let point = &self.accepted.operating_point.branches[*i];
                let observable_change = 0.01 + 0.01 * point.voltage.abs();
                if h * point.current.abs() <= farads * observable_change {
                    return false;
                }
                let conductance: f64 = shunts
                    .iter()
                    .map(|&k| match self.branches[k].element {
                        Element::Rectifier(m) => {
                            m.characteristic(self.accepted.operating_point.branches[k].voltage)
                                .1
                        }
                        _ => self.resistance(k).recip(),
                    })
                    .sum();
                h * conductance / farads > 12.0_f64.sqrt()
            })
    }

    pub(super) fn choke_swing(
        &self,
        mode: &ChokeMode,
        rule: Collocation,
        h: f64,
        [old, mid, last]: [f64; 3],
    ) -> Option<(f64, f64)> {
        let Element::Inductor { henries } = self.branches[mode.inductor].element else {
            return None;
        };
        let Element::Capacitor { farads } = self.branches[mode.capacitor].element else {
            return None;
        };
        let theta = h / (henries * farads).sqrt();
        if theta < f64::EPSILON.sqrt() {
            return None;
        }
        let curvature = rule.curvature(old, mid, last);
        // Separate the AC component from any slowly changing choke bias.
        // For v=A cos(w t+p), hypot(v'/w,v''/w^2) is the amplitude.
        let node = rule.node();
        let swing = ((last - old) / theta)
            .hypot(2.0 * curvature / (theta * theta))
            .max(0.5 * curvature.abs() * node * (1.0 - node));
        Some((swing, theta))
    }

    pub(super) fn choke_propagation_error(
        &self,
        rule: Collocation,
        h: f64,
        theta: f64,
        swing: f64,
        credit: &mut crate::state::ChokeBudget,
        adaptive: bool,
        fitted_error: Option<f64>,
    ) -> Option<(f64, f64)> {
        // Earn at most one normalized allowance over this request. Release
        // saved credit over eight LC periods so a quiet prefix cannot pay
        // for a single poorly resolved commutation.
        let remaining =
            (self.accepted.integration_budget.end_seconds - self.accepted.time_seconds).max(h);
        let earned = h / (credit.elapsed_seconds + remaining);
        let release = theta / (theta + 8.0 * std::f64::consts::TAU);
        let available = if adaptive {
            earned + credit.balance * release
        } else {
            let window = self.accepted.integration_budget.end_seconds
                - self.accepted.measurements.window_start;
            h / window.max(h)
        };
        credit.elapsed_seconds += h;
        credit.swing_volts = swing;
        credit.balance += earned;
        let voltage_tolerance = 0.01 + 0.01 * swing;
        // Even opposite phases differ by at most twice the AC amplitude.
        if 2.0 * swing <= voltage_tolerance {
            return None;
        }
        let (nr, ni, dr, di) = match rule {
            Collocation::Radau => (
                1.0,
                theta / 3.0,
                1.0 - theta * theta / 6.0,
                -2.0 * theta / 3.0,
            ),
            Collocation::Lobatto => (
                1.0 - theta * theta / 12.0,
                theta * 0.5,
                1.0 - theta * theta / 12.0,
                -theta * 0.5,
            ),
        };
        let norm = dr * dr + di * di;
        let (sine, cosine) = theta.sin_cos();
        let propagation =
            ((nr * dr + ni * di) / norm - cosine).hypot((ni * dr - nr * di) / norm - sine);
        let defect = fitted_error.unwrap_or(swing * propagation);
        credit.balance = (credit.balance - defect / voltage_tolerance).max(0.0);
        let allowance = voltage_tolerance * available;
        Some((defect, allowance))
    }

    /// Predict the ordinary trial limit from the last accepted AC swing. This
    /// history is discarded along with the integration budget at discontinuities.
    pub(crate) fn choke_step_limit(&self, proposed: f64, accuracy: Accuracy) -> f64 {
        let minimum = accuracy.minimum_step;
        if !accuracy.gameplay()
            || proposed <= minimum
            || !proposed.is_finite()
            || !super::choke_mode::predicting()
            || self.layout.chokes.modes.is_empty()
        {
            return proposed;
        }
        let mut limit = proposed;
        let credits = self.accepted.integration_budget.credits();
        for mode in &self.layout.chokes.modes {
            let Some(credit) = credits.get(mode.inductor) else {
                continue;
            };
            let previous = credit.choke(self.choke_terminal(mode));
            let swing = previous.swing_volts;
            if swing <= 0.0 || !swing.is_finite() || !self.underdamped_choke(mode) {
                continue;
            }
            let Element::Inductor { henries } = self.branches[mode.inductor].element else {
                continue;
            };
            let Element::Capacitor { farads } = self.branches[mode.capacitor].element else {
                continue;
            };
            let period_scale = (henries * farads).sqrt();
            let score = |h: f64| {
                let rule = if self.use_lobatto(h) {
                    Collocation::Lobatto
                } else {
                    Collocation::Radau
                };
                let mut predicted = previous;
                let score = self
                    .choke_propagation_error(
                        rule,
                        h,
                        h / period_scale,
                        swing,
                        &mut predicted,
                        true,
                        None,
                    )
                    .map_or(0.0, |(defect, allowance)| defect / allowance);
                if rule == Collocation::Lobatto {
                    score.max(super::choke_mode::storage_error(
                        self, mode, accuracy, h, swing,
                    ))
                } else {
                    score
                }
            };
            let predicted = score(limit);
            if !predicted.is_finite() || predicted <= 1.0 {
                continue;
            }
            // Reuse the controller's dyadic ladder to preserve stage-factor cache hits.
            // An unusually large proposal first returns to the first oscillation lobe.
            let mut h = 2.0_f64
                .powf(limit.min(period_scale).log2().floor())
                .max(minimum);
            while h > minimum && score(h) > 0.81 {
                h = (0.5 * h).max(minimum);
            }
            // Try one larger interval only after a resolved oscillation.
            // A failed fit returns to the ordinary dyadic ladder.
            if crate::solver::experiment::options().predictors
                && !super::radau::reference_replay()
                && self.layout.chokes.modes.len() == 1
                && previous.fit_allowed
                && h * 2. <= 0.7 * period_scale
                && self.use_lobatto(2. * h)
            {
                h *= 2.;
            }
            if h < limit {
                super::choke_mode::clamp(self, mode, h);
            }
            limit = limit.min(h);
        }
        limit
    }
}
