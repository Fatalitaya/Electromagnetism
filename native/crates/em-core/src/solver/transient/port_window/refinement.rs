//! Error indicators and event bracketing run before staging any observations.
use super::*;
use crate::model::thermal::ThermalResistor;

// Multipliers for local interpolation indicators only. Thermal limits,
// extrema, event bracketing and accepted energy use independent checks.
pub(super) struct Limits {
    pub(super) relay: f64,
    gate: f64,
    bias: f64,
    inductive: f64,
    winding: f64,
    work_joules: f64,
    knee: f64,
}

impl Limits {
    pub(super) fn new(excitation: bool, opened: bool, bridge: bool) -> Self {
        let standard = Self {
            relay: 1.,
            gate: 1.,
            bias: 1.,
            inductive: 1.,
            winding: 1.,
            work_joules: 1e-10,
            knee: 1.,
        };
        if opened {
            // After dropout the coil must cross the pickup hysteresis
            // before it can switch again. Resolve the initial charge pulse
            // separately and use coarser curvature on its decaying tail.
            Self {
                relay: 12.,
                gate: 10.,
                bias: 8.,
                inductive: 4.,
                // After release, let the relay and winding curvature govern
                // short commutations up to 32 us and 32 mV. Hidden extrema,
                // overloads and protection keep their independent checks.
                knee: 16.,
                ..standard
            }
        } else if excitation {
            Self {
                relay: 3.,
                gate: 2.,
                bias: 2.,
                knee: 2.,
                ..standard
            }
        } else if bridge {
            // Use the range of winding power times duration as the local
            // indicator for short reversals. Signed work is still integrated
            // from both winding ports on every accepted interval.
            Self {
                bias: 3.,
                winding: 8.,
                work_joules: 5.12e-8,
                knee: 96.,
                ..standard
            }
        } else {
            standard
        }
    }
}

impl TransientCircuit {
    pub(super) fn port_needs_refinement(
        &self,
        plan: &Response,
        old: &[f64],
        stages: &[f64],
        readings: &[(f64, f64)],
        storage: &[usize],
        power_grid: bool,
        has_relays: bool,
        limits: &Limits,
        level: usize,
        h: f64,
    ) -> bool {
        let n = self.layout.size;
        // A small change in current can hide a large, short inductive
        // voltage peak. Resolve that curvature before integrating work.
        storage.iter().any(|&i| {
            if !matches!(self.branches[i].element, Element::Inductor { .. }) || level >= 14 {
                return false;
            }
            let map = &self.layout.mappings[i];
            let voltage = |x: &[f64]| map[0].map_or(0., |r| x[r]) - map[1].map_or(0., |r| x[r]);
            let (a, b, c) = (voltage(old), voltage(stages), voltage(&stages[n..]));
            (3. * b - 2. * a - c).abs()
                > limits.inductive * (0.01 + 0.045 * a.abs().max(b.abs()).max(c.abs()))
        }) || power_grid
            && self.layout.game_observations.magnetic_bridge
            && storage.iter().any(|&i| {
                // Compare the internal Radau current to the straight
                // line joining the endpoints, on both winding ports.
                let map = &self.layout.mappings[i];
                let curved = |k: usize| {
                    map[k].is_some_and(|r| {
                        let (a, b, c) = (old[r], stages[r], stages[n + r]);
                        (3. * b - 2. * a - c).abs()
                            > limits.winding * (1e-5 + 0.015 * a.abs().max(b.abs()).max(c.abs()))
                    })
                };
                if level < 3
                    && (curved(2)
                        || matches!(self.branches[i].element, Element::Windings(_)) && curved(4))
                {
                    return true;
                }
                if level < 25 && matches!(self.branches[i].element, Element::Windings(_)) {
                    // Each winding can be transferring considerable power while
                    // their sum changes sign. A signed quadrature can still be
                    // accurate when it misses a short return of stored energy.
                    let watts = |x: &[f64]| {
                        let read = |k: usize| map[k].map_or(0., |r| x[r]);
                        (read(0) - read(1)) * read(2) + (read(3) - read(5)) * read(4)
                    };
                    let (a, b, c) = (watts(old), watts(stages), watts(&stages[n..]));
                    let low = a.min(b).min(c);
                    let high = a.max(b).max(c);
                    if (low < 0. && high > 0.
                        || (3. * b - 2. * a - c).abs() > 0.5 * low.abs().max(high.abs()))
                        && (high - low) * h > limits.work_joules
                    {
                        return true;
                    }
                }
                // After opening an inductive path, its current can barely
                // change while the voltage across a high-impedance probe
                // collapses. Relative voltage error near a switched zero
                // is ill-conditioned. Only resolve the initial stiff decay.
                let point = &self.accepted.operating_point.branches[i];
                let unresolved_decay = |a: usize, b: usize| {
                    let initial = (point.local_values[a] - point.local_values[b]).abs();
                    if initial <= 1e5 {
                        return false;
                    }
                    let voltage =
                        |x: &[f64]| map[a].map_or(0., |r| x[r]) - map[b].map_or(0., |r| x[r]);
                    let (u, v, w) = (voltage(old), voltage(stages), voltage(&stages[n..]));
                    // Underresolved Radau damping changes sign beyond three
                    // time constants. Split a spurious reversal before it
                    // contributes positive work, even in the low-energy tail.
                    let reversal = v * w < 0. && (u - v).abs() > v.abs() && w.abs() > 0.01;
                    reversal || (3. * v - 2. * u - w).abs() > 0.005 * initial + 0.01 * u.abs()
                };
                unresolved_decay(0, 1)
                    || matches!(self.branches[i].element, Element::Windings(_))
                        && unresolved_decay(3, 5)
            })
            || plan.feedback.iter().take_while(|p| p.stage == 0).any(|p| {
                let i = p.branch;
                let element = &self.branches[i].element;
                if has_relays
                    && h > 1e-8
                    && matches!(element, Element::Bipolar(_) | Element::Mosfet(_))
                {
                    // Gate and base capacitance can switch the field circuit
                    // inside a long source interval without a diode commutation.
                    for signal in &p.inputs[..2] {
                        let (a, b, c) = (
                            signal.read(old),
                            signal.read(stages),
                            signal.read(&stages[n..]),
                        );
                        let scale = a.abs().max(b.abs()).max(c.abs());
                        if (3. * b - 2. * a - c).abs() > limits.gate * (0.004 + 0.0125 * scale) {
                            return true;
                        }
                    }
                }
                if let Element::Regulator(model) = element {
                    let detector = &p.inputs[2];
                    let [a, b, c] = [
                        detector.read(old),
                        detector.read(stages),
                        detector.read(&stages[n..]),
                    ];
                    // RMS control is a dynamic internal state even though
                    // the ideal transformer itself stores no energy.
                    let predicted = model.gain(a + (c - a) / 3.).0;
                    let actual = model.gain(b).0;
                    return b < 0.
                        || c < 0.
                        || (actual - predicted).abs() > 1e-6 + 0.01 * actual.abs();
                }
                if !matches!(element, Element::Rectifier(_) | Element::Insulation(_)) {
                    return false;
                }
                let v0 = readings[i].0;
                let v1 = p.inputs[0].read(stages);
                let v2 = p.inputs[0].read(&stages[n..]);
                // A large continuous overload can reach the thermal limit
                // without changing conduction band. Limit the energy added
                // in a coarse interval before locating the final crossing.
                if level < 2
                    && let Some((thermal, _)) = element.thermal_node()
                    && let Some(trip) = thermal.trip_kelvin
                {
                    let amps = &p.inputs[1];
                    let joules =
                        h * (0.75 * v1 * amps.read(stages) + 0.25 * v2 * amps.read(&stages[n..]));
                    let capacity =
                        thermal.heat_capacity_joules_per_kelvin * (trip - thermal.ambient_kelvin);
                    if joules > 0.01 * capacity {
                        return true;
                    }
                }
                let delta = (3. * v1 - 2. * v0 - v2).abs();
                let scale = v1.abs().max(v2.abs()).max(v0.abs());
                let edge = |v: f64| match *element {
                    Element::Rectifier(law) => law.conduction(v),
                    Element::Insulation(law) => law.conduction(v),
                    _ => 0,
                };
                // A peak between the stages may cross a knee or a
                // surge threshold even when both stages are safe.
                let initial = edge(v0);
                let switching = initial != edge(v1) || initial != edge(v2);
                if !switching && h > 2e-6 && delta > 0.002 {
                    let curvature = 1.5 * ((v2 - v0) - 3. * (v1 - v0));
                    let slope = v2 - v0 - curvature;
                    if slope * (slope + 2. * curvature) < 0. {
                        let peak = v0 - slope * slope / (4. * curvature);
                        if edge(peak) != initial
                            || element
                                .junction_current(peak)
                                .and_then(|(amps, _)| element.surge_margin(peak, amps))
                                .is_some_and(|margin| margin >= 0.)
                        {
                            return true;
                        }
                    }
                }
                if matches!(element, Element::Insulation(_)) {
                    return switching && h > 2e-6;
                }
                // Excitation diodes can be reverse biased throughout a short
                // field transient. Their peak reverse voltage still matters.
                if self.region_plan().excitation_feedback
                    && has_relays
                    && h > 1e-9
                    && delta > limits.bias * (0.02 + 0.02 * scale)
                {
                    return true;
                }
                // An off junction has no storage. A change of bias
                // entirely within its leakage segment cannot set the
                // time scale of an excitation circuit or a disconnected phase.
                if !switching && initial == 0 && h < 1e-9 && scale > 100. && delta > 0.01 * scale {
                    return true;
                }
                if !switching
                    && initial == 0
                    && matches!(element,
                            Element::Rectifier(law) if law.leakage_only(v0.max(v1).max(v2)))
                {
                    return false;
                }
                delta
                    > limits.bias
                        * (if self.layout.game_observations.magnetic_bridge || has_relays {
                            0.06 + 0.025 * scale
                        } else {
                            0.012 + 0.005 * scale
                        })
                    || (switching
                        && (delta > 0.002 * limits.knee
                            || h > 2e-6 * limits.knee
                                && !self.layout.game_observations.magnetic_bridge))
            })
    }

    // The relay can cross its switching level inside the collocation
    // polynomial even when both stage endpoints are on the safe side. Bound
    // curvature before bracketing so the subsequent interval inherits the
    // correct coil current. A split never commits a predicted transition.
    pub(super) fn refine_relay(
        &self,
        old: &[f64],
        stages: &[f64],
        relays: &[usize],
        seconds: f64,
        curvature: f64,
    ) -> bool {
        if relays.is_empty() || seconds < 1e-9 {
            return false;
        }
        let n = self.layout.size;
        relays.iter().any(|&i| {
            let map = &self.layout.mappings[i];
            let voltage = |x: &[f64]| map[0].map_or(0., |j| x[j]) - map[1].map_or(0., |j| x[j]);
            let (a, b, c) = (voltage(old), voltage(stages), voltage(&stages[n..]));
            let error = (3. * b - 2. * a - c).abs();
            let relay = &self.branches[i].element;
            let (lo, hi) = game::dense_bounds(a, b, c);
            let closest = if lo <= 0. && hi >= 0. {
                0.
            } else {
                lo.abs().min(hi.abs())
            };
            let farthest = lo.abs().max(hi.abs());
            let margin = relay
                .relay_margin(closest)
                .unwrap()
                .max(relay.relay_margin(farthest).unwrap());
            if margin >= 0.
                && [a, b, c]
                    .iter()
                    .all(|&v| relay.relay_margin(v).unwrap() < 0.)
            {
                return true;
            }
            error > curvature * (0.0001 + 0.00005 * farthest + 0.001 * (-margin).max(0.))
        })
    }

    pub(super) fn port_crossing(
        &self,
        stages: &[f64],
        relays: &[usize],
        protected: &[(usize, ThermalResistor, f64)],
        rise: &[f64],
        h: f64,
    ) -> bool {
        let n = self.layout.size;
        relays.iter().any(|&i| {
            let map = &self.layout.mappings[i];
            stages.chunks_exact(n).any(|z| {
                let read = |r: Option<usize>| r.map_or(0., |j| z[j]);
                self.branches[i]
                    .element
                    .relay_transition(read(map[0]) - read(map[1]))
                    .is_some()
            })
        }) || protected.iter().any(|&(i, body, limit)| {
            let map = &self.layout.mappings[i];
            // Ignoring cooling gives an upper bound. Most branches
            // cannot trip in this interval and need no second
            // exponential temperature integration.
            let mut possible_rise = rise[i];
            let mut power = [0.; 2];
            let surge = stages.chunks_exact(n).enumerate().any(|(k, z)| {
                let dt = h * [0.75, 0.25][k];
                let read = |r: Option<usize>| r.map_or(0., |j| z[j]);
                let mut watts = (read(map[0]) - read(map[1])) * read(map[2]);
                if let Element::TappedWire(w) = self.branches[i].element {
                    for port in 2..w.ports {
                        watts += (read(map[2 * port - 1]) - read(map[1])) * read(map[2 * port]);
                    }
                }
                power[k] = watts.max(0.);
                possible_rise += power[k] * dt / body.heat_capacity_joules_per_kelvin;
                self.branches[i]
                    .element
                    .surge_margin(read(map[0]) - read(map[1]), read(map[2]))
                    .is_some_and(|margin| margin >= 0.0)
            });
            if surge || possible_rise < limit * (1. - 1e-12) {
                return surge;
            }
            let mid = rise[i] + body.temperature_change(rise[i], power[0], 0.75 * h);
            mid >= limit || mid + body.temperature_change(mid, power[1], 0.25 * h) >= limit
        })
    }
}
