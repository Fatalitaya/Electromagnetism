//! Stage observations and heat are accumulated on the trial only. The
//! ledger is closed for the actual prefix, including a protection bracket.
use super::*;

pub(super) struct RadauStep<'a> {
    pub start: &'a [f64],
    pub first: &'a [f64],
    pub seconds: f64,
    pub complete: bool,
}

#[derive(Default)]
pub(super) struct PortWork {
    integrated_seconds: f64,
    dissipation: f64,
    supplied: f64,
    absorbed: f64,
    pub(super) damping: f64,
}

impl PortWork {
    pub(super) fn integrate(
        &mut self,
        circuit: &TransientCircuit,
        state: &mut AcceptedState,
        readings: &mut [(f64, f64)],
        rise: &mut [f64],
        phases: &[f64],
        x: &[f64],
        crossing: bool,
        heat: &[[f64; 2]],
        stage: usize,
        dt: f64,
        physical_seconds: f64,
        radau: Option<RadauStep<'_>>,
    ) -> Result<()> {
        self.integrated_seconds += dt;
        let read = |r: Option<usize>| r.map_or(0., |k| x[k]);
        for (i, b) in circuit.branches.iter().enumerate() {
            let map = &circuit.layout.mappings[i];
            let v = read(map[0]) - read(map[1]);
            let amps = read(map[2]);
            let mut watts = v * amps;
            let mut loss = 0.;
            let mut external = 0.;
            let m = &mut state.measurements.branches[i];
            if let Element::Rectifier(model) = b.element {
                let region = u64::from(model.region(v));
                if m.commutations & 255 != region {
                    m.commutations = if m.commutations > u64::MAX >> 8 {
                        // An overflowing sequence cannot qualify for reuse.
                        u64::MAX
                    } else {
                        (m.commutations << 8) | region
                    };
                }
            }
            match b.element {
                Element::DcVoltageSource { .. } | Element::SineVoltageSource { .. } => {
                    external = watts
                }
                Element::AcShaft { .. }
                | Element::ShaftBoundary { .. }
                | Element::FieldAcShaft { .. } => {
                    external = watts;
                    let field_amps = map.get(4).map_or(0., |&r| read(r));
                    m.torque_seconds += dt * b.element.shaft_torque(phases[i], amps, field_amps);
                    if !m.torque_seconds.is_finite() {
                        return decline("Nonfinite integrated shaft torque");
                    }
                }
                Element::Regulator(_) => {
                    watts += (read(map[3]) - read(map[1])) * read(map[4]);
                    if read(map[b.element.detector_row().unwrap()]) < 0. {
                        return decline("RMS detector needs a shorter interval");
                    }
                }
                Element::Relay { .. } => {
                    if !crossing && b.element.relay_transition(v).is_some() {
                        return decline("Relay changes state");
                    }
                    watts += (read(map[3]) - read(map[5])) * read(map[4]);
                    loss = watts.max(0.);
                }
                Element::Bipolar(_) | Element::Mosfet(_) | Element::BatteryContact { .. } => {
                    let u = read(map[3]) - read(map[1]);
                    watts += u * read(map[4]);
                    loss = b
                        .element
                        .transport(&[v, 0., amps, u, read(map[4])])?
                        .loss(v, u);
                    if loss < 0. {
                        return decline("Non-passive controlled port");
                    }
                }
                Element::Audio(ref a) => {
                    loss = a.ohms * amps * amps;
                    external = watts - loss;
                }
                Element::Resistor { ohms } | Element::Meter { ohms } => loss = ohms * amps * amps,
                Element::Windings(w) => {
                    let j = read(map[4]);
                    watts += (read(map[3]) - read(map[5])) * j;
                    loss = w.primary_ohms * amps * amps + w.secondary_ohms * j * j;
                }
                Element::IdealTransformer { .. }
                | Element::Mixer { .. }
                | Element::ControlledGain { .. }
                | Element::AntennaPair { .. } => {
                    watts += (read(map[3]) - read(map[5])) * read(map[4]);
                    if matches!(b.element, Element::AntennaPair { .. }) {
                        loss = watts.max(0.);
                    }
                }
                Element::Rectifier(_)
                | Element::Insulation(_)
                | Element::ThermalResistor(_)
                | Element::TappedWire(_) => {
                    if let Element::TappedWire(w) = b.element {
                        for port in 2..w.ports {
                            watts += (read(map[2 * port - 1]) - read(map[1])) * read(map[2 * port]);
                        }
                    }
                    let (body, _) = b.element.thermal_node().unwrap();
                    let capacity = body.heat_capacity_joules_per_kelvin;
                    let power = watts.max(0.);
                    let delta =
                        heat[i][stage] * (power - body.conductance_watts_per_kelvin * rise[i]);
                    rise[i] += delta;
                    loss = (power - delta * capacity / dt).max(0.);
                    if !rise[i].is_finite()
                        || rise[i] < 0.
                        || !crossing
                            && b.element
                                .thermal_protection_margin(rise[i], v, amps)
                                .is_some_and(|margin| margin >= 0.0)
                    {
                        return decline("Port trajectory needs protection localization");
                    }
                }
                Element::Diode { .. } => {
                    loss = b.element.passive_stamp(v, amps).unwrap()?.dissipated_watts;
                }
                _ => {}
            }
            if !watts.is_finite() || !loss.is_finite() {
                return decline("Nonfinite port work");
            }
            // The two Radau samples alone can miss an interior extremum or
            // a return of energy near a zero crossing. Use the same dense
            // polynomial as the detailed path. For directional work defer
            // both contributions until the second stage.
            let mut work = None;
            let winding = matches!(b.element, Element::Windings(_));
            if let Some(step) = &radau {
                let storage = matches!(
                    b.element,
                    Element::Capacitor { .. } | Element::Inductor { .. }
                );
                let directional = winding
                    || storage
                    || matches!(
                        b.element,
                        Element::Meter { .. }
                            | Element::FieldAcShaft { .. }
                            | Element::AcShaft { .. }
                            | Element::SineVoltageSource { .. }
                            | Element::DcVoltageSource { .. }
                    );
                if !step.complete {
                    if directional {
                        work = Some((0., 0.));
                    }
                } else {
                    let node = |x: &[f64], k: usize| map[k].map_or(0., |r| x[r]);
                    let v0 = node(step.start, 0) - node(step.start, 1);
                    let i0 = node(step.start, 2);
                    // A port interval may bracket a discontinuity that the
                    // detailed path would have split. A quadratic through a
                    // jump followed by a plateau invents an overshoot. Keep
                    // the measured stages there and reconstruct smooth arcs.
                    let peak = |a: f64, b: f64, c: f64| {
                        let sampled = a.abs().max(b.abs()).max(c.abs());
                        if (3. * b - 2. * a - c).abs() > 0.1 * sampled {
                            return sampled;
                        }
                        let quadratic = Collocation::Radau.curvature(a, b, c);
                        let linear = c - a - quadratic;
                        let vertex = -0.5 * linear / quadratic;
                        if (0.0..1.0).contains(&vertex) {
                            sampled.max((a + vertex * (linear + vertex * quadratic)).abs())
                        } else {
                            sampled
                        }
                    };
                    m.peak_voltage = m.peak_voltage.max(peak(v0, readings[i].0, v));
                    m.peak_current = m.peak_current.max(peak(i0, readings[i].1, amps));
                    if let Element::Inductor { henries } = b.element {
                        work = Some(storage_work(
                            henries,
                            i0,
                            Some(readings[i].1),
                            amps,
                            Collocation::Radau,
                        )?);
                    } else if let Element::Capacitor { farads } = b.element {
                        work = Some(storage_work(
                            farads,
                            v0,
                            Some(readings[i].0),
                            v,
                            Collocation::Radau,
                        )?);
                    } else if directional {
                        let power = |x: &[f64], main: f64| {
                            if winding {
                                main + (node(x, 3) - node(x, 5)) * node(x, 4)
                            } else {
                                main
                            }
                        };
                        let start = power(step.start, v0 * i0);
                        let first = power(step.first, readings[i].0 * readings[i].1);
                        // A meter can straddle an ideal switching edge. Its
                        // terminal power may jump, so do not extrapolate a
                        // reversal from a steep change of one sign.
                        let [absorbed, returned] = if matches!(b.element, Element::Meter { .. })
                            && (3. * first - 2. * start - watts).abs()
                                > 0.1 * start.abs().max(first.abs()).max(watts.abs())
                        {
                            [1., -1.].map(|sign| {
                                step.seconds
                                    * (0.75 * (sign * first).max(0.)
                                        + 0.25 * (sign * watts).max(0.))
                            })
                        } else {
                            Collocation::Radau.directional_work(step.seconds, [start, first, watts])
                        };
                        work = Some((absorbed, returned));
                    }
                }
            }
            if radau.is_none() {
                m.peak_voltage = m.peak_voltage.max(readings[i].0.abs()).max(v.abs());
                m.peak_current = m.peak_current.max(readings[i].1.abs()).max(amps.abs());
            }
            m.accumulate_sample::<false>(
                [readings[i].0, readings[i].1],
                [v, amps],
                dt,
                physical_seconds,
                watts,
                loss,
                work,
            )?;
            readings[i] = (v, amps);
            self.dissipation += dt * loss;
            if let Some((absorbed, returned)) = work
                && matches!(
                    b.element,
                    Element::AcShaft { .. }
                        | Element::FieldAcShaft { .. }
                        | Element::SineVoltageSource { .. }
                        | Element::DcVoltageSource { .. }
                )
            {
                self.supplied += returned;
                self.absorbed += absorbed;
            } else {
                self.supplied += dt * (-external).max(0.);
                self.absorbed += dt * external.max(0.);
            }
        }

        Ok(())
    }

    pub(super) fn integrate_damping(
        &mut self,
        circuit: &TransientCircuit,
        storage: &[usize],
        old: &[f64],
        stages: &[f64],
        x: &[f64],
        shifts: &[f64],
    ) {
        for &i in storage {
            let map = &circuit.layout.mappings[i];
            // For Radau the positive algebraic damping equals the
            // quadratic storage of h*(k1-k2)/4.
            let delta = |k: usize| map[k].map_or(0., |r| 1.5 * stages[r] - 0.5 * x[r] - old[r]);
            self.damping += match circuit.branches[i].element {
                Element::Capacitor { farads }
                | Element::Diode {
                    junction_farads: farads,
                    ..
                } => {
                    0.5 * farads
                        * (delta(0) - delta(1) - shifts.get(i).copied().unwrap_or(0.)).powi(2)
                }
                Element::Inductor { henries } => 0.5 * henries * delta(2).powi(2),
                Element::Bipolar(_) | Element::Mosfet(_) => {
                    let (a, b) = circuit.branches[i].element.control_capacitances().unwrap();
                    0.5 * (a * (delta(3) - delta(1)).powi(2) + b * (delta(3) - delta(0)).powi(2))
                }
                Element::Windings(w) => w.energy(delta(2), delta(4)),
                _ => 0.,
            }
        }
    }
}

impl TransientCircuit {
    pub(super) async fn finish_port(
        &self,
        mut state: AcceptedState,
        end: f64,
        x: &mut [f64],
        rise: &[f64],
        work: &PortWork,
    ) -> Result<AcceptedState> {
        let PortWork {
            integrated_seconds,
            dissipation,
            supplied,
            absorbed,
            damping,
        } = *work;
        let start = self.accepted.time_seconds;
        let duration = end - state.measurements.window_start;
        let measured = (start - state.measurements.window_start) + integrated_seconds;
        // The local integration clock resolves shorter intervals than a
        // world timestamp. Express the mean and RMS weights on the rounded
        // window when one clock ulp matters for a short protection prefix.
        // Preserve the physical work, charge, peaks and event time.
        let error = (duration - measured).abs();
        let rescale = error > 1e-10 * duration
            && error <= end.next_up() - end
            && duration > 0.
            && measured > 0.;
        for moments in &mut state.measurements.branches {
            if rescale {
                let weight = duration / measured;
                moments.voltage_seconds *= weight;
                moments.current_seconds *= weight;
                moments.voltage_squared_seconds *= weight;
                moments.current_squared_seconds *= weight;
                moments.torque_seconds *= weight;
            }
            // Sums cannot recover from overflow and peaks only grow.
            // Validate the complete trial, including a bracketed prefix.
            moments.validate_moments()?;
        }
        for (i, b) in self.branches.iter().enumerate() {
            if let Some((_, k)) = b.element.thermal_node() {
                x[self.layout.mappings[i][k].unwrap()] = rise[i];
            }
        }
        let point = dc::point(&self.branches, end, &self.layout, &x).await?;
        let energy = &mut state.energy;
        let delta = energy.balance_residual_joules();
        energy.stored_joules = point.branches.iter().map(|b| b.stored_joules).sum();
        energy.dissipated_joules += dissipation;
        if damping < -1e-10 {
            return decline("Non-passive reduced integration");
        }
        energy.numerical_damping_joules += damping.max(0.);
        energy.record_external_work(absorbed, supplied);
        // Include rounding of the lifetime ledger when extracting a
        // short interval at a large world time. Keep the physical budget.
        let roundoff = 4.
            * f64::EPSILON
            * (energy.source_supplied_joules.abs()
                + energy.source_absorbed_joules.abs()
                + energy.dissipated_joules.abs());
        if !energy.is_finite()
            || (energy.balance_residual_joules() - delta).abs()
                > roundoff
                    + Accuracy::GAME_ENERGY_JOULES
                    + 2e-9 * (supplied + absorbed + dissipation)
        {
            if crate::solver::experiment::options().diagnostics {
                eprintln!(
                    "energy change={} external={}",
                    energy.balance_residual_joules() - delta,
                    supplied + absorbed + dissipation
                );
            }
            return decline("Reduced window violates energy balance");
        }
        state.operating_point = Arc::new(point);
        state.time_seconds = end;
        state.source_phases = self.phases_after(&self.accepted, end - start).await?;
        Ok(state)
    }
}
