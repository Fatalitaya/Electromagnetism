//! Integrate directional work, account for storage defects and publish candidate readings.
use super::*;

impl TransientCircuit {
    pub(super) fn settle_work(
        &self,
        point: &mut AcceptedState,
        budget: &mut WindowBudget,
        step: Step,
        bridge: Option<&bridge::Binding>,
        ripple: Option<&bridge::Ripple>,
        magnetic: Option<&magnetic::Step>,
        ripple_work: f64,
        mut storage_defect_joules: f64,
        directional: &[(usize, [f64; 2])],
        reconstruction: Option<Vec<Option<bridge::Record>>>,
    ) -> Result<(f64, f64), SolveError> {
        let radau = step.radau;
        let lobatto = radau && step.rule == Collocation::Lobatto;
        let old = self.accepted.energy;
        let mut new = point.energy;
        for &(i, [absorbed, returned]) in directional {
            let m = &mut point.measurements.branches[i];
            let prefix = &self.accepted.measurements.branches[i];
            if !matches!(self.branches[i].element, Element::Windings(_)) {
                // Both directions change by the same exchange. Preserve net
                // work and the residual of the coupled storage equations.
                let adjustment = returned - (m.returned_joules - prefix.returned_joules);
                new.record_external_work(adjustment, adjustment);
            }
            m.absorbed_joules = prefix.absorbed_joules + absorbed;
            m.returned_joules = prefix.returned_joules + returned;
            m.total_absorbed_joules = prefix.total_absorbed_joules + absorbed;
            m.total_returned_joules = prefix.total_returned_joules + returned;
            if !m.fields().iter().all(|v| v.is_finite()) {
                return Err(rejected("Non-finite directional work").into());
            }
        }
        if !radau {
            // Charge the BDF trajectory's entire work imbalance to its error
            // budget. The Radau quadratic storage damping identity is specific
            // to its collocation equations.
            new.numerical_damping_joules = 0.0;
        }
        // Replace Radau's two samples of shaft power with the reconstructed
        // signed work. The identical change belongs in the storage defect:
        // the derivative correction above was evaluated at the two nodes.
        let mut source_adjustment = 0.0;
        if let Some(records) = reconstruction {
            for (i, record) in records.into_iter().enumerate() {
                let Some([_, (absorbed, returned)]) = record.and_then(|r| r.work) else {
                    continue;
                };
                let m = &mut point.measurements.branches[i];
                let seed = &self.accepted.measurements.branches[i];
                if let Element::AcShaft { omega, .. } = self.branches[i].element {
                    let da = absorbed - (m.absorbed_joules - seed.absorbed_joules);
                    let dr = returned - (m.returned_joules - seed.returned_joules);
                    source_adjustment += dr - da;
                    new.record_external_work(da, dr);
                    if omega != 0.0 {
                        m.torque_seconds = seed.torque_seconds + (absorbed - returned) / omega;
                    }
                }
                if magnetic.is_some()
                    && matches!(self.branches[i].element, Element::Resistor { .. })
                {
                    let change = absorbed - (m.dissipated_joules - seed.dissipated_joules);
                    new.dissipated_joules += change;
                    source_adjustment -= change;
                    m.dissipated_joules = seed.dissipated_joules + absorbed;
                    m.total_dissipated_joules = seed.total_dissipated_joules + absorbed;
                }
                m.absorbed_joules = seed.absorbed_joules + absorbed;
                m.returned_joules = seed.returned_joules + returned;
                m.total_absorbed_joules = seed.total_absorbed_joules + absorbed;
                m.total_returned_joules = seed.total_returned_joules + returned;
                if !m.fields().iter().all(|v| v.is_finite()) || !m.torque_seconds.is_finite() {
                    return Err(rejected("Non-finite bridge work").into());
                }
            }
        }
        if ripple.is_some() || magnetic.is_some() {
            storage_defect_joules = new.numerical_damping_joules - ripple_work + source_adjustment;
            new.numerical_damping_joules = 0.0;
        }
        let work = new.source_supplied_joules + new.source_absorbed_joules + new.dissipated_joules;
        let defect = new.balance_residual_joules().abs();
        // Between commutations the fitted stages and the ordinary Radau
        // stages belong to the same physical window. Accumulate both kinds
        // of storage defect before separating net losses from gains.
        let loaded_radau = radau && !lobatto && bridge.is_some_and(|b| b.loaded());
        if loaded_radau && ripple.is_none() {
            storage_defect_joules = new.numerical_damping_joules;
        }
        if lobatto || loaded_radau || magnetic.is_some() {
            // Keep the independent step check above. Only net losses in this
            // candidate window count as damping. A gain remains visible in
            // the ledger and cannot undo damping from an earlier window.
            let previous = budget.collocation_defect_joules;
            let total = previous + storage_defect_joules;
            if !total.is_finite() {
                return Err(rejected("Non-finite collocation storage work").into());
            }
            new.numerical_damping_joules = total.max(0.0) - previous.max(0.0);
            budget.collocation_defect_joules = total;
        }
        point.energy = old;
        point.energy.stored_joules = new.stored_joules;
        budget.work_roundoff.add_transfers(&mut point.energy, &new);
        if !point.energy.is_finite() {
            return Err(rejected("Non-finite accepted energy total").into());
        }

        Ok((work, defect))
    }

    pub(super) fn publish_readings(
        &self,
        point: &mut AcceptedState,
        estimates: &mut Estimates,
        _driven: Option<choke_mode::Propagation>,
        peaks: &[(f64, f64)],
    ) -> Result<(), SolveError> {
        #[cfg(not(feature = "window-observations"))]
        let Estimates {
            ripple_readings,
            current_squares,
            ..
        } = estimates;
        #[cfg(feature = "window-observations")]
        let squared_readings = &estimates.squared_readings;
        #[cfg(not(feature = "window-observations"))]
        if let Some(m) = _driven {
            ripple_readings.push((m.inductor, 1, m.amp_seconds, m.square_amps_seconds));
        }
        #[cfg(not(feature = "window-observations"))]
        for &(i, square) in current_squares.iter() {
            let total = self.accepted.measurements.branches[i].current_squared_seconds + square;
            if !total.is_finite() {
                return Err(rejected("Non-finite current integral").into());
            }
            point.measurements.branches[i].current_squared_seconds = total;
        }
        #[cfg(not(feature = "window-observations"))]
        for &(i, ch, mean, square) in ripple_readings.iter() {
            if !mean.is_finite() || !square.is_finite() {
                return Err(rejected("Non-finite ripple moments").into());
            }
            let m = &mut point.measurements.branches[i];
            let seed = &self.accepted.measurements.branches[i];
            if ch == 0 {
                m.voltage_seconds = seed.voltage_seconds + mean;
                m.voltage_squared_seconds = seed.voltage_squared_seconds + square;
            } else {
                m.current_seconds = seed.current_seconds + mean;
                m.current_squared_seconds = seed.current_squared_seconds + square;
            }
        }
        for (m, &(volts, amperes)) in point.measurements.branches.iter_mut().zip(peaks) {
            m.peak_voltage = m.peak_voltage.max(volts);
            m.peak_current = m.peak_current.max(amperes);
        }
        #[cfg(feature = "window-observations")]
        for ((m, seed), &[volts, amps]) in point
            .measurements
            .branches
            .iter_mut()
            .zip(&self.accepted.measurements.branches)
            .zip(squared_readings)
        {
            m.voltage_squared_seconds = seed.voltage_squared_seconds + volts;
            m.current_squared_seconds = seed.current_squared_seconds + amps;
            if !m.voltage_squared_seconds.is_finite() || !m.current_squared_seconds.is_finite() {
                return Err(rejected("Non-finite collocation RMS integral").into());
            }
        }

        Ok(())
    }
}
