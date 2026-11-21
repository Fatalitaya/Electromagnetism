use super::*;
use em_core::model::{
    audio::Audio,
    broadcast::{Role, Station},
    thermal::ThermalResistor,
};
use em_protocol::contract::{
    BranchInterval, IntervalInputs, IntervalValue, WaveformChannel, WaveformSubscription,
};

pub(super) fn run(hertz: f64) {
    let audio = Audio {
        start: 0.0,
        step: 1.0 / 16000.0,
        volts: 1.0,
        ohms: 600.0,
        samples: [0.0; 800].into(),
    };
    let station = |x, z, role| {
        Element::Broadcast(Station {
            position: [x, 0.0, z],
            role,
        })
    };
    let resistor = |ohms| Element::Resistor { ohms };
    let cap = |farads| Element::Capacitor { farads };
    let wire = || {
        Element::ThermalResistor(ThermalResistor {
            ambient_ohms: 0.04,
            coefficient_per_kelvin: 0.0,
            heat_capacity_joules_per_kelvin: 40.0,
            conductance_watts_per_kelvin: 4.0,
            ambient_kelvin: 293.15,
            trip_kelvin: Some(393.15),
        })
    };
    let mut b = Vec::new();
    for n in 0..3 {
        b.push(branch(50 + n, 3 * n, 3 * n + 1, resistor(1e9)));
        b.push(branch(2 * n, 3 * n, 3 * n + 1, cap(1e-6)));
        b.push(branch(
            2 * n + 1,
            3 * n + 1,
            3 * n + 2,
            station(n as f64 * 132.0, 0.0, Role::Antenna { ohms: 50.0 }),
        ));
    }
    b.extend([
        branch(
            6,
            10,
            11,
            Element::SineVoltageSource {
                offset: 0.0,
                peak: 12.0,
                hertz: 400.0,
                phase: 0.0,
            },
        ),
        branch(7, 10, 12, resistor(0.001)),
        branch(8, 12, 13, wire()),
        branch(9, 11, 14, wire()),
        branch(
            10,
            13,
            14,
            station(
                0.0,
                -3.0,
                Role::Transmitter {
                    hertz,
                    audio: audio.clone(),
                },
            ),
        ),
        branch(11, 20, 21, Element::DcVoltageSource { volts: 12.0 }),
        branch(12, 20, 22, resistor(0.001)),
        branch(13, 22, 23, wire()),
        branch(14, 21, 24, wire()),
        branch(15, 23, 24, resistor(10000.0)),
        branch(16, 30, 31, station(264.0, -3.0, Role::Receiver { hertz })),
        branch(17, 30, 32, resistor(600.0)),
        branch(
            18,
            32,
            31,
            cap(1.0 / (std::f64::consts::TAU * 2000.0 * 600.0)),
        ),
        branch(19, 32, 33, cap(1e-5)),
        branch(20, 33, 31, resistor(10000.0)),
    ]);
    let revision = Revision {
        session: Id([1, 1]),
        topology: 1,
        parameters: 1,
        sequence: 0,
    };
    let mut session = CircuitSession::new_adaptive(
        revision,
        TransientCircuit::new(b, None).unwrap(),
        0.05,
        accuracy(),
    )
    .unwrap();
    session
        .subscribe_waveforms(WaveformSubscription {
            revision: Revision {
                sequence: 1,
                ..revision
            },
            channels: vec![WaveformChannel {
                channel: Id([2, 0]),
                positive: port(33),
                negative: port(31),
            }],
            samples_per_second: 16000.0,
            bandwidth_hertz: 2000.0,
            max_samples: 800,
        })
        .unwrap();
    let mut times = Vec::new();
    let mut steps = 0;
    let mut newton_iterations = 0;
    for tick in 0..200 {
        let start = session.accepted().time_seconds;
        let end = (tick + 1) as f64 / 20.0;
        let clock = Instant::now();
        session
            .set_interval(IntervalInputs {
                revision: Revision {
                    sequence: 2 * tick + 2,
                    ..revision
                },
                start,
                end,
                inputs: vec![BranchInterval {
                    owner: port(13).device,
                    branch: Id([1, 10]),
                    value: IntervalValue::Audio {
                        start,
                        samples: audio.samples.clone(),
                    },
                }],
            })
            .unwrap();
        let result = session
            .advance_tick(
                Advance {
                    revision: Revision {
                        sequence: 2 * tick + 3,
                        ..revision
                    },
                    accepted_start: start,
                    requested_end: end,
                    max_steps: i32::MAX as u32,
                    budget_nanos: i64::MAX as u64,
                },
                &AtomicBool::new(false),
            )
            .unwrap();
        times.push(clock.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(result.end, end, "{:?}", result.diagnostic);
        steps += result.work.attempted_steps;
        newton_iterations += em_core::solver::last_advance_profile().newton_iterations;
        let samples = &session.accepted().sampler.channels[0].samples;
        assert_eq!(samples.len(), 800);
        assert!(samples.front().unwrap().0 > start && samples.back().unwrap().0 <= end);
        let (mut real, mut imaginary) = (0.0, 0.0);
        for (index, (_, volts)) in samples.iter().enumerate() {
            let (sin, cos) = (std::f64::consts::TAU * index as f64 * 400.0 / 16000.0).sin_cos();
            real += volts * cos;
            imaginary += volts * sin;
        }
        let pilot_volts = 2.0 * real.hypot(imaginary) / 800.0;
        assert!(pilot_volts > 0.1, "missing 400 Hz pilot: {pilot_volts} V");
    }
    CircuitSession::from_snapshot(&session.snapshot()).expect("radio endpoint restore");
    times.sort_by(f64::total_cmp);
    println!(
        "carrier_hz={hertz} windows=200 attempted_steps={steps} newton_iterations={newton_iterations} p50_ms={:.3} p95_ms={:.3} max_ms={:.3}",
        times[99], times[189], times[199]
    );
}
