//! Compare independent trajectories at the same physical boundary.
use super::*;

impl TransientCircuit {
    // Compare the contribution of this interval even when both trajectories inherit
    // the same lifetime counters. Torque tolerances use the actual field current.
    pub(in crate::solver::transient) fn gameplay_window_error(
        &self,
        seed: &AcceptedState,
        coarse: &AcceptedState,
        fine: &AcceptedState,
        energy_floor: f64,
        seconds: f64,
    ) -> f64 {
        let mut error = 0.0_f64;
        let mut observe = |a: f64, b: f64, absolute: f64, relative: f64| {
            let difference = (a - b).abs();
            let tolerance = absolute + relative * b.abs();
            if !difference.is_finite() || !tolerance.is_finite() {
                error = f64::INFINITY;
            } else if difference > 0.0 {
                error = error.max(difference / tolerance);
            }
        };
        for (i, branch) in self.branches.iter().enumerate() {
            let old = &seed.measurements.branches[i];
            let a = &coarse.measurements.branches[i];
            let b = &fine.measurements.branches[i];
            for (a, b, old, floor) in [
                (
                    a.voltage_seconds,
                    b.voltage_seconds,
                    old.voltage_seconds,
                    0.01,
                ),
                (
                    a.current_seconds,
                    b.current_seconds,
                    old.current_seconds,
                    1e-6,
                ),
            ] {
                observe((a - old) / seconds, (b - old) / seconds, floor, 0.01);
            }
            for (a, b, old, floor) in [
                (
                    a.voltage_squared_seconds,
                    b.voltage_squared_seconds,
                    old.voltage_squared_seconds,
                    0.01,
                ),
                (
                    a.current_squared_seconds,
                    b.current_squared_seconds,
                    old.current_squared_seconds,
                    1e-6,
                ),
            ] {
                observe(
                    ((a - old) / seconds).sqrt(),
                    ((b - old) / seconds).sqrt(),
                    floor,
                    0.01,
                );
            }
            observe(a.peak_voltage, b.peak_voltage, 0.01, 0.05);
            observe(a.peak_current, b.peak_current, 1e-6, 0.05);
            for (a, b, old) in [
                (a.absorbed_joules, b.absorbed_joules, old.absorbed_joules),
                (a.returned_joules, b.returned_joules, old.returned_joules),
                (
                    a.dissipated_joules,
                    b.dissipated_joules,
                    old.dissipated_joules,
                ),
            ] {
                observe(a - old, b - old, energy_floor, 0.01);
            }
            let torque_scale = match branch.element {
                Element::AcShaft { k, .. } => k.abs(),
                Element::FieldShaft { k, .. } | Element::FieldAcShaft { k, .. } => {
                    let x = &fine.operating_point.branches[i].local_values;
                    k.abs() * (x[4].abs() + x[2].abs() + 1e-6)
                }
                _ => continue,
            };
            observe(
                (a.torque_seconds - old.torque_seconds) / seconds,
                (b.torque_seconds - old.torque_seconds) / seconds,
                1e-6 * torque_scale,
                0.01,
            );
        }
        error
    }

    pub(in crate::solver::transient) async fn refinement_error(
        &self,
        initial: &AcceptedState,
        full: &AcceptedState,
        refined: &AcceptedState,
        accuracy: Accuracy,
        radau: bool,
        step_seconds: f64,
    ) -> Result<f64, Diagnostic> {
        let mut error = 0.0_f64;
        let mut limiter = (None, "none");
        let mut limiting_comparison = (0.0, 0.0);
        let mut record = |branch, quantity, score: f64, comparison| {
            if score > error {
                error = score;
                limiter = (branch, quantity);
                limiting_comparison = comparison;
            }
        };
        let mut electrical_storage_joules = 0.0;
        const SECONDARY_COMMON_MODE_VOLTS: f64 = 2e-6;
        let split_secondary = self.game_interval
            && accuracy.gameplay()
            && accuracy.voltage < SECONDARY_COMMON_MODE_VOLTS;
        let game_inductor_voltage =
            self.game_interval && self.accepted.sampler.channels.is_empty() && accuracy.gameplay();
        let inductor_ports = &self.layout.game_observations.inductor_ports;
        // Use the same full and half steps for both estimates. If a guard fires,
        // normal step rejection retries from the accepted state with strict limits.
        let factor = crate::solver::experiment::options().electrical;
        let mut relaxation = 1.0;
        if factor > 1 && accuracy.gameplay() {
            let continued = initial
                .integration_budget
                .credits()
                .first()
                .is_some_and(|c| c.initialized);
            let safe = initial.sampler.channels.is_empty()
                && self.branches.iter().enumerate().all(|(i, branch)| {
                    let points = [
                        &initial.operating_point.branches[i],
                        &full.operating_point.branches[i],
                        &refined.operating_point.branches[i],
                    ];
                    if !continued {
                        // Uncredited full/half steps must already be smooth on both trajectories.
                        for point in &points[1..] {
                            if (point.voltage - points[0].voltage).abs()
                                > accuracy.voltage + 0.01 * points[0].voltage.abs()
                                || (point.current - points[0].current).abs()
                                    > accuracy.current + 0.01 * points[0].current.abs()
                            {
                                return false;
                            }
                        }
                    }
                    if matches!(
                        branch.element,
                        Element::Relay { .. } | Element::Arc(_) | Element::Impulse { .. }
                    ) {
                        return false;
                    }
                    if matches!(
                        branch.element,
                        Element::Rectifier(_) | Element::Diode { .. }
                    ) {
                        // Endpoint signs alone cannot exclude two commutations in one step.
                        return false;
                    }
                    if let Some((model, row)) = branch.element.thermal_node()
                        && let Some(trip) = model.trip_kelvin
                    {
                        let margin = trip - model.ambient_kelvin;
                        let rise =
                            (points[2].local_values[row] - points[0].local_values[row]).abs();
                        let uncertainty =
                            (points[2].local_values[row] - points[1].local_values[row]).abs();
                        return points.iter().all(|p| {
                            p.local_values[row]
                                + 2.0 * rise
                                + f64::from(factor)
                                    * (uncertainty
                                        + accuracy.energy / model.heat_capacity_joules_per_kelvin)
                                < margin
                        });
                    }
                    true
                });
            if safe {
                relaxation = f64::from(factor);
                crate::solver::experiment::count(&crate::solver::experiment::RELAXED);
            } else {
                crate::solver::experiment::count(&crate::solver::experiment::GUARDED);
            }
        }
        let norm = |a: f64, b: f64, old: f64, absolute: f64| {
            let difference = (a - b).abs();
            let scale = absolute + accuracy.relative * a.abs().max(old.abs());
            let score = if !difference.is_finite() || !scale.is_finite() {
                f64::INFINITY
            } else {
                difference / scale
            };
            (score, (a - b, scale))
        };
        for (((branch, old), coarse), fine) in self
            .branches
            .iter()
            .zip(&initial.operating_point.branches)
            .zip(&full.operating_point.branches)
            .zip(&refined.operating_point.branches)
        {
            crate::solver::cooperative::checkpoint().await;
            if branch.element.thermal_node().is_none() {
                electrical_storage_joules += old.stored_joules.max(fine.stored_joules);
            }
            let mut electrical =
                |quantity, (value, comparison): (f64, (f64, f64)), multiplier: f64| {
                    let value = value / multiplier;
                    let comparison = (comparison.0, comparison.1 * multiplier);
                    let score = if radau { (value / 7.0).sqrt() } else { value };
                    record(Some(branch.id), quantity, score, comparison);
                };
            let mut state_error = |quantity, pair| electrical(quantity, pair, relaxation);
            // Parallel leakage and inductance share a voltage. Bound voltage error by Ohm's law,
            // check current and heat separately, and restore full precision near a trip.
            let voltage_floor = match branch.element {
                Element::Inductor { .. } if game_inductor_voltage => 1e-3,
                Element::ThermalResistor(model)
                    if game_inductor_voltage
                        && inductor_ports.contains(&(branch.positive, branch.negative)) =>
                {
                    let clear_of_trip = model.trip_kelvin.is_none_or(|trip| {
                        let limit = trip - model.ambient_kelvin;
                        [old, coarse, fine].iter().all(|point| {
                            point.local_values[3] * (1.0 + accuracy.relative)
                                + accuracy.energy / model.heat_capacity_joules_per_kelvin
                                < limit
                                && (point.voltage.abs() + 1e-3).powi(2)
                                    < limit
                                        * model.conductance_watts_per_kelvin
                                        * model.ambient_ohms
                        })
                    });
                    if clear_of_trip {
                        (accuracy.current * model.ambient_ohms).min(1e-3)
                    } else {
                        0.0
                    }
                }
                _ => 0.0,
            };
            state_error(
                "voltage (V)",
                norm(
                    fine.voltage,
                    coarse.voltage,
                    old.voltage,
                    accuracy.voltage.max(voltage_floor),
                ),
            );
            state_error(
                "current (A)",
                norm(fine.current, coarse.current, old.current, accuracy.current),
            );
            match branch.element {
                Element::Regulator(_) => {
                    let row = branch
                        .element
                        .detector_row()
                        .expect("regulator detector row");
                    if [
                        fine.local_values[row],
                        coarse.local_values[row],
                        old.local_values[row],
                    ]
                    .iter()
                    .any(|value| *value < 0.0)
                    {
                        return Err(rejected("Negative RMS detector squared voltage"));
                    }
                    state_error(
                        "detector voltage (V)",
                        norm(
                            fine.local_values[row].sqrt(),
                            coarse.local_values[row].sqrt(),
                            old.local_values[row].sqrt(),
                            accuracy.voltage,
                        ),
                    );
                }
                Element::ThermalResistor(_)
                | Element::Rectifier(_)
                | Element::TappedWire(_)
                | Element::Insulation(_)
                | Element::Arc(_) => {
                    let (model, row) = branch.element.thermal_node().unwrap();
                    electrical(
                        "thermal energy (J)",
                        norm(
                            model.heat_capacity_joules_per_kelvin * fine.local_values[row],
                            model.heat_capacity_joules_per_kelvin * coarse.local_values[row],
                            model.heat_capacity_joules_per_kelvin * old.local_values[row],
                            accuracy.energy,
                        ),
                        1.0,
                    );
                }
                Element::Windings(model) => {
                    let (f, c, o) = (&fine.local_values, &coarse.local_values, &old.local_values);
                    let unobserved = split_secondary
                        && self
                            .layout
                            .passive_secondary_components
                            .get(&branch.id)
                            .is_some_and(|component| {
                                initial.sampler.channels.iter().all(|s| {
                                    [s.channel.positive, s.channel.negative].iter().all(|port| {
                                        self.layout.components.get(port) != Some(component)
                                    })
                                })
                            });
                    if unobserved {
                        let common = |x: &[f64]| 0.5 * x[3] + 0.5 * x[5];
                        state_error(
                            "secondary differential voltage (V)",
                            norm(f[3] - f[5], c[3] - c[5], o[3] - o[5], accuracy.voltage),
                        );
                        state_error(
                            "secondary common voltage (V)",
                            norm(common(f), common(c), common(o), SECONDARY_COMMON_MODE_VOLTS),
                        );
                    } else {
                        state_error(
                            "secondary dot potential (V)",
                            norm(f[3], c[3], o[3], accuracy.voltage),
                        );
                        state_error(
                            "secondary return potential (V)",
                            norm(f[5], c[5], o[5], accuracy.voltage),
                        );
                    }
                    state_error(
                        "secondary dot current (A)",
                        norm(f[4], c[4], o[4], accuracy.current),
                    );
                    state_error(
                        "secondary return current (A)",
                        norm(f[6], c[6], o[6], accuracy.current),
                    );
                    let (fp, fs) = model.fluxes(f[2], f[4]);
                    let (cp, cs) = model.fluxes(c[2], c[4]);
                    let (op, os) = model.fluxes(o[2], o[4]);
                    state_error("primary flux (Wb)", norm(fp, cp, op, accuracy.flux));
                    state_error("secondary flux (Wb)", norm(fs, cs, os, accuracy.flux));
                }
                Element::Bipolar(_) | Element::Mosfet(_) => {
                    let (potential, current) = match branch.element {
                        Element::Mosfet(_) => ("gate potential (V)", "gate current (A)"),
                        _ => ("base potential (V)", "base current (A)"),
                    };
                    for (j, quantity, tolerance) in [
                        (3, potential, accuracy.voltage),
                        (4, current, accuracy.current),
                    ] {
                        state_error(
                            quantity,
                            norm(
                                fine.local_values[j],
                                coarse.local_values[j],
                                old.local_values[j],
                                tolerance,
                            ),
                        );
                    }
                    let old_q = branch
                        .element
                        .evaluate(&old.local_values, 0.0)?
                        .into_charge();
                    let fine_q = branch
                        .element
                        .evaluate(&fine.local_values, 0.0)?
                        .into_charge();
                    let coarse_q = branch
                        .element
                        .evaluate(&coarse.local_values, 0.0)?
                        .into_charge();
                    for j in [2, 4] {
                        state_error(
                            "control charge (C)",
                            norm(fine_q[j], coarse_q[j], old_q[j], accuracy.charge),
                        );
                    }
                }
                Element::Capacitor { farads }
                | Element::Diode {
                    junction_farads: farads,
                    ..
                } => state_error(
                    "charge (C)",
                    norm(
                        farads * fine.voltage,
                        farads * coarse.voltage,
                        farads * old.voltage,
                        accuracy.charge,
                    ),
                ),
                Element::Inductor { henries } => state_error(
                    "flux (Wb)",
                    norm(
                        henries * fine.current,
                        henries * coarse.current,
                        henries * old.current,
                        accuracy.flux,
                    ),
                ),
                _ => {}
            }
        }

        // Compare full-step and refined input ramps to bound interpolation error within the
        // filter.
        for ((old, coarse), fine) in initial
            .sampler
            .channels
            .iter()
            .zip(&full.sampler.channels)
            .zip(&refined.sampler.channels)
        {
            for i in 0..4 {
                let (filter, comparison) = norm(
                    fine.poles[i],
                    coarse.poles[i],
                    old.poles[i],
                    accuracy.voltage,
                );
                record(
                    None,
                    "filter voltage (V)",
                    if radau {
                        (filter / 3.0).powf(2.0 / 3.0)
                    } else {
                        filter
                    },
                    comparison,
                );
            }
        }
        // Reversible work can cross zero while substantial electrical or magnetic energy remains.
        // Include that storage in the step's error scale. Accumulated heat and lifetime work can
        // grow independently and must not relax this tolerance.
        let before = initial.energy;
        // Integrate absorbed and supplied work separately. A power zero crossing inside the
        // interval lowers the local quadrature order.
        let crosses_zero = |state: &AcceptedState| {
            state
                .measurements
                .branches
                .iter()
                .zip(&initial.measurements.branches)
                .any(|(v, old)| {
                    v.absorbed_joules > old.absorbed_joules
                        && v.returned_joules > old.returned_joules
                })
        };
        let clipped = radau && (crosses_zero(refined) || crosses_zero(full));
        for (quantity, clipped, coarse, fine, old) in [
            (
                "source supply (J)",
                clipped,
                full.energy.source_supplied_joules,
                refined.energy.source_supplied_joules,
                before.source_supplied_joules,
            ),
            (
                "source absorption (J)",
                clipped,
                full.energy.source_absorbed_joules,
                refined.energy.source_absorbed_joules,
                before.source_absorbed_joules,
            ),
            (
                "dissipation (J)",
                false,
                full.energy.dissipated_joules,
                refined.energy.dissipated_joules,
                before.dissipated_joules,
            ),
        ] {
            let (ledger, comparison) = norm(
                fine - old,
                coarse - old,
                electrical_storage_joules,
                accuracy.energy,
            );
            record(
                None,
                quantity,
                if radau && !clipped {
                    (ledger / 7.0).sqrt()
                } else {
                    ledger
                },
                comparison,
            );
        }
        if radau {
            let h = step_seconds;
            for (index, (((a, b), old), point)) in refined
                .measurements
                .branches
                .iter()
                .zip(&full.measurements.branches)
                .zip(&initial.measurements.branches)
                .zip(&initial.operating_point.branches)
                .enumerate()
            {
                crate::solver::cooperative::checkpoint().await;
                for (quantity, fine, coarse, previous, clipped) in [
                    (
                        "absorbed work (J)",
                        a.absorbed_joules,
                        b.absorbed_joules,
                        old.absorbed_joules,
                        clipped,
                    ),
                    (
                        "returned work (J)",
                        a.returned_joules,
                        b.returned_joules,
                        old.returned_joules,
                        clipped,
                    ),
                    (
                        "dissipated work (J)",
                        a.dissipated_joules,
                        b.dissipated_joules,
                        old.dissipated_joules,
                        false,
                    ),
                ] {
                    let (work, comparison) = norm(
                        fine - previous,
                        coarse - previous,
                        electrical_storage_joules,
                        accuracy.energy,
                    );
                    record(
                        Some(point.id),
                        quantity,
                        if clipped { work } else { (work / 7.0).sqrt() },
                        comparison,
                    );
                }
                let torque_per_ampere = match self.branches[index].element {
                    Element::AcShaft { k, .. } => k.abs(),
                    Element::FieldAcShaft { k, .. } | Element::FieldShaft { k, .. } => {
                        k.abs()
                            * (point.local_values[4].abs() + point.current.abs() + accuracy.current)
                    }
                    _ => 0.0,
                };
                if torque_per_ampere > 0.0 {
                    let (torque, comparison) = norm(
                        (a.torque_seconds - old.torque_seconds) / h,
                        (b.torque_seconds - old.torque_seconds) / h,
                        torque_per_ampere * point.current,
                        torque_per_ampere * accuracy.current,
                    );
                    record(
                        Some(point.id),
                        "mean torque (N m)",
                        (torque / 7.0).powf(2.0 / 3.0),
                        comparison,
                    );
                }
                for (quantity, fine, coarse, previous, old_value, tolerance) in [
                    (
                        "mean voltage (V)",
                        a.voltage_seconds,
                        b.voltage_seconds,
                        old.voltage_seconds,
                        point.voltage,
                        accuracy.voltage,
                    ),
                    (
                        "mean current (A)",
                        a.current_seconds,
                        b.current_seconds,
                        old.current_seconds,
                        point.current,
                        accuracy.current,
                    ),
                ] {
                    let (moment, comparison) = norm(
                        (fine - previous) / h,
                        (coarse - previous) / h,
                        old_value,
                        tolerance,
                    );
                    record(
                        Some(point.id),
                        quantity,
                        (moment / 7.0).powf(2.0 / 3.0),
                        comparison,
                    );
                }
                for (quantity, fine, coarse, previous, old_value, tolerance) in [
                    (
                        "RMS voltage (V)",
                        a.voltage_squared_seconds,
                        b.voltage_squared_seconds,
                        old.voltage_squared_seconds,
                        point.voltage,
                        accuracy.voltage,
                    ),
                    (
                        "RMS current (A)",
                        a.current_squared_seconds,
                        b.current_squared_seconds,
                        old.current_squared_seconds,
                        point.current,
                        accuracy.current,
                    ),
                ] {
                    let (rms, comparison) = norm(
                        ((fine - previous) / h).sqrt(),
                        ((coarse - previous) / h).sqrt(),
                        old_value,
                        tolerance,
                    );
                    record(
                        Some(point.id),
                        quantity,
                        (rms / 7.0).powf(2.0 / 3.0),
                        comparison,
                    );
                }
            }
        }
        // Interior floor refinements can occupy the same representable output time.
        // Compare their state and conservation above. Window moments are observed at
        // ordered boundaries, with a physical interval for both quadratures.
        if accuracy.gameplay()
            && (radau
                || step_seconds > accuracy.minimum_step
                    && initial.time_seconds < refined.time_seconds)
        {
            let observations =
                self.gameplay_window_error(initial, full, refined, accuracy.energy, step_seconds);
            record(None, "gameplay observations", observations, (0.0, 0.0));
        }
        if !error.is_finite() {
            return Err(rejected("Non-finite adaptive error estimate"));
        }
        if let (
            Some(id),
            "secondary dot potential (V)"
            | "secondary return potential (V)"
            | "secondary differential voltage (V)"
            | "secondary common voltage (V)",
        ) = limiter
        {
            crate::solver::progress::winding_error(id, error, || {
                let i = self.layout.branch_indices[&id];
                let coarse = &full.operating_point.branches[i];
                let fine = &refined.operating_point.branches[i];
                let (a, b) = (&coarse.local_values, &fine.local_values);
                let Element::Windings(model) = &self.branches[i].element else {
                    unreachable!()
                };
                let (fp, fs) = model.fluxes(a[2], a[4]);
                let (gp, gs) = model.fluxes(b[2], b[4]);
                let dot = a[3] - b[3];
                let ret = a[5] - b[5];
                [
                    dot,
                    ret,
                    dot - ret,
                    0.5 * (dot + ret),
                    a[4] - b[4],
                    fp - gp,
                    fs - gs,
                    coarse.stored_joules - fine.stored_joules,
                ]
            });
        }
        let physical = limiter.0.map(|id| {
            let old = &initial.operating_point.branches[self.layout.branch_indices[&id]];
            (
                limiting_comparison.0,
                limiting_comparison.1,
                old.voltage,
                old.current,
            )
        });
        crate::solver::progress::physical_error(
            if radau {
                "Radau pair"
            } else {
                "backward Euler"
            },
            initial.time_seconds,
            step_seconds,
            limiter.0,
            limiter.1,
            error,
            physical,
        );
        Ok(error)
    }
}
