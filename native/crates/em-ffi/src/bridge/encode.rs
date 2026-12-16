use super::*;

pub(super) fn write_observations(
    w: &mut Writer,
    observations: em_protocol::contract::Observations,
) {
    w.u32(observations.readings.len() as u32);
    for reading in observations.readings {
        w.id(reading.branch);
        w.u32(reading.source as u32);
        for value in [
            reading.window_start,
            reading.window_end,
            reading.end_voltage,
            reading.end_current,
            reading.mean_voltage,
            reading.rms_voltage,
            reading.peak_voltage,
            reading.mean_current,
            reading.rms_current,
            reading.peak_current,
            reading.active_power,
            reading.absorbed_energy,
            reading.returned_energy,
            reading.dissipated_energy,
        ] {
            w.f64(value);
        }
        for value in [
            reading.frequency,
            reading.phase,
            reading.temperature_kelvin,
            reading.torque_newton_metres,
        ] {
            w.u32(u32::from(value.is_some()));
            if let Some(value) = value {
                w.f64(value);
            }
        }
        for value in [
            reading.total_absorbed_energy,
            reading.total_returned_energy,
            reading.total_dissipated_energy,
        ] {
            w.f64(value);
        }
    }
    w.u32(observations.waveforms.len() as u32);
    for waveform in observations.waveforms {
        w.id(waveform.channel);
        w.port(waveform.positive);
        w.port(waveform.negative);
        w.u64(waveform.dropped_samples);
        w.u32(waveform.samples.len() as u32);
        for sample in waveform.samples {
            w.f64(sample.time);
            w.u32(match sample.quality {
                em_protocol::contract::SampleQuality::Valid => 0,
                em_protocol::contract::SampleQuality::Reconstructed => 1,
                em_protocol::contract::SampleQuality::Missing => 2,
                em_protocol::contract::SampleQuality::Unconverged => 3,
                em_protocol::contract::SampleQuality::BandwidthLimit => 4,
            });
            w.u32(u32::from(sample.value.is_some()));
            if let Some(value) = sample.value {
                w.f64(value);
            }
        }
    }
    w.u32(observations.events.len() as u32);
    for event in observations.events {
        w.id(event.id);
        w.id(event.branch);
        w.f64(event.time);
        w.f64(event.temperature_kelvin);
        w.f64(event.stored_joules);
        w.u32(event.action);
    }
}

pub(super) fn write_accepted(w: &mut Writer, result: &em_protocol::contract::Accepted) {
    w.revision(result.revision);
    w.f64(result.start);
    w.f64(result.end);
    w.f64(result.requested_end);
    write_work(w, result);
}

pub(super) fn write_work(w: &mut Writer, result: &em_protocol::contract::Accepted) {
    w.u32(match result.diagnostic.status {
        Status::Ready => 0,
        Status::Partial => 1,
        Status::Rejected => 2,
        Status::Unsupported => 3,
        Status::Unavailable => 4,
        Status::Closed => 5,
    });
    w.string(&result.diagnostic.reason);
    for count in [
        result.work.attempted_steps,
        result.work.accepted_steps,
        result.work.rejected_steps,
        result.work.discarded_steps,
        result.work.localization_trials,
    ] {
        w.u32(count);
    }
}

pub(super) fn write_state(w: &mut Writer, state: &AcceptedState) {
    w.f64(state.time_seconds);
    let e = state.energy;
    for value in [
        e.initial_stored_joules,
        e.stored_joules,
        e.source_supplied_joules,
        e.source_absorbed_joules,
        e.dissipated_joules,
        e.numerical_damping_joules,
        e.balance_residual_joules(),
    ] {
        w.f64(value);
    }
    w.u32(state.operating_point.branches.len() as u32);
    for branch in &state.operating_point.branches {
        w.id(branch.id);
        for value in [
            branch.voltage,
            branch.current,
            branch.absorbed_watts,
            branch.dissipated_watts,
            branch.stored_joules,
        ] {
            w.f64(value);
        }
    }
    w.f64(e.parameter_work_joules);
    w.f64(e.removed_joules);
}
