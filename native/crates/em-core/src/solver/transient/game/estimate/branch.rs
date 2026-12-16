//! Embedded error estimates at a branch, in acceptance order.
use super::*;

#[derive(Clone, Copy)]
struct BranchSample<'a> {
    i: usize,
    branch: &'a DcBranch,
    old: &'a dc::BranchOperatingPoint,
    first: &'a dc::BranchOperatingPoint,
    last: &'a dc::BranchOperatingPoint,
    record: Option<&'a bridge::Record>,
    electrical: f64,
    recent_volts: f64,
    recent_amps: f64,
    sampled: bool,
    load: bool,
    hidden_wire: bool,
    moment_relative: f64,
    peak_relative: f64,
    absolute_share: f64,
}

impl TransientCircuit {
    pub(super) fn estimate_branch(
        &self,
        samples: &Samples<'_>,
        i: usize,
        credit: &mut BranchBudget,
        peaks: &mut Vec<(f64, f64)>,
        estimates: &mut Estimates,
        limit: &mut Limit,
    ) -> Result<(), SolveError> {
        let Step { h, rule, .. } = samples.step;
        let branch = &self.branches[i];
        let record = samples.records.and_then(|r| r[i].as_ref());
        let game_windows = samples.game_windows;
        let a = samples.a;
        let b = samples.b;
        let probes = samples.probes;
        let Carrier {
            electrical,
            envelope,
            tracking,
            ..
        } = *samples.carrier;
        let observations = &self.layout.game_observations;
        let old = &self.accepted.operating_point.branches[i];
        let mut compare =
            |quantity: &'static str, low: f64, high: f64, floor: f64, relative: f64| {
                let ratio = (low - high).abs() / (floor + relative * high.abs());
                let score = if ratio.is_finite() {
                    ratio
                } else {
                    f64::INFINITY
                };
                if score > limit.error {
                    limit.error = score;
                    limit.limiter = (Some(branch.id), quantity);
                    limit.physical = Some((
                        low - high,
                        floor + relative * high.abs(),
                        old.voltage,
                        old.current,
                    ));
                }
                score
            };
        let first = &a.branches[i];
        let last = &b.branches[i];
        let peak = |v, u, w| {
            let (min, max) = dense_bounds_with(rule, v, u, w);
            min.abs().max(max.abs())
        };
        peaks.push((
            peak(old.voltage, first.voltage, last.voltage),
            peak(old.current, first.current, last.current),
        ));
        // Subscription changes take effect immediately, even on a reused layout.
        let sampled = probes.is_some_and(|map| map.sampled(i));
        let kind = observations.kinds[i];
        let internal = (kind == ObservationKind::Internal || observations.winding_connections[i])
            && !matches!(branch.element, Element::ThermalResistor(m)
                    if m.trip_kelvin.is_some() || m.coefficient_per_kelvin != 0.0)
            && !sampled;
        // Keep the base relative multiplier on instrumented ports.
        let electrical = if electrical > 1.0 && sampled {
            1.0
        } else {
            electrical
        };
        // Near zero crossings use half the recent peak as a scale for
        // moments and storage. Peak and waveform checks stay independent.
        let (recent_volts, recent_amps) = envelope.map_or((0., 0.), |p| {
            let (volts, amps) = p.envelope[i];
            (0.5 * volts, 0.5 * amps)
        });
        let moment_relative = electrical * if internal { 0.05 } else { 0.03 };
        let peak_relative =
            (if tracking { 1.0 } else { electrical }) * if internal { 0.10 } else { 0.05 };
        let absolute_share = if observations.magnetic_bridge {
            f64::from(!credit.initialized)
        } else {
            h / 0.05
        };
        credit.initialized = true;
        // AC instruments can lose all signed prefix allowance at a zero
        // crossing. Keep their independent instantaneous and sample checks.
        let load = game_windows && !sampled && kind == ObservationKind::Load;
        let hidden_wire = game_windows && internal && kind == ObservationKind::Internal;

        let sample = BranchSample {
            i,
            branch,
            old,
            first,
            last,
            record,
            electrical,
            recent_volts,
            recent_amps,
            sampled,
            load,
            hidden_wire,
            moment_relative,
            peak_relative,
            absolute_share,
        };
        self.estimate_moments(samples, sample, credit, &mut compare, peaks, estimates);
        self.estimate_work(samples, sample, credit, &mut compare, estimates)?;
        self.estimate_storage(
            samples,
            sample,
            &mut compare,
            &mut estimates.storage_defect_joules,
        )?;
        self.estimate_protection(samples.step, sample, &mut compare)
    }

    fn estimate_moments(
        &self,
        samples: &Samples<'_>,
        sample: BranchSample<'_>,
        credit: &mut BranchBudget,
        compare: &mut impl FnMut(&'static str, f64, f64, f64, f64) -> f64,
        _peaks: &mut [(f64, f64)],
        estimates: &mut Estimates,
    ) {
        let Step { h, rule, .. } = samples.step;
        let BranchSample {
            old,
            first,
            last,
            electrical,
            load,
            hidden_wire,
            moment_relative,
            peak_relative,
            ..
        } = sample;
        #[cfg(not(feature = "window-observations"))]
        let BranchSample {
            i,
            record,
            recent_volts,
            recent_amps,
            ..
        } = sample;
        #[cfg(not(feature = "window-observations"))]
        let Samples {
            a,
            b,
            probes,
            phases,
            curves,
            moments,
            ..
        } = samples;
        #[cfg(not(feature = "window-observations"))]
        let Step {
            radau, accuracy, ..
        } = samples.step;
        #[cfg(not(feature = "window-observations"))]
        let observations = &self.layout.game_observations;
        let peak = |v, u, w| {
            let (min, max) = dense_bounds_with(rule, v, u, w);
            min.abs().max(max.abs())
        };
        let windowed = cfg!(feature = "window-observations") || load;
        let mut window = windowed.then(|| {
            let window = credit.window.get_or_insert_with(Default::default);
            window.seconds += h;
            window
        });
        #[cfg(feature = "window-observations")]
        let mut square_seconds = [0.0; 2];
        for (_channel, ([mean, rms, crest], v, u, w, floor)) in [
            (
                ["mean voltage (V)", "RMS voltage (V)", "peak voltage (V)"],
                old.voltage,
                first.voltage,
                last.voltage,
                GameAccuracy::VOLTS * electrical,
            ),
            (
                ["mean current (A)", "RMS current (A)", "peak current (A)"],
                old.current,
                first.current,
                last.current,
                GameAccuracy::AMPS * electrical,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            if hidden_wire && !cfg!(feature = "window-observations") {
                // The accepted trajectory still supplies the reading and peak.
                continue;
            }
            if let Some(credit) = window.as_deref_mut() {
                let (moment_errors, square) = credit.moments[_channel].advance(
                    h,
                    credit.seconds,
                    [v, u, w],
                    floor,
                    if load {
                        GameAccuracy::WINDOW_RELATIVE
                    } else {
                        moment_relative
                    },
                    rule,
                );
                #[cfg(feature = "window-observations")]
                {
                    square_seconds[_channel] = square;
                }
                #[cfg(not(feature = "window-observations"))]
                estimates
                    .ripple_readings
                    .push((i, _channel, h * rule.mean(v, u, w), square));
                for (quantity, (defect, remaining)) in [mean, rms].into_iter().zip(moment_errors) {
                    if remaining < 0.0 || !remaining.is_finite() {
                        compare(quantity, f64::INFINITY, 0.0, 1.0, 0.0);
                    } else {
                        compare(quantity, defect, 0.0, remaining.max(f64::MIN_POSITIVE), 0.0);
                    }
                }
                compare(
                    crest,
                    v.abs().max(w.abs()),
                    peak(v, u, w),
                    floor,
                    peak_relative,
                );
                continue;
            }
            #[cfg(not(feature = "window-observations"))]
            if let Some(rec) = record.filter(|rec| rec.high[_channel].peak > 0.0) {
                let low = rec.low[_channel];
                let high = rec.high[_channel];
                compare(mean, low.mean, high.mean, floor, moment_relative);
                compare(
                    rms,
                    low.square.sqrt(),
                    high.square.sqrt(),
                    floor,
                    moment_relative,
                );
                compare(crest, low.peak, high.peak, floor, peak_relative);
                estimates
                    .ripple_readings
                    .push((i, _channel, h * high.mean, h * high.square));
                if _channel == 0 {
                    _peaks[i].0 = high.peak;
                } else {
                    _peaks[i].1 = high.peak;
                }
                continue;
            }
            let endpoint_peak = v.abs().max(w.abs());
            #[cfg(feature = "window-observations")]
            let low_peak = endpoint_peak;
            #[cfg(not(feature = "window-observations"))]
            let low_peak = {
                let mut low_peak = endpoint_peak;
                let mut low_mean = 0.5 * (v + w);
                let mut low_square = (v * v + v * w + w * w) / 3.0;
                let mut high_mean = rule.mean(v, u, w);
                let mut high_square = rule.mean(v * v, u * u, w * w);
                if let Some(k) = curves
                    .as_ref()
                    .map(|b| b[i][_channel])
                    .filter(|&k| k != 0.0)
                {
                    if let Some(moments) = moments {
                        (low_mean, low_square) = moments.integrate(v, w, k);
                        (high_mean, high_square) = moments.integrate(v, w, rule.curvature(v, u, w));
                        estimates.ripple_readings.push((
                            i,
                            _channel,
                            h * high_mean,
                            h * high_square,
                        ));
                    }
                    low_peak = peak(v, v + (w - v) / 3.0 - k * 2.0 / 9.0, w);
                } else if _channel == 1
                    && radau
                    && accuracy.gameplay()
                    && let Some(k) = self.current_curvature(i, h, [a, b], &phases[1], *probes)
                {
                    // For y = v + (w-v)t + k t(t-1), integrate y^2 in an
                    // orthogonal basis. Radau weights alone miss cubic
                    // and quartic terms even on an exact quadratic.
                    let square =
                        |mean: f64, k: f64| mean * mean + (w - v).powi(2) / 12.0 + k * k / 180.0;
                    let node = rule.node();
                    let predicted = v + (w - v) * node + k * node * (node - 1.0);
                    if !observations.mixer_drives.is_empty() {
                        low_peak = peak(v, predicted, w);
                    }
                    low_mean -= k / 6.0;
                    low_square = square(low_mean, k);
                    if !observations.mixer_drives.is_empty() {
                        high_square = square(high_mean, rule.curvature(v, u, w));
                        estimates.current_squares.push((i, h * high_square));
                    }
                }
                let amplitude = if _channel == 0 {
                    recent_volts
                } else {
                    recent_amps
                };
                let floor = floor + amplitude * moment_relative;
                compare(mean, low_mean, high_mean, floor, moment_relative);
                compare(
                    rms,
                    low_square.sqrt(),
                    high_square.sqrt(),
                    floor,
                    moment_relative,
                );
                low_peak
            };
            compare(crest, low_peak, peak(v, u, w), floor, peak_relative);
        }
        #[cfg(feature = "window-observations")]
        estimates.squared_readings.push(square_seconds);
    }

    fn estimate_work(
        &self,
        samples: &Samples<'_>,
        sample: BranchSample<'_>,
        credit: &mut BranchBudget,
        compare: &mut impl FnMut(&'static str, f64, f64, f64, f64) -> f64,
        estimates: &mut Estimates,
    ) -> Result<(), SolveError> {
        let Step {
            h, rule, accuracy, ..
        } = samples.step;
        let BranchSample {
            i,
            branch,
            old,
            first,
            last,
            record,
            load,
            hidden_wire,
            absolute_share,
            ..
        } = sample;
        let game_windows = samples.game_windows;
        let Samples {
            phases,
            curves,
            magnetic,
            ..
        } = samples;
        // Spend only previously earned allowance. Candidate-local credits follow the
        // accepted trajectory through rejection, cooperative retries and event bisection.
        let mut integral =
            |slot: usize, quantity, low: f64, high: f64, magnitude: f64, absolute_floor: f64| {
                // Refined trials spend this allowance when independent full and
                // half-step trajectories have both completed.
                let defect = if cfg!(feature = "refined-window-observations") {
                    0.0
                } else {
                    (low - high).abs()
                };
                // The absolute allowance belongs to this observation window. An
                // abrupt switch can spend it early. Carry only the unused balance
                // through subsequent accepted intervals.
                let allowance = credit.work[slot]
                    + if load && slot < 2 {
                        GameAccuracy::WINDOW_RELATIVE * magnitude + h * GameAccuracy::WATTS
                    } else {
                        0.03 * magnitude + absolute_share * absolute_floor
                    };
                let score = compare(quantity, defect, 0.0, allowance.max(f64::MIN_POSITIVE), 0.0);
                credit.work[slot] = (allowance - defect).max(0.0);
                score
            };
        let quadrature = |v: f64, u: f64, w: f64| {
            (
                h * 0.5 * (v + w),
                h * rule.mean(v, u, w),
                h * rule.mean(v.abs(), u.abs(), w.abs()),
            )
        };
        let storage = match branch.element {
            Element::Capacitor { farads } => {
                Some((farads, old.voltage, first.voltage, last.voltage))
            }
            Element::Inductor { henries } => {
                Some((henries, old.current, first.current, last.current))
            }
            _ => None,
        };
        if let Some([low, high]) = record.and_then(|r| r.work) {
            integral(
                0,
                "absorbed work (J)",
                low.0,
                high.0,
                high.0,
                accuracy.energy,
            );
            integral(
                1,
                "returned work (J)",
                low.1,
                high.1,
                high.1,
                accuracy.energy,
            );
        } else if let Some((scale, start, stage, end)) = storage {
            let predicted = curves
                .as_ref()
                .map(|b| b[i][usize::from(matches!(branch.element, Element::Inductor { .. }))])
                .filter(|&k| k != 0.0)
                .map(|k| start + (end - start) / 3.0 - k * 2.0 / 9.0);
            let linear = storage_work(scale, start, predicted, end, rule)?;
            let dense = storage_work(scale, start, Some(stage), end, rule)?;
            let absorbed = integral(
                0,
                "absorbed work (J)",
                linear.0,
                dense.0,
                dense.0,
                accuracy.energy,
            );
            let returned = integral(
                1,
                "returned work (J)",
                linear.1,
                dense.1,
                dense.1,
                accuracy.energy,
            );
            let score = absorbed.max(returned);
            if score > 1.0
                && estimates.storage_retry.is_none_or(|(old, _)| score > old)
                && let Some((fraction, _)) = storage_extremum(start, stage, end, rule)
            {
                estimates.storage_retry = Some((score, fraction));
            }
        } else if game_windows
            && matches!(
                branch.element,
                Element::Windings(_)
                    | Element::AcShaft { .. }
                    | Element::SineVoltageSource { .. }
                    | Element::DcVoltageSource { .. }
            )
        {
            let [v, u, w] = [old, first, last].map(|p| p.observed_watts);
            let low = rule.directional_work(h, [v, v + rule.node() * (w - v), w]);
            let high = rule.directional_work(h, [v, u, w]);
            estimates.directional.push((i, high));
            for (slot, name) in ["absorbed work (J)", "returned work (J)"]
                .into_iter()
                .enumerate()
            {
                integral(
                    slot,
                    name,
                    low[slot],
                    high[slot],
                    high[slot],
                    accuracy.energy,
                );
            }
        } else if !hidden_wire {
            for (slot, sign, quantity) in [
                (0, 1.0, "absorbed work (J)"),
                (1, -1.0, "returned work (J)"),
            ] {
                let [v, u, w] = [old, first, last].map(|p| (sign * p.observed_watts).max(0.0));
                let (mut low, high, magnitude) = quadrature(v, u, w);
                if matches!(branch.element, Element::AcShaft { .. })
                    && let Some(curves) = curves
                {
                    let predicted =
                        old.current + (last.current - old.current) / 3.0 - 2.0 * curves[i][1] / 9.0;
                    let volts = old.voltage + (last.voltage - old.voltage) / 3.0;
                    low = h * rule.mean(v, (sign * volts * predicted).max(0.0), w);
                }
                integral(slot, quantity, low, high, magnitude, accuracy.energy);
            }
        }
        let (low, high, magnitude) = quadrature(
            old.dissipated_watts,
            first.dissipated_watts,
            last.dissipated_watts,
        );
        if magnetic.is_some()
            && matches!(branch.element, Element::Resistor { .. })
            && let Some([l, u]) = record.and_then(|r| r.work)
        {
            integral(2, "dissipation (J)", l.0, u.0, u.0, accuracy.energy);
        } else {
            integral(2, "dissipation (J)", low, high, magnitude, accuracy.energy);
        }
        let torque = |p: &dc::BranchOperatingPoint, phase: &Phases| match branch.element {
            Element::AcShaft {
                k, phase: offset, ..
            } => k * (phase[&branch.clock_id()] + offset).sin() * p.current,
            Element::FieldAcShaft {
                k, phase: offset, ..
            } => k * (phase[&branch.clock_id()] + offset).sin() * p.local_values[4] * p.current,
            Element::FieldShaft { k, .. } => k * p.local_values[4] * p.current,
            Element::ShaftBoundary {
                newton_metres_per_ampere: k,
                ..
            } => k * p.current,
            _ => 0.0,
        };
        let torque_scale = match branch.element {
            Element::AcShaft { k, .. }
            | Element::ShaftBoundary {
                newton_metres_per_ampere: k,
                ..
            } => k.abs(),
            Element::FieldShaft { k, .. } | Element::FieldAcShaft { k, .. } => {
                k.abs() * (last.local_values[4].abs() + last.current.abs() + 1e-6)
            }
            _ => 1.0,
        };
        let torques = [
            torque(old, &self.accepted.source_phases),
            torque(first, &phases[0]),
            torque(last, &phases[1]),
        ];
        let (mut low, mut high, mut magnitude) = quadrature(torques[0], torques[1], torques[2]);
        if let Element::AcShaft { omega, .. } = branch.element
            && omega != 0.0
            && let Some([l, u]) = record.and_then(|r| r.work)
        {
            low = (l.0 - l.1) / omega;
            high = (u.0 - u.1) / omega;
            magnitude = (u.0 + u.1) / omega.abs();
        } else if let Element::AcShaft { k, phase, .. } = branch.element
            && let Some(curves) = curves
        {
            let predicted =
                old.current + (last.current - old.current) / 3.0 - 2.0 * curves[i][1] / 9.0;
            let t = k * (phases[0][&branch.clock_id()] + phase).sin() * predicted;
            low = h * rule.mean(torques[0], t, torques[2]);
        }
        integral(
            3,
            "torque impulse (N m s)",
            low,
            high,
            magnitude,
            0.05 * 1e-6 * torque_scale,
        );

        Ok(())
    }

    fn estimate_storage(
        &self,
        samples: &Samples<'_>,
        sample: BranchSample<'_>,
        compare: &mut impl FnMut(&'static str, f64, f64, f64, f64) -> f64,
        storage_defect_joules: &mut f64,
    ) -> Result<(), SolveError> {
        let Step {
            h,
            rule,
            radau,
            accuracy,
            ..
        } = samples.step;
        let lobatto = radau && rule == Collocation::Lobatto;
        let BranchSample {
            i,
            branch,
            old,
            first,
            last,
            electrical,
            recent_volts,
            recent_amps,
            sampled,
            ..
        } = sample;
        let Samples {
            magnetic,
            ripple,
            bridge,
            driven,
            ..
        } = samples;
        let observations = &self.layout.game_observations;
        let trapezoid_correction = |i: usize| {
            ripple
                .and_then(|r| r.storage.iter().find(|item| item.branch == i))
                .map_or(0.0, |item| item.trapezoid)
                + magnetic.map_or(0.0, |s| s.trap[i][0])
        };
        // For storage E = s*x^2/2 let m and d be the midpoint and endpoint
        // increments. Substituting the Lobatto IIIA stage equations into
        // Simpson work minus the change in E gives the signed defect below.
        // Evaluate differences, not the large absolute storage energies.
        let mut storage_defect = |m: f64, d: f64, initial_rate: f64, storage: f64| {
            *storage_defect_joules += (d - 2.0 * m) * (h * initial_rate + storage) / 6.0;
        };
        if let Some(farads) = branch.element.capacitance() {
            // The diode current equation subtracts conduction before its charge stamp.
            let displacement = |p: &dc::BranchOperatingPoint| -> Result<f64, Diagnostic> {
                if matches!(branch.element, Element::Capacitor { .. }) {
                    Ok(p.current)
                } else if let Some(stamp) = branch.element.passive_stamp(p.voltage, p.current) {
                    Ok(stamp?.constraint)
                } else {
                    Ok(branch.element.evaluate(&p.local_values, 0.0)?.residual[2])
                }
            };
            let initial_amps = displacement(old)?;
            if lobatto {
                let m = first.voltage - old.voltage;
                let d = last.voltage - old.voltage;
                storage_defect(m, d, initial_amps, farads * (d - 4.0 * m));
            }
            let charge = farads * old.voltage
                + 0.5 * h * (initial_amps + displacement(last)?)
                + trapezoid_correction(i);
            compare(
                "charge (C)",
                driven
                    .as_ref()
                    .filter(|m| m.capacitor == i)
                    .map_or(charge, |m| m.charge),
                farads * last.voltage,
                (accuracy.charge + 0.01 * farads * recent_volts) * electrical,
                0.01 * electrical,
            );
        }
        if let Element::Inductor { henries } = branch.element {
            if lobatto {
                let m = first.current - old.current;
                let d = last.current - old.current;
                storage_defect(m, d, old.voltage, henries * (d - 4.0 * m));
            }
            // Compare independent integrals of d(flux)/dt = voltage. The Radau
            // polynomial already represents quadratic flux exactly for a voltage
            // ramp, even when its interior current differs from a straight chord.
            let flux = henries * old.current
                + h * (old.voltage + last.voltage) * 0.5
                + trapezoid_correction(i);
            compare(
                "flux (Wb)",
                driven
                    .as_ref()
                    .filter(|m| m.inductor == i)
                    .map_or(flux, |m| m.flux),
                henries * last.current,
                // Bound the local current floor by the corresponding change
                // in stored energy, including the quadratic term at zero.
                {
                    let peak_a = old.current.abs().max(last.current.abs());
                    let base = (accuracy.flux + 0.01 * henries * recent_amps) * electrical;
                    if let Some(binding) = bridge {
                        base.max(bridge::flux_floor(
                            henries,
                            peak_a,
                            accuracy,
                            binding.loaded(),
                        ))
                    } else {
                        base
                    }
                },
                0.01 * electrical,
            );
        }
        if let Element::Windings(m) = branch.element {
            let flux = |p: &dc::BranchOperatingPoint| m.fluxes(p.current, p.local_values[4]);
            let (x, y) = flux(old);
            let (a, b) = flux(last);
            let primary = |p: &dc::BranchOperatingPoint| p.voltage - m.primary_ohms * p.current;
            let secondary = |p: &dc::BranchOperatingPoint| {
                p.local_values[3] - p.local_values[5] - m.secondary_ohms * p.local_values[4]
            };
            if lobatto {
                // The quadratic form couples the two currents. Apply the
                // entire inductance matrix before taking the dot product.
                let mp = first.current - old.current;
                let dp = last.current - old.current;
                let ms = first.local_values[4] - old.local_values[4];
                let ds = last.local_values[4] - old.local_values[4];
                let (p, s) = m.fluxes(dp - 4.0 * mp, ds - 4.0 * ms);
                storage_defect(mp, dp, primary(old), p);
                storage_defect(ms, ds, secondary(old), s);
            }
            let p = x + h * 0.5 * (primary(old) + primary(last)) + trapezoid_correction(i);
            let s = y
                + h * 0.5 * (secondary(old) + secondary(last))
                + magnetic.map_or(0.0, |s| s.trap[i][1]);
            let floor = accuracy.flux * electrical;
            let relative = 0.01 * electrical;
            let mut use_flux = true;
            if radau && observations.magnetic_bridge && accuracy.gameplay() && !sampled {
                // A common flux defect can be harmless near zero excitation,
                // but differential flux drives the much smaller leakage inductance.
                let (dp, ds) = (p - a, s - b);
                let (ip, is) = m.currents(dp, ds);
                let energy = dp.abs() * last.current.abs()
                    + ds.abs() * last.local_values[4].abs()
                    + m.energy(ip, is);
                const CURRENT_LIMIT_AMPS: f64 = 3e-9;
                let peak = ip.abs().max(is.abs());
                let flux_error = (dp.abs() / (floor + relative * a.abs()))
                    .max(ds.abs() / (floor + relative * b.abs()));
                if ip.is_finite()
                    && is.is_finite()
                    && energy.is_finite()
                    && peak <= CURRENT_LIMIT_AMPS
                    && energy <= accuracy.energy
                    && (peak / CURRENT_LIMIT_AMPS).max(energy / accuracy.energy) < flux_error
                {
                    compare("winding current (A)", peak, 0.0, CURRENT_LIMIT_AMPS, 0.0);
                    compare("winding energy (J)", energy, 0.0, accuracy.energy, 0.0);
                    use_flux = false;
                }
            }
            if use_flux {
                compare("primary flux (Wb)", p, a, floor, relative);
                compare("secondary flux (Wb)", s, b, floor, relative);
            }
        }

        Ok(())
    }

    fn estimate_protection(
        &self,
        step: Step,
        sample: BranchSample<'_>,
        compare: &mut impl FnMut(&'static str, f64, f64, f64, f64) -> f64,
    ) -> Result<(), SolveError> {
        let Step {
            h, rule, accuracy, ..
        } = step;
        let BranchSample {
            i,
            branch,
            old,
            first,
            last,
            electrical,
            ..
        } = sample;
        if let Some((m, row)) = branch.element.thermal_node() {
            let rise = last.local_values[row] - old.local_values[row];
            compare(
                "thermal resistance",
                0.0,
                m.coefficient_per_kelvin * rise,
                0.01,
                0.0,
            );
            if let Some(trip) = m.trip_kelvin {
                let limit = trip - m.ambient_kelvin;
                let closest = [old, first, last]
                    .iter()
                    .map(|p| (limit - p.local_values[row]).abs())
                    .fold(f64::INFINITY, f64::min);
                let curvature =
                    (first.local_values[row] - old.local_values[row]) - rise * rule.node();
                compare(
                    "temperature (K)",
                    0.0,
                    curvature,
                    accuracy.energy / m.heat_capacity_joules_per_kelvin + 0.01 * closest,
                    0.0,
                );
            }
        }
        if let Some((control, output)) = branch.element.control_capacitances()
            && (control > 0.0 || output > 0.0)
        {
            // Row 2 carries +Qgd (or +Qbc), row 4 carries -(Qgs + Qgd).
            // For each stamped row dQ/dt = -residual.
            let before = branch.element.evaluate(&old.local_values, 0.0)?;
            let after = branch.element.evaluate(&last.local_values, 0.0)?;
            let mean = |r: usize| 0.5 * (before.residual[r] + after.residual[r]);
            for (terminal, farads, current) in
                [(1, control, mean(2) + mean(4)), (0, output, -mean(2))]
            {
                let charge = |p: &dc::BranchOperatingPoint| {
                    farads * (p.local_values[3] - p.local_values[terminal])
                };
                if farads > 0.0 {
                    compare(
                        "charge (C)",
                        charge(old) + h * current,
                        charge(last),
                        accuracy.charge * electrical,
                        0.01 * electrical,
                    );
                }
            }
        }
        if let Element::Regulator(m) = branch.element {
            let row = branch.element.detector_row().unwrap();
            let predicted = old.local_values[row]
                + (last.local_values[row] - old.local_values[row]) * rule.node();
            compare(
                "gain",
                m.gain(predicted).0,
                m.gain(first.local_values[row]).0,
                accuracy.relative,
                0.01,
            );
        }
        if let Element::Arc(gap) = branch.element
            && !gap.closed
        {
            let [v0, v1, v2] = [old.voltage, first.voltage, last.voltage];
            let [t0, t1, t2] = [
                old.local_values[3],
                first.local_values[3],
                last.local_values[3],
            ];
            let (vmin, vmax) = dense_bounds_with(rule, v0, v1, v2);
            let (tmin, tmax) = dense_bounds_with(rule, t0, t1, t2);
            let min_abs = if vmin <= 0.0 && vmax >= 0.0 {
                0.0
            } else {
                vmin.abs().min(vmax.abs())
            };
            let low = gap.ignition_criterion(min_abs, tmin);
            let high = gap.ignition_criterion(vmin.abs().max(vmax.abs()), tmax);
            if high > 0.9 && low < 1.1 {
                compare("arc criterion", 0.0, high - low, 0.02, 0.0);
            }
        }
        // A quadratic extremum between collocation points may arm and release a contact.
        let protected = match branch.element {
            Element::Relay {
                active,
                pickup_volts,
                dropout_volts,
                ..
            } => Some((
                [old.voltage, first.voltage, last.voltage],
                if active { dropout_volts } else { pickup_volts },
                active,
            )),
            _ => branch.element.thermal_node().and_then(|(m, r)| {
                m.trip_kelvin.map(|trip| {
                    (
                        [
                            old.local_values[r],
                            first.local_values[r],
                            last.local_values[r],
                        ],
                        trip - m.ambient_kelvin,
                        false,
                    )
                })
            }),
        };
        if let Some(([v, u, w], threshold, dropout)) = protected {
            let (low, high) = dense_bounds_with(rule, v, u, w);
            let crossed = if dropout {
                low <= threshold && high >= -threshold
            } else if matches!(branch.element, Element::Relay { .. }) {
                high.max(-low) >= threshold
            } else {
                high >= threshold
            };
            if (self.protection_triggered(i, first) || crossed)
                && !self.protection_triggered(i, last)
            {
                return Err(SolveError::Subdivide(rejected(
                    "Resolve interior protection boundary",
                )));
            }
        }

        Ok(())
    }
}
