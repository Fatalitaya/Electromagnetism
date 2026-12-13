use super::*;
use em_protocol::contract::{WaveformChannel, WaveformSubscription};

/// One 50 Hz AM transmitter driving one or more matched ordinary antennas at 64 blocks.
/// Receiver copies have separate local returns and share the transmitter's radiation budget.
pub(super) fn run(hertz: f64, receivers: usize, subdivisions: u32, game: bool, scoped: bool) {
    assert!((1..=16).contains(&receivers) && (32..=256).contains(&subdivisions));
    let mut branches = Vec::new();
    let mut add = |a, b, extra: &[u64], e| {
        let mut item = branch(branches.len() as u64, a, b, e);
        item.additional_ports = extra.iter().map(|&n| port(n)).collect();
        branches.push(item);
    };
    let r = |ohms| Element::Resistor { ohms };
    let c = |farads| Element::Capacitor { farads };
    add(1, 0, &[], Element::DcVoltageSource { volts: 12.0 });
    add(
        2,
        0,
        &[],
        Element::SineVoltageSource {
            offset: 0.0,
            peak: 0.5,
            hertz: 50.0,
            phase: 0.0,
        },
    );
    add(
        1,
        0,
        &[3, 0, 2, 0],
        Element::ControlledGain {
            full_scale: 1.0,
            bias: 0.5,
            span: 0.5,
        },
    );
    add(
        3,
        0,
        &[4, 0],
        Element::Mixer {
            hertz,
            phase: 0.0,
            ratio: 1.0,
        },
    );
    add(4, 5, &[], r(50.0));
    add(5, 6, &[], c(1e-6));
    add(5, 6, &[], r(1e9));
    add(6, 0, &[], r(1000.0));
    let pair_siemens = 0.019 / receivers as f64;
    for i in 0..receivers {
        let n = 20 + 20 * i as u64;
        add(
            6,
            0,
            &[n + 1, n],
            Element::AntennaPair {
                siemens: pair_siemens,
                coupling: 0.95 / 2.0_f64.sqrt(),
            },
        );
        add(n + 1, n, &[], r(1.0 / (0.02 - pair_siemens)));
        add(n + 1, n + 2, &[], c(1e-6));
        add(n + 1, n + 2, &[], r(1e9));
        add(n + 2, n + 3, &[], Element::Inductor { henries: 0.05 });
        add(
            n + 3,
            n + 4,
            &[],
            c(1.0 / (0.05 * (std::f64::consts::TAU * hertz).powi(2))),
        );
        add(n + 3, n + 4, &[], r(1e9));
        add(n + 4, n, &[], r(330.0));
        add(
            n + 4,
            n + 5,
            &[],
            Element::Diode {
                saturation_amperes: 1e-8,
                thermal_volts: 0.026,
                junction_farads: 1e-11,
            },
        );
        add(n + 5, n, &[], r(10000.0));
        add(n + 5, n, &[], c(3.3e-8));
        add(n + 5, n + 6, &[], c(1e-6));
        add(n + 6, n, &[], r(10000.0));
        add(n + 7, n, &[], Element::DcVoltageSource { volts: 12.0 });
        add(
            n + 7,
            n,
            &[n + 8, n, n + 6, n],
            Element::ControlledGain {
                full_scale: 6.0,
                bias: 0.0,
                span: 1.0,
            },
        );
        add(n + 8, n + 9, &[], r(600.0));
        add(n + 9, n, &[], c(1.3e-7));
        add(n + 9, n + 10, &[], r(600.0));
        add(n + 10, n, &[], c(1.3e-7));
        add(n + 10, n, &[], r(10000.0));
    }
    let revision = Revision {
        session: Id([1, 1]),
        topology: 1,
        parameters: 1,
        sequence: 0,
    };
    let output_index = branches
        .iter()
        .position(|b| {
            b.positive == port(30)
                && b.negative == port(20)
                && matches!(b.element, Element::Resistor { .. })
        })
        .unwrap();
    let receiver = branches[output_index].id;
    let kernel = TransientCircuit::new(branches, None).unwrap();
    let mut session = if game {
        CircuitSession::new_adaptive(revision, kernel, 0.05, accuracy())
    } else {
        CircuitSession::new(revision, kernel, 1.0 / (hertz * f64::from(subdivisions)))
    }
    .unwrap();
    if scoped {
        session
            .subscribe_waveforms(WaveformSubscription {
                revision: Revision {
                    sequence: 1,
                    ..revision
                },
                samples_per_second: 16000.0,
                bandwidth_hertz: 2000.0,
                max_samples: 800,
                channels: vec![WaveformChannel {
                    purpose: em_protocol::contract::ChannelPurpose::Waveform,
                    channel: Id([2, 0]),
                    positive: port(30),
                    negative: port(20),
                }],
            })
            .unwrap();
    }
    session.observe_pilot(receiver).unwrap();
    let started = Instant::now();
    let result = em_core::solver::profile_advance(|| {
        session.advance_tick(
            Advance {
                revision: Revision {
                    sequence: if scoped { 2 } else { 1 },
                    ..revision
                },
                accepted_start: 0.0,
                requested_end: 0.05,
                max_steps: u32::MAX,
                budget_nanos: i64::MAX as u64,
            },
            &AtomicBool::new(false),
        )
    })
    .unwrap();
    assert_eq!(result.end, 0.05, "{:?}", result.diagnostic);
    let elapsed = started.elapsed();
    // The trailing 40 ms cover two whole pilot periods.
    let channels = &session.accepted().sampler.channels;
    let count = channels.first().map_or(0, |c| c.samples.len());
    let [_, cosine, sine] = session.accepted().measurements.branches[output_index]
        .pilot_quadrature
        .unwrap();
    assert_eq!(count, if scoped { 800 } else { 0 });
    let peak = 2.0 * cosine.hypot(sine) / 0.04;
    assert!(
        peak.is_finite() && peak > 1e-6,
        "Missing 50 Hz output: {peak} V"
    );
    let profile = em_core::solver::last_advance_profile();
    let pilot_phase = sine.atan2(cosine);
    let receiver_watts = session.accepted().operating_point.branches[output_index].absorbed_watts;
    let receiver_joules = session.accepted().measurements.branches[output_index].absorbed_joules;
    let energy = session.accepted().energy;
    let energy_error = session.accepted().energy.balance_residual_joules();
    let balance = session.accepted().operating_point.power_balance_watts;
    println!(
        "carrier_hz={hertz} receivers={receivers} steps_per_cycle={subdivisions} game={game} scoped={scoped} samples={count} envelope_batches={} sampling_us={} envelope_validation_us={} pilot_phase_rad={pilot_phase} accepted_steps={} rejected_steps={} resolved_carrier_steps={} reconstructed_carrier_steps={} source_supplied_joules={} source_absorbed_joules={} window_ms=50 elapsed_ms={:.2} pilot_peak_volts={peak:.6} receiver_endpoint_watts={receiver_watts:e} receiver_window_joules={receiver_joules:e} endpoint_power_balance_watts={balance:e} energy_residual_joules={energy_error:e}",
        profile.envelope_batches,
        profile.sampling_us,
        profile.envelope_validation_us,
        result.work.accepted_steps,
        result.work.rejected_steps,
        profile.carrier_steps,
        profile.envelope_steps,
        energy.source_supplied_joules,
        energy.source_absorbed_joules,
        elapsed.as_secs_f64() * 1000.0
    );
    CircuitSession::from_snapshot(&session.snapshot()).expect("radio endpoint restore");
}
