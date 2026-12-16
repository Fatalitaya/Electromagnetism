//! Expose measurements from the accepted revision and manage waveform subscriptions.
use super::*;

impl CircuitSession {
    /// Read the latest accepted request. A restored cursor cannot reissue world effects.
    pub fn observations(
        &self,
        revision: Revision,
    ) -> Result<em_protocol::contract::Observations, Diagnostic> {
        let Some((_, accepted)) = &self.cached else {
            return Err(rejected(
                "No publishable accepted request; advance after creation, edit or restore",
            ));
        };
        if revision != self.revision {
            return Err(rejected("Observation revision conflict"));
        }
        let state = self.accepted();
        let mut readings = if accepted.end == accepted.start {
            Vec::new()
        } else {
            if state.measurements.window_start != accepted.start {
                return Err(rejected(
                    "Observation window does not match accepted request",
                ));
            }
            state
                .measurements
                .readings(accepted.end, &state.operating_point.branches)?
        };
        for (((reading, branch), moments), point) in readings
            .iter_mut()
            .zip(self.kernel.branches.iter())
            .zip(&state.measurements.branches)
            .zip(&state.operating_point.branches)
        {
            if point.id != branch.id {
                return Err(rejected("Observation branch order mismatch"));
            }
            if matches!(
                branch.element,
                crate::model::element::Element::FieldShaft { .. }
                    | crate::model::element::Element::FieldAcShaft { .. }
            ) {
                reading.torque_newton_metres =
                    Some(moments.torque_seconds / (accepted.end - accepted.start));
            }
            if let crate::model::element::Element::AcShaft {
                omega, pole_pairs, ..
            } = branch.element
            {
                reading.torque_newton_metres =
                    Some(moments.torque_seconds / (accepted.end - accepted.start));
                if omega != 0.0 {
                    reading.frequency = Some((omega * pole_pairs / std::f64::consts::TAU).abs());
                }
            }
            if let crate::model::element::Element::ShaftBoundary {
                newton_metres_per_ampere: k,
                ..
            } = branch.element
            {
                let torque = k * reading.mean_current;
                if !torque.is_finite() {
                    return Err(rejected("Non-finite observed shaft torque"));
                }
                reading.torque_newton_metres = Some(torque);
            }
            if let Some((model, row)) = branch.element.thermal_node() {
                reading.temperature_kelvin = Some(model.ambient_kelvin + point.local_values[row]);
            }
            if let crate::model::element::Element::SineVoltageSource { peak, hertz, .. } =
                branch.element
                && peak > 0.0
                && hertz > 0.0
            {
                let cycles = hertz * (accepted.end - accepted.start);
                if cycles.is_finite() {
                    reading.frequency = Some(hertz);
                    reading.phase = Some(
                        (state.source_phases[&branch.id] - std::f64::consts::TAU * cycles.fract())
                            .rem_euclid(std::f64::consts::TAU),
                    );
                }
            }
        }
        if accepted.end > accepted.start {
            for channel in state
                .sampler
                .channels
                .iter()
                .filter(|c| c.channel.voltmeter())
            {
                let volts =
                    crate::observation::waveform::probe(&channel.channel, &state.operating_point)?;
                let rms = (channel.square_volt_seconds / (accepted.end - accepted.start)).sqrt();
                if !rms.is_finite() {
                    return Err(rejected("Non-finite differential RMS"));
                }
                readings.push(em_protocol::contract::Reading {
                    source: em_protocol::contract::ReadingSource::TerminalDifference,
                    branch: channel.channel.channel,
                    window_start: accepted.start,
                    window_end: accepted.end,
                    end_voltage: volts,
                    rms_voltage: rms,
                    peak_voltage: volts.abs().max(rms),
                    mean_voltage: 0.0,
                    end_current: 0.0,
                    mean_current: 0.0,
                    rms_current: 0.0,
                    peak_current: 0.0,
                    active_power: 0.0,
                    absorbed_energy: 0.0,
                    returned_energy: 0.0,
                    dissipated_energy: 0.0,
                    total_absorbed_energy: 0.0,
                    total_returned_energy: 0.0,
                    total_dissipated_energy: 0.0,
                    frequency: None,
                    phase: None,
                    temperature_kelvin: None,
                    torque_newton_metres: None,
                });
            }
        }
        Ok(em_protocol::contract::Observations {
            accepted: accepted.clone(),
            readings,
            events: self.pending_events.clone(),
            waveforms: if accepted.end == accepted.start {
                Vec::new()
            } else {
                state.sampler.waveforms()
            },
        })
    }

    pub fn subscribe_waveforms(
        &mut self,
        subscription: em_protocol::contract::WaveformSubscription,
    ) -> Result<(), Diagnostic> {
        if !self.pending_events.is_empty() {
            return Err(rejected("Protection event awaits world acknowledgement"));
        }
        if self.subscription_cached.as_ref() == Some(&subscription) {
            return Ok(());
        }
        let r = subscription.revision;
        if r.session != self.revision.session
            || r.topology != self.revision.topology
            || r.parameters != self.revision.parameters
            || r.sequence <= self.revision.sequence
        {
            return Err(rejected("Waveform subscription revision conflict"));
        }
        let mut valid = subscription.clone();
        valid.channels.retain(|c| {
            !c.voltmeter() || self.kernel.validate_probes(std::slice::from_ref(c)).is_ok()
        });
        self.kernel.validate_probes(&valid.channels)?;
        let candidate = crate::observation::waveform::Sampler::new(
            &valid,
            self.accepted().time_seconds,
            &self.accepted().operating_point,
        )?;
        for old in &self.accepted().sampler.channels {
            if subscription
                .channels
                .iter()
                .any(|channel| channel.channel == old.channel.channel)
            {
                return Err(rejected(
                    "Rebinding a waveform subscription requires fresh channel identities",
                ));
            }
        }
        self.kernel.accepted.sampler = candidate;
        self.kernel.harmonic = Default::default();
        self.kernel.qualification = Default::default();
        self.event_cached = None;
        self.revision = r;
        self.cached = None;
        self.localization = None;
        self.trial = None;
        self.parameter_cached = None;
        self.topology_cached = None;
        self.subscription_cached = Some(subscription);
        Ok(())
    }
}
