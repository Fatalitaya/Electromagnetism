//! Player-visible error estimates and continuous output of a game collocation step.
use super::*;
use crate::solver::{SolveError, cooperative::checkpoint};

fn dense_bounds(v: f64, u: f64, w: f64) -> (f64, f64) {
    let quadratic = 4.5 * ((w - v) / 3.0 - (u - v));
    let linear = w - v - quadratic;
    let vertex = -0.5 * linear / quadratic;
    let mut low = v.min(u).min(w);
    let mut high = v.max(u).max(w);
    if (0.0..1.0).contains(&vertex) {
        let extremum = v + vertex * (linear + vertex * quadratic);
        low = low.min(extremum);
        high = high.max(extremum);
    }
    (low, high)
}

impl TransientCircuit {
    pub(crate) fn supports_game_stage(&self) -> bool {
        self.layout.size <= 4 * em_protocol::wire::MAX_BRANCHES
            && self.branches.iter().all(|b| {
                !matches!(
                    b.element,
                    Element::Broadcast(_)
                        | Element::Impulse { .. }
                        | Element::Audio(_)
                        | Element::RadioTransmitter { .. }
                )
            })
    }

    pub(super) async fn game_stage(
        self,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Trial, SolveError> {
        let start = self.accepted.time_seconds;
        let h = end - start;
        let stage_time = start + h / 3.0;
        if stage_time <= start || stage_time >= end {
            return Err(SolveError::Subdivide(rejected(
                "Unrepresentable game stage",
            )));
        }
        let phases = [
            self.phases_after(&self.accepted, h / 3.0).await?,
            self.phases_after(&self.accepted, h).await?,
        ];
        let [a, b] = self
            .full_radau_stages(&self.accepted, h, [stage_time, end], &phases)
            .await?;
        self.finish_game_stage(end, accuracy, [a, b], phases).await
    }

    pub(super) async fn finish_game_stage(
        &self,
        end: f64,
        accuracy: Accuracy,
        points: [dc::DcOperatingPoint; 2],
        phases: [Phases; 2],
    ) -> Result<Trial, SolveError> {
        let start = self.accepted.time_seconds;
        let h = end - start;
        let [a, b] = points;
        let mut peaks = Vec::with_capacity(self.branches.len());
        let mut error = 0.0_f64;
        // Compare collocation quadrature with the embedded endpoint trapezoid.
        let mut compare = |low: f64, high: f64, floor: f64, relative: f64| {
            let score = (low - high).abs() / (floor + relative * high.abs());
            error = if score.is_finite() {
                error.max(score)
            } else {
                f64::INFINITY
            };
        };
        for (i, branch) in self.branches.iter().enumerate() {
            checkpoint().await;
            let old = &self.accepted.operating_point.branches[i];
            let first = &a.branches[i];
            let last = &b.branches[i];
            let peak = |v, u, w| {
                let (min, max) = dense_bounds(v, u, w);
                min.abs().max(max.abs())
            };
            peaks.push((
                peak(old.voltage, first.voltage, last.voltage),
                peak(old.current, first.current, last.current),
            ));
            for (v, u, w, floor) in [
                (old.voltage, first.voltage, last.voltage, 0.01),
                (old.current, first.current, last.current, 1e-6),
            ] {
                compare((v + w) * 0.5, (3.0 * u + w) * 0.25, floor, 0.01);
                compare(
                    ((v * v + v * w + w * w) / 3.0).sqrt(),
                    (0.25 * (3.0 * u * u + w * w)).sqrt(),
                    floor,
                    0.01,
                );
                compare(v.abs().max(w.abs()), peak(v, u, w), floor, 0.05);
            }
            for (v, u, w) in [
                (
                    old.observed_watts.max(0.0),
                    first.observed_watts.max(0.0),
                    last.observed_watts.max(0.0),
                ),
                (
                    (-old.observed_watts).max(0.0),
                    (-first.observed_watts).max(0.0),
                    (-last.observed_watts).max(0.0),
                ),
                (
                    old.dissipated_watts,
                    first.dissipated_watts,
                    last.dissipated_watts,
                ),
            ] {
                compare(
                    0.5 * h * (v + w),
                    0.25 * h * (3.0 * u + w),
                    accuracy.energy,
                    0.01,
                );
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
                Element::AcShaft{k,..} | Element::ShaftBoundary{newton_metres_per_ampere:k,..}=>k.abs(),
                Element::FieldShaft{k,..} | Element::FieldAcShaft{k,..}=>k.abs()*(last.local_values[4].abs()+last.current.abs()+1e-6),
                _=>1.0,
            };
            let torques = [
                torque(old, &self.accepted.source_phases),
                torque(first, &phases[0]),
                torque(last, &phases[1]),
            ];
            compare(
                0.5 * (torques[0] + torques[2]),
                0.25 * (3.0 * torques[1] + torques[2]),
                (1e-6*torque_scale).max(f64::MIN_POSITIVE),
                0.01,
            );
            // A straight voltage/current ramp can carry quadratic stored energy.
            // Estimate curvature of the underlying charge/flux instead.
            if let Some(farads) = branch.element.capacitance() {
                compare(
                    farads * (old.voltage + (last.voltage - old.voltage) / 3.0),
                    farads * first.voltage,
                    accuracy.charge,
                    0.01,
                );
            }
            if let Element::Inductor { henries } = branch.element {
                compare(
                    henries * (old.current + (last.current - old.current) / 3.0),
                    henries * first.current,
                    accuracy.flux,
                    0.01,
                );
            }
            if let Element::Windings(m) = branch.element {
                let flux = |p: &dc::BranchOperatingPoint| m.fluxes(p.current, p.local_values[4]);
                let (x, y) = flux(old);
                let (u, v) = flux(first);
                let (a, b) = flux(last);
                compare(x + (a - x) / 3.0, u, accuracy.flux, 0.01);
                compare(y + (b - y) / 3.0, v, accuracy.flux, 0.01);
            }
            if let Some((m, row)) = branch.element.thermal_node() {
                let rise = last.local_values[row] - old.local_values[row];
                compare(0.0, m.coefficient_per_kelvin * rise, 0.01, 0.0);
                if let Some(trip)=m.trip_kelvin {
                    let limit=trip-m.ambient_kelvin;
                    let closest=[old,first,last].iter().map(|p|(limit-p.local_values[row]).abs()).fold(f64::INFINITY,f64::min);
                    let curvature=(first.local_values[row]-old.local_values[row])-rise/3.0;
                    compare(0.0,curvature,accuracy.energy/m.heat_capacity_joules_per_kelvin + 0.01*closest,0.0);
                }
            }
            if let Some((control,output))=branch.element.control_capacitances() {
                for (r,c) in [(1,control),(0,output)] {
                    let q=|p:&dc::BranchOperatingPoint|c*(p.local_values[3]-p.local_values[r]);
                    compare(q(old)+(q(last)-q(old))/3.0,q(first),accuracy.charge,0.01);
                }
            }
            if let Element::Regulator(m)=branch.element {
                let row=branch.element.detector_row().unwrap();
                let predicted=old.local_values[row]+(last.local_values[row]-old.local_values[row])/3.0;
                compare(m.gain(predicted).0,m.gain(first.local_values[row]).0,accuracy.relative,0.01);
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
                let (vmin, vmax) = dense_bounds(v0, v1, v2);
                let (tmin, tmax) = dense_bounds(t0, t1, t2);
                let min_abs = if vmin <= 0.0 && vmax >= 0.0 {
                    0.0
                } else {
                    vmin.abs().min(vmax.abs())
                };
                let low = gap.ignition_criterion(min_abs, tmin);
                let high = gap.ignition_criterion(vmin.abs().max(vmax.abs()), tmax);
                if high > 0.9 && low < 1.1 {
                    compare(0.0, high - low, 0.02, 0.0);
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
                let (low, high) = dense_bounds(v, u, w);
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
        }
        let mut sampler = self.accepted.sampler.candidate();
        let wave_error = sampler
            .collocation_interval(start, end, [&self.accepted.operating_point, &a, &b])
            .await?;
        let [pa, pb] = phases;
        let (_, mut point) = self
            .settle_radau(&self.accepted, end, h, a, b, pa, pb, None, true)
            .await?;
        let old = self.accepted.energy;
        let new = point.energy;
        let work = new.source_supplied_joules + new.source_absorbed_joules + new.dissipated_joules;
        let defect = new.balance_residual_joules().abs();
        point.energy = EnergyLedger {
            stored_joules: new.stored_joules,
            source_supplied_joules: old.source_supplied_joules + new.source_supplied_joules,
            source_absorbed_joules: old.source_absorbed_joules + new.source_absorbed_joules,
            dissipated_joules: old.dissipated_joules + new.dissipated_joules,
            numerical_damping_joules: old.numerical_damping_joules + new.numerical_damping_joules,
            ..old
        };
        if !point.energy.is_finite() {
            return Err(rejected("Non-finite accepted energy total").into());
        }
        for (m, (volts, amperes)) in point.measurements.branches.iter_mut().zip(peaks) {
            m.peak_voltage = m.peak_voltage.max(volts);
            m.peak_current = m.peak_current.max(amperes);
        }
        point.sampler = sampler;
        Ok(Trial::single(
            point,
            error
                .max(wave_error)
                .max(defect / (accuracy.energy + 0.01 * work)),
        ))
    }
}
