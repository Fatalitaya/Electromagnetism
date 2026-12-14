//! --scenario-case PATH runs a single fixture with the suite window policy.
//! EM_SOLVER_EXPERIMENT selects A (baseline), B/C (10x/100x intermediate Newton),
//! D/E (10x/100x electrical error), F (workspace), G (numeric slots), H (mixed LU),
//! I (B+D+F+G), J (I+H), K (F+G), L (winding bridge modal continuation),
//! M (load window budgets), N (carrier, port and driven choke predictors), O (L+M+N),
//! P (N with phase-adaptive wired AM reconstruction).
//! Reference runs always use A.
//! EM_SOLVER_DIAGNOSTICS=1 emits process allocation and solver counters on stderr.
//! Run diagnostics separately from timings. Allocation totals include replay setup and output.
//! Use release builds for timings and numerical comparisons.
//!
//! `--scenario-suite` replays the checked-in fixtures in order. Each snapshot requests
//! one 50 ms window. Tick captures replay the recorded edits through completion.
//! `--accuracy-result <capture.tick|snapshot.bin>` emits observations for benchmark-accuracy.py.
//! Set `EM_GAME_REFERENCE=1` for full transients. Each level of `EM_REPLAY_REFINEMENT`
//! divides the adaptive tolerances by four. Tick refinement requires `--accuracy-result`.
//! `EM_REPLAY_MAX_STEP_SECONDS` caps the step for adaptive snapshot replays.
//!
//! `--broadcast [carrier-hz] [receivers] [steps-per-cycle]` measures a wired AM front end and antenna loads.
//! `--replay <snapshot> [ticks] [rad/s]` advances consecutive 50 ms windows, using captured shaft speeds unless overridden.
//! `--profile <capture>` reports one complete request with inclusive solver timings and dispositions.
//! `--profile-recovery <capture>` also counts identical original matrices and RHS vectors
//! in successive residual-check failures. Its timings include the diagnostic copies.
//! `--matrix-samples <capture>` also emits exponentially spaced sparse systems, RHSs and solutions.
//! `--trial-limits <capture.tick|snapshot.bin>` reports trial estimates and Newton work by physical millisecond.
//! Set EM_REPLAY_SMOOTH_CROSSINGS=interpolate to compare forced rectifier polarity
//! and breakdown splits against ordinary continuous-junction error control.
//! `--replay-tick <capture.tick> [followup_ticks]` applies the recorded edits once.
//! Optional 50 ms windows reuse the resulting session and hold the last interval inputs.
//! Stop at the first protection event, which requires world acknowledgement.
//!
//! Set `EM_TICK_CAPTURE_DIR` to an existing directory before launch. Each event, domain and
//! trigger gets one directory. The first capture there is named `<world_tick>-<sequence>.tick`.
//! To capture another switch, write a fresh event name (ASCII letters, digits or hyphens)
//! to `EM_TICK_CAPTURE_DIR/event` before switching. Without this file the switch
//! trigger is disabled and other triggers use `default`. The stalled trigger fires at slice 100.
//! `EM_NATIVE_TICK_LOG` selects the file for cumulative per-domain profiles.
//!
//! The loaded-motor fixture uses a 20 V peak, 20 Hz star supply at -256 RPM with three 2:1
//! reductions and an encased fan. Identifiers are anonymized.
//! The 4 Hz steady fixture uses a prescribed -22.60929 rad/s shaft speed.
//! The shared-feeder fixture retains all four loaded motors in one electrical domain.
//! The running-rail fixture feeds phase A through a SimuRail axle and the intervening rail segments.
//! The phase-open fixture removes a live motor lead.
//! plant-startup.tick starts the stopped creative plant at 128 RPM with 60 V excitation.
//! full-wave-startup.tick changes the connected bridge drive from rest to 256 RPM
//! without a topology edit. It exercises the first 50 ms of the loaded circuit.
//! plant-reload-a.tick and plant-reload-b.tick are the first slow requests from two
//! 128 RPM plants on world reload with two loaded railway rigs. Use --profile on each
//! to replay to the first protection boundary without the game deadline.
//! The train-power-loss fixture records the thermal roundoff case after disconnecting the line.
//! The machines reload drives four rated rectifiers at 12 V peak and 20 Hz.
//! The two AM reloads have 8 kHz carriers with DC and 50 Hz input respectively.
//! The three-phase-bridge fixtures model a 256 RPM alternator feeding six rated rectifiers.
//! `open` and `loaded` (1 kΩ) start at 0.05 s. `pretrip` starts at 0.55 s after the
//! load changed to 10 mΩ at 0.05 s. Replay one window to observe the first protection event.
//! `--alternator [ticks] [primary-ohms] [tolerance-scale]` starts a cold 4.267 Hz transformer and regulator circuit.
//! `--plant-window [--early-window] [--first-event] [--sampled|--unsampled] [--no-trips]` replays the plant snapshot.
//! For `--profile` or `--plant-window`, EM_CHOKE_TRACE=1 reports modal IDs, integration
//! rules and port errors. EM_CHOKE_PREDICT=0 disables the game pre-Newton step limit.
//! `--full-interval [topology] [requests]` measures complete 50 ms windows.
#[path = "comparison/bridge.rs"]
mod bridge_comparison;
#[path = "comparison/broadcast.rs"]
mod broadcast;

use em_core::{
    model::{element::Element, windings::Windings},
    session::circuit::CircuitSession,
    solver::{
        dc::DcBranch,
        transient::{Accuracy, TransientCircuit},
    },
    state::{InitialConditions, InitialStorage},
};
use em_protocol::contract::{Accepted, Advance, DeviceId, Id, PortId, Revision, Status};
use std::{sync::atomic::AtomicBool, time::Instant};
fn port(n: u64) -> PortId {
    PortId {
        device: DeviceId {
            instance: Id([0, n]),
            generation: 0,
        },
        terminal: 0,
    }
}
fn branch(id: u64, a: u64, b: u64, element: Element) -> DcBranch {
    DcBranch {
        id: Id([1, id]),
        positive: port(a),
        negative: port(b),
        additional_ports: vec![],
        element,
    }
}
fn setup(name: &str) -> (Vec<DcBranch>, Option<InitialConditions>) {
    let mut b = vec![];
    let mut initial = InitialConditions::new();
    match name {
        "chain" => {
            b.push(branch(
                0,
                1023,
                0,
                Element::DcVoltageSource { volts: 1023.0 },
            ));
            for n in 1..1024 {
                b.push(branch(n, n, n - 1, Element::Resistor { ohms: 1.0 }));
            }
        }
        "grid" => {
            let mut push = |a, z, e| b.push(branch(b.len() as u64, a, z, e));
            for r in 0..16 {
                for c in 0..32 {
                    let n = r * 32 + c;
                    if c > 0 {
                        push(n, n - 1, Element::Resistor { ohms: 1.0 });
                    }
                    if r > 0 {
                        push(n, n - 32, Element::Resistor { ohms: 1.0 });
                    }
                }
                push(
                    r * 32 + 31,
                    r * 32,
                    Element::DcVoltageSource { volts: 31.0 },
                );
            }
            for c in 0..32 {
                push(32 + c, c, Element::Resistor { ohms: 2.0 });
            }
        }
        "rc_islands" | "nonlinear_islands" => {
            for island in 0..256 {
                let n = island * 3;
                let k = b.len() as u64;
                let nonlinear = name == "nonlinear_islands";
                b.push(branch(
                    k,
                    n + 1,
                    n,
                    if nonlinear {
                        Element::SineVoltageSource {
                            offset: 0.3,
                            peak: 0.05,
                            hertz: 50.0,
                            phase: 0.0,
                        }
                    } else {
                        Element::DcVoltageSource { volts: 1.0 }
                    },
                ));
                b.push(branch(
                    k + 1,
                    n + 1,
                    n + 2,
                    Element::Resistor {
                        ohms: if nonlinear { 1000.0 } else { 1.0 },
                    },
                ));
                b.push(branch(
                    k + 2,
                    n + 2,
                    n,
                    if nonlinear {
                        Element::Diode {
                            saturation_amperes: 1e-9,
                            thermal_volts: 0.026,
                            junction_farads: 1e-9,
                        }
                    } else {
                        Element::Capacitor { farads: 1.0 }
                    },
                ));
                b.push(branch(
                    k + 3,
                    n + 2,
                    n,
                    Element::Resistor {
                        ohms: if nonlinear { 1000.0 } else { 1.0 },
                    },
                ));
                if !nonlinear {
                    initial.insert(Id([1, k + 2]), InitialStorage::ChargeCoulombs(0.0));
                }
            }
        }
        "coupled_islands" => {
            for island in 0..256 {
                let n = island * 5;
                let k = b.len() as u64;
                b.push(branch(k, n + 1, n, Element::DcVoltageSource { volts: 0.0 }));
                b.push(branch(k + 1, n + 1, n + 2, Element::Resistor { ohms: 1.0 }));
                let mut winding = branch(
                    k + 2,
                    n + 2,
                    n,
                    Element::Windings(Windings {
                        tap: None,
                        primary_henries: 2.0,
                        secondary_henries: 1.0,
                        mutual_henries: 0.5,
                        primary_ohms: 0.1,
                        secondary_ohms: 0.1,
                    }),
                );
                winding.additional_ports = vec![port(n + 3), port(n + 4)];
                b.push(winding);
                b.push(branch(k + 3, n + 3, n + 4, Element::Resistor { ohms: 1.0 }));
                initial.insert(
                    Id([1, k + 2]),
                    InitialStorage::WindingFluxes {
                        primary: 2.5,
                        secondary: 1.5,
                    },
                );
            }
        }
        _ => unreachable!(),
    }
    assert_eq!(b.len(), 1024);
    (
        b,
        if initial.is_empty() {
            None
        } else {
            Some(initial)
        },
    )
}
fn reference_error(name: &str, s: &CircuitSession) -> f64 {
    let t = s.accepted().time_seconds;
    let p = &s.accepted().operating_point;
    match name {
        "chain" => p
            .branches
            .iter()
            .skip(1)
            .map(|p| (p.current - 1.0).abs())
            .fold(0.0, f64::max),
        "grid" => {
            let (grid, _) = setup("grid");
            p.branches
                .iter()
                .map(|p| {
                    let id = p.id.0[1] as usize;
                    let b = &grid;
                    let expected = (b[id].positive.device.instance.0[1] % 32) as f64
                        - (b[id].negative.device.instance.0[1] % 32) as f64;
                    (p.voltage - expected).abs()
                })
                .fold(0.0, f64::max)
        }
        "rc_islands" => {
            let expected = 0.5 * (1.0 - (-2.0 * t).exp());
            p.branches
                .iter()
                .skip(2)
                .step_by(4)
                .map(|p| (p.voltage - expected).abs())
                .fold(0.0, f64::max)
        }
        "nonlinear_islands" => {
            let source = 0.3 + 0.05 * (std::f64::consts::TAU * 50.0 * t).sin();
            let (mut low, mut high) = (0.0, source);
            for _ in 0..100 {
                let v = (low + high) * 0.5;
                if (source - v) / 1000.0 > v / 1000.0 + 1e-9 * (v / 0.026).exp_m1() {
                    low = v;
                } else {
                    high = v;
                }
            }
            p.branches
                .iter()
                .skip(2)
                .step_by(4)
                .map(|p| (p.voltage - (low + high) * 0.5).abs())
                .fold(0.0, f64::max)
        }
        "coupled_islands" => {
            // Use the two eigenvalues to evaluate exp(-L⁻¹Rt) at the initial state (1, 1).
            let a: f64 = 1.1 / 1.75;
            let b = -0.55 / 1.75;
            let d = 2.2 / 1.75;
            let mid = (a + d) * 0.5;
            let delta = (((a - d) * 0.5).powi(2) + b * b).sqrt();
            let expected = (-mid * t).exp()
                * ((delta * t).cosh() - (a - mid + b) / delta * (delta * t).sinh());
            p.branches
                .iter()
                .skip(2)
                .step_by(4)
                .map(|p| (p.current - expected).abs())
                .fold(0.0, f64::max)
        }
        _ => unreachable!(),
    }
}
fn check_replay_result(result: &Accepted) {
    if result.diagnostic.status == Status::Rejected {
        println!(
            r#"{{"outcome":"rejected","candidate_end":{},"requested_end":{},"rejected_steps":{}}}"#,
            result.end, result.requested_end, result.work.rejected_steps
        );
        eprintln!(
            "Session {:?}: {}",
            result.revision.session, result.diagnostic.reason
        );
        std::process::exit(1);
    }
}

fn interval_outcome(result: &Accepted, pending_events: usize) -> &'static str {
    match result.diagnostic.status {
        Status::Ready if result.end == result.requested_end && pending_events == 0 => "complete",
        Status::Partial if pending_events > 0 => {
            eprintln!(
                "session {:?} stopped at {} s: {}",
                result.revision.session, result.end, result.diagnostic.reason
            );
            "protection_event"
        }
        status => panic!(
            "session {:?} advanced to {} of {} s ({status:?}, {pending_events} pending events): {}",
            result.revision.session, result.end, result.requested_end, result.diagnostic.reason
        ),
    }
}

// Eight-block spacing keeps every pair in range as the antenna count grows.
fn antenna_density() {
    for antennas in [2_u64, 4, 8, 16] {
        let mut branches = Vec::new();
        let mut append = |a, b, element, extra: &[u64]| {
            let mut device = branch(branches.len() as u64, a, b, element);
            device
                .additional_ports
                .extend(extra.iter().copied().map(port));
            branches.push(device);
        };
        let mut next = antennas * 3;
        for i in 0..antennas {
            let n = i * 3;
            let load = if i == 0 {
                Element::SineVoltageSource {
                    offset: 0.0,
                    peak: 1.0,
                    hertz: 100.0,
                    phase: 0.0,
                }
            } else {
                Element::Resistor { ohms: 600.0 }
            };
            append(n, n + 1, load, &[]);
            append(n, n + 2, Element::Capacitor { farads: 1e-6 }, &[]);
            append(n + 2, n + 1, Element::Resistor { ohms: 50.0 }, &[]);
            for j in i + 1..antennas {
                let distance = ((j - i) * 8) as f64;
                let attenuation = distance.recip();
                let delay = (distance / 299_792_458.0).max(1e-6);
                append(
                    n + 2,
                    n + 1,
                    Element::Windings(Windings {
                        tap: None,
                        primary_henries: 0.010001,
                        secondary_henries: 0.01 * attenuation.powi(2) + 1e-6,
                        mutual_henries: 0.01 * attenuation,
                        primary_ohms: 0.01,
                        secondary_ohms: 0.01,
                    }),
                    &[next, next + 3],
                );
                append(next, next + 3, Element::Resistor { ohms: 1e9 }, &[]);
                append(
                    next,
                    next + 1,
                    Element::Resistor {
                        ohms: distance * 0.01,
                    },
                    &[],
                );
                append(
                    next + 1,
                    next + 2,
                    Element::Inductor {
                        henries: 50.0 * delay,
                    },
                    &[],
                );
                append(
                    next + 2,
                    next + 3,
                    Element::Capacitor {
                        farads: delay / 50.0,
                    },
                    &[],
                );
                append(next + 2, j * 3 + 2, Element::Resistor { ohms: 50.0 }, &[]);
                append(next + 3, j * 3 + 1, Element::Resistor { ohms: 0.01 }, &[]);
                next += 4;
            }
        }
        let count = branches.len();
        let build = Instant::now();
        let kernel =
            TransientCircuit::new(branches, None).expect("initialize passive antenna network");
        let revision = Revision {
            session: Id([9, antennas]),
            topology: 1,
            parameters: 1,
            sequence: 0,
        };
        let mut session =
            CircuitSession::new_adaptive(revision, kernel, 0.0001, accuracy()).unwrap();
        let build_ms = build.elapsed().as_secs_f64() * 1000.0;
        let start = Instant::now();
        let result = session
            .advance(
                Advance {
                    revision: Revision {
                        sequence: 1,
                        ..revision
                    },
                    accepted_start: 0.0,
                    requested_end: 0.05,
                    max_steps: i32::MAX as u32,
                    budget_nanos: i64::MAX as u64,
                },
                &AtomicBool::new(false),
            )
            .unwrap();
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let outcome = interval_outcome(&result, session.pending_events().len());
        assert_eq!(outcome, "complete", "passive antenna network stopped early");
        println!(
            "{{\"antennas\":{antennas},\"branches\":{count},\"outcome\":\"{outcome}\",\"build_ms\":{build_ms},\"elapsed_ms\":{elapsed_ms},\"physical_seconds\":{},\"accepted_steps\":{},\"rejected_steps\":{}}}",
            result.end, result.work.accepted_steps, result.work.rejected_steps
        );
    }
}

fn replay_details(session: &CircuitSession) -> String {
    let moments = &session.accepted().measurements.branches;
    let state = session.accepted();
    let locals: Vec<_> = state
        .operating_point
        .branches
        .iter()
        .map(|p| &p.local_values)
        .collect();
    let torque_seconds: Vec<_> = moments.iter().map(|m| m.torque_seconds).collect();
    let samples: Vec<Vec<_>> = state
        .sampler
        .channels
        .iter()
        .map(|c| c.samples.iter().map(|&(t, v)| [t, v]).collect())
        .collect();
    let balance = state.energy.balance_residual_joules();
    let events: Vec<_> = session
        .pending_events()
        .iter()
        .map(|e| e.branch.0)
        .collect();
    format!(
        r#""local_values":{locals:?},"torque_seconds":{torque_seconds:?},"waveforms":{samples:?},"energy_residual_joules":{balance},"event_branches":{events:?}"#
    )
}

// Trial-purpose clocks are disjoint on the replay thread. Matrix and Newton
// clocks are nested within them and must not be added to the purpose totals.
fn trial_timing_fields(p: &em_core::solver::replay_profile::ReplayProfile) -> String {
    let unsupported = p
        .harmonic_unsupported
        .iter()
        .map(|([hi, lo], model)| format!(r#""{hi}/{lo}":{model}"#))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        r#""advance_trial_us":{},"protection_probe_trial_us":{},"protection_validation_trial_us":{},"ringing_trial_us":{},"harmonic_decisions":{:?},"collocation_limits":{:?},"harmonic_unsupported":{{{unsupported}}},"line_search_attempts_halvings":{:?}"#,
        p.advance_trials.as_micros(),
        p.probe_trials.as_micros(),
        p.validation_trials.as_micros(),
        p.ringing_trials.as_micros(),
        p.harmonic_decisions,
        p.collocation_limits,
        p.line_search
    )
}

fn factor_update_fields(
    [
        attempts,
        accepted,
        contraction,
        residual,
        limit,
        substitution,
    ]: [u64; 6],
) -> String {
    format!(
        concat!(
            r#""factor_update_attempts":{},"factor_update_accepted":{},"#,
            r#""factor_update_rejected_contraction":{},"factor_update_rejected_residual":{},"#,
            r#""factor_update_rejected_limit":{},"factor_update_rejected_substitution":{}"#
        ),
        attempts, accepted, contraction, residual, limit, substitution
    )
}

// This native snapshot captures the 128 rpm plant immediately before protection operates.
fn plant_window(options: impl Iterator<Item = std::ffi::OsString>) {
    use em_protocol::contract::{IntervalInputs, WaveformSubscription};
    let mut early_window = false;
    let mut first_event = false;
    let mut sampling = None;
    let mut no_trips = false;
    let mut accuracy_after_event = false;
    for option in options {
        match option.to_str() {
            Some("--early-window") => early_window = true,
            Some("--first-event") => first_event = true,
            Some("--unsampled") => sampling = Some(false),
            Some("--sampled") => sampling = Some(true),
            Some("--no-trips") => no_trips = true,
            Some("--accuracy-after-event") => accuracy_after_event = true,
            _ => panic!("Unknown plant-window option {option:?}"),
        }
    }
    let bytes: &[u8] = if early_window {
        include_bytes!("fixtures/plant-560.0s.bin")
    } else {
        include_bytes!("fixtures/plant-560.1s.bin")
    };
    assert!(
        !accuracy_after_event || (!early_window && !first_event && !no_trips && sampling.is_none()),
        "post-event accuracy requires the original protected 560.1 s window"
    );
    let mut session = if accuracy_after_event {
        CircuitSession::replay_snapshot(bytes, refinement_level())
    } else {
        CircuitSession::replay_snapshot(bytes, 0)
    }
    .expect("restore captured plant");
    let start = session.accepted().time_seconds;
    let end = start + 0.05;
    if early_window {
        let inputs = session
            .interval_inputs()
            .expect("captured shaft speeds")
            .inputs
            .clone();
        let mut revision = session.revision();
        revision.sequence += 1;
        session
            .set_interval(IntervalInputs {
                revision,
                start,
                end,
                inputs,
            })
            .expect("install early window");
    }
    let input = session
        .interval_inputs()
        .expect("captured plant input window");
    assert_eq!((input.start, input.end), (start, end));
    if no_trips {
        // Keep the circuit equations, stored energy and contact positions fixed while moving
        // switching thresholds outside the measurement window.
        let changes = session
            .branches()
            .iter()
            .filter_map(|branch| {
                let mut model = branch.element.clone();
                match &mut model {
                    Element::Relay {
                        pickup_volts,
                        dropout_volts,
                        ..
                    } => {
                        *pickup_volts = f64::MAX;
                        *dropout_volts = 0.0;
                    }
                    Element::Rectifier(m) => m.damage = false,
                    Element::ThermalResistor(m) => m.trip_kelvin = None,
                    Element::TappedWire(m) => m.thermal.trip_kelvin = None,
                    _ => return None,
                }
                (model != branch.element).then_some((branch.id, model))
            })
            .collect();
        let mut revision = session.revision();
        revision.sequence += 1;
        revision.parameters += 1;
        session
            .set_parameters(revision, start, changes)
            .expect("set benchmark control parameters");
    }
    if let Some(sampled) = sampling
        && sampled == session.accepted().sampler.channels.is_empty()
    {
        let channels = if sampled {
            let branch = session
                .branches()
                .iter()
                .find(|b| b.positive != b.negative)
                .expect("plant voltage terminals");
            vec![em_protocol::contract::WaveformChannel {
                purpose: em_protocol::contract::ChannelPurpose::Waveform,
                channel: Id([0, 1]),
                positive: branch.positive,
                negative: branch.negative,
            }]
        } else {
            Vec::new()
        };
        let mut revision = session.revision();
        revision.sequence += 1;
        session
            .subscribe_waveforms(WaveformSubscription {
                revision,
                channels,
                samples_per_second: 4096.0,
                bandwidth_hertz: 256.0,
                max_samples: 256,
            })
            .expect("configure benchmark subscriptions");
    }
    let sampled = !session.accepted().sampler.channels.is_empty();
    let window = Instant::now();
    let mut acknowledged = false;
    loop {
        let mut revision = session.revision();
        revision.sequence += 1;
        let clock = Instant::now();
        let initial_energy = session.accepted().energy;
        let request = Advance {
            revision,
            accepted_start: session.accepted().time_seconds,
            requested_end: end,
            max_steps: i32::MAX as u32,
            budget_nanos: i64::MAX as u64,
        };
        let advance = || {
            em_core::solver::profile_advance(|| {
                session.advance_tick(request, &AtomicBool::new(false))
            })
        };
        let (result, replay) = em_core::solver::replay_profile::collect(|| {
            em_core::solver::replay_profile::poll(advance)
        });
        let result = result.expect("advance plant");
        let trial_timing = trial_timing_fields(&replay);
        assert!(
            !no_trips || session.pending_events().is_empty(),
            "Plant control crossed a switching surface"
        );
        let outcome = interval_outcome(&result, session.pending_events().len());
        if accuracy_after_event && session.pending_events().is_empty() {
            assert!(
                acknowledged && result.end == end,
                "missing post-event plant interval"
            );
            accuracy_result(&session, &result, initial_energy);
            let mut found_choke = false;
            for (branch, point) in session
                .branches()
                .iter()
                .zip(&session.accepted().operating_point.branches)
            {
                if let Element::Inductor { henries } = branch.element
                    && henries == 0.4
                {
                    let [hi, lo] = branch.id.0;
                    println!(
                        r#"{{"plant_choke":"{hi}/{lo}","flux_Wb":{}}}"#,
                        henries * point.current
                    );
                    found_choke = true;
                }
            }
            assert!(found_choke, "missing 0.4 H plant choke");
            return;
        }
        let elapsed_ms = clock.elapsed().as_secs_f64() * 1e3;
        let window_ms = window.elapsed().as_secs_f64() * 1e3;
        let details = replay_details(&session);
        let p = em_core::solver::last_advance_profile();
        let factor_updates = factor_update_fields(p.factor_update_counts());
        let actions: Vec<_> = session
            .pending_events()
            .iter()
            .map(|event| event.action)
            .collect();
        let ids: Vec<_> = session
            .pending_events()
            .iter()
            .map(|event| event.id.0)
            .collect();
        let solver_mode = if std::env::var("EM_GAME_REFERENCE").as_deref() == Ok("1")
            || std::env::var("EM_BRIDGE_REFERENCE").as_deref() == Ok("1")
        {
            "reference"
        } else {
            "game"
        };
        let profile = format!(
            r#""solver_mode":"{solver_mode}","symbolic_rebuilds":{},"max_reduced_unknowns":{},"sample_points":{},"game_stages":{},"carrier_steps":{},"envelope_steps":{},"full_factorizations":{},"reduced_factorizations":{},"recovery_failures":{},"second_rhs_solves":{},"factor_hits":{},"newton_iterations":{},"backtracks":{},"linear_solves":{},"factorizations":{},"factor_us":{},"assembly_us":{},"substitution_us":{},"max_unknowns":{},"max_nonzeros":{},"localization_probe_us":{},"localization_validation_us":{},"localization_newton_iterations":{},"localization_factorizations":{}"#,
            p.symbolic_rebuilds,
            p.max_reduced_unknowns,
            p.sample_points,
            p.game_stages,
            p.carrier_steps,
            p.envelope_steps,
            p.factorizations - p.reduced_factorizations,
            p.reduced_factorizations,
            p.recovery_failures,
            p.second_rhs_solves,
            p.factor_hits,
            p.newton_iterations,
            p.backtracks,
            p.linear_solves,
            p.factorizations,
            p.factor_us,
            p.assembly_us,
            p.substitution_us,
            p.max_unknowns,
            p.max_nonzeros,
            p.localization_probe_us,
            p.localization_validation_us,
            p.localization_newton_iterations,
            p.localization_factorizations
        );
        if accuracy_after_event {
            assert!(
                !acknowledged && result.end < end && session.pending_events().len() == 1,
                "expected a single protection event before the post-event interval"
            );
        } else {
            println!(
                r#"{{"outcome":"{outcome}","sampled":{sampled},"frozen_thresholds":{no_trips},"window_start":{start},"end":{},"elapsed_ms":{elapsed_ms},"window_ms":{window_ms},"accepted_steps":{},"rejected_steps":{},"localization_trials":{},"event_ids":{ids:?},"event_actions":{actions:?},{profile},{factor_updates},{trial_timing},{details}}}"#,
                result.end,
                result.work.accepted_steps,
                result.work.rejected_steps,
                result.work.localization_trials
            );
        }
        if session.pending_events().is_empty() || first_event {
            break;
        }
        let ids = session
            .pending_events()
            .iter()
            .map(|event| event.id)
            .collect();
        revision.sequence += 1;
        revision.topology += 1;
        session
            .acknowledge_events(revision, result.end, ids)
            .expect("acknowledge captured protection boundary");
        acknowledged = true;
        if result.end == end {
            break;
        }
    }
}

fn replay_snapshots(paths: impl Iterator<Item = std::ffi::OsString>) {
    for path in paths {
        let bytes = std::fs::read(&path).expect("read native snapshot");
        let mut session =
            CircuitSession::replay_snapshot(&bytes, 0).expect("restore accepted boundary");
        let start = session.accepted().time_seconds;
        let end = start + 0.05;
        if let Some(previous) = session.interval_inputs().filter(|input| input.end < end) {
            let inputs = previous.inputs.clone();
            let base = session.revision();
            let revision = Revision {
                sequence: base.sequence.checked_add(1).unwrap(),
                ..base
            };
            session
                .set_interval(em_protocol::contract::IntervalInputs {
                    revision,
                    start,
                    end,
                    inputs,
                })
                .expect("install captured inputs for the requested snapshot window");
        }
        let base = session.revision();
        let clock = Instant::now();
        let result = session
            .advance(
                Advance {
                    revision: Revision {
                        sequence: base.sequence.checked_add(1).unwrap(),
                        ..base
                    },
                    accepted_start: start,
                    requested_end: end,
                    max_steps: i32::MAX as u32,
                    budget_nanos: i64::MAX as u64,
                },
                &AtomicBool::new(false),
            )
            .expect("advance restored boundary");
        let elapsed_ms = clock.elapsed().as_secs_f64() * 1000.0;
        let outcome = interval_outcome(&result, session.pending_events().len());
        let moments = &session.accepted().measurements.branches;
        let measurement_seconds = result.end - session.accepted().measurements.window_start;
        let voltage_squared_seconds: Vec<_> =
            moments.iter().map(|m| m.voltage_squared_seconds).collect();
        let current_squared_seconds: Vec<_> =
            moments.iter().map(|m| m.current_squared_seconds).collect();
        let net_work_joules: Vec<_> = moments
            .iter()
            .map(|m| m.total_absorbed_joules - m.total_returned_joules)
            .collect();
        let details = replay_details(&session);
        println!(
            "{{\"session\":[{},{}],\"branches\":{},\"outcome\":\"{outcome}\",\"elapsed_ms\":{elapsed_ms},\"physical_seconds\":{},\"accepted_steps\":{},\"rejected_steps\":{},\"pending_events\":{},\"measurement_seconds\":{measurement_seconds},\"voltage_squared_seconds\":{voltage_squared_seconds:?},\"current_squared_seconds\":{current_squared_seconds:?},\"net_work_joules\":{net_work_joules:?},{details}}}",
            base.session.0[0],
            base.session.0[1],
            session.accepted().operating_point.branches.len(),
            result.end - start,
            result.work.accepted_steps,
            result.work.rejected_steps,
            session.pending_events().len()
        );
    }
}

fn accuracy() -> Accuracy {
    Accuracy {
        relative: 1e-3,
        voltage: 1e-6,
        current: 1e-9,
        charge: 1e-15,
        flux: 1e-12,
        energy: 1e-9,
        minimum_step: 1e-12,
    }
}

fn alternator_benchmark(ticks: usize, primary_ohms: f64, scale: f64) {
    use em_core::model::regulator::Regulator;
    use em_protocol::contract::{BranchInterval, IntervalInputs, IntervalValue};
    let speed = 26.8082573;
    let mut branches = vec![
        branch(
            0,
            1,
            0,
            Element::AcShaft {
                k: 1.0,
                omega: speed,
                pole_pairs: 1.0,
                phase: 0.0,
            },
        ),
        branch(1, 1, 2, Element::Inductor { henries: 0.001 }),
        branch(
            2,
            2,
            0,
            Element::Windings(
                Windings::transformer(2.0, 0.1, 0.001, 0.001, primary_ohms, 0.1).unwrap(),
            ),
        ),
        branch(
            3,
            3,
            4,
            Element::Regulator(Regulator {
                target: 24.0,
                seconds: 0.2,
                minimum: 0.25,
                maximum: 2.0,
            }),
        ),
        branch(4, 5, 6, Element::Inductor { henries: 0.05 }),
        branch(5, 6, 4, Element::Meter { ohms: 0.01 }),
        branch(6, 7, 4, Element::Resistor { ohms: 16.0 }),
    ];
    branches[2].additional_ports.extend([port(3), port(4)]);
    branches[3].additional_ports.push(port(5));
    branches[5].additional_ports.push(port(7));
    let shaft = BranchInterval {
        branch: branches[0].id,
        owner: branches[0].positive.device,
        value: IntervalValue::ShaftSpeed(speed),
    };
    let kernel = TransientCircuit::new(branches, None).unwrap();
    let base = Revision {
        session: Id([8, 1]),
        topology: 1,
        parameters: 1,
        sequence: 0,
    };
    let mut limits = accuracy();
    assert!(scale > 0.0 && scale.is_finite());
    for tolerance in [
        &mut limits.relative,
        &mut limits.voltage,
        &mut limits.current,
        &mut limits.charge,
        &mut limits.flux,
        &mut limits.energy,
    ] {
        *tolerance *= scale;
    }
    let mut session = CircuitSession::new_adaptive(base, kernel, 0.05, limits).unwrap();
    for tick in 0..ticks {
        let start = session.accepted().time_seconds;
        let end = start + 0.05;
        let revision = Revision {
            sequence: session.revision().sequence + 1,
            ..base
        };
        session
            .set_interval(IntervalInputs {
                revision,
                start,
                end,
                inputs: vec![shaft.clone()],
            })
            .unwrap();
        let clock = Instant::now();
        let result = session
            .advance(
                Advance {
                    revision: Revision {
                        sequence: revision.sequence + 1,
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
        let ms = clock.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(
            interval_outcome(&result, session.pending_events().len()),
            "complete"
        );
        let m = &session.accepted().measurements.branches;
        println!(
            "{{\"tick\":{tick},\"ms\":{ms},\"steps\":{},\"volts\":{},\"amps\":{},\"load_joules\":{},\"shaft_work\":{},{}}}",
            result.work.accepted_steps,
            (m[6].voltage_squared_seconds / 0.05).sqrt(),
            (m[6].current_squared_seconds / 0.05).sqrt(),
            m[6].total_dissipated_joules,
            m[0].total_returned_joules - m[0].total_absorbed_joules,
            replay_details(&session)
        );
    }
    CircuitSession::from_snapshot(&session.snapshot()).expect("restore alternator endpoint");
}

mod allocations {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static CALLS: AtomicU64 = AtomicU64::new(0);
    static BYTES: AtomicU64 = AtomicU64::new(0);
    struct Counting;

    fn record(size: usize) {
        if ACTIVE.load(Relaxed) {
            CALLS.fetch_add(1, Relaxed);
            BYTES.fetch_add(size as u64, Relaxed);
        }
    }

    // SAFETY: forward the unchanged pointer and layout to System. The counters
    // allocate nothing and count requested bytes, not net live heap usage.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record(layout.size());
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            record(layout.size());
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            record(size);
            unsafe { System.realloc(ptr, layout, size) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    pub fn start() {
        ACTIVE.store(true, Relaxed);
    }
    pub fn report() {
        ACTIVE.store(false, Relaxed);
        eprintln!(
            "allocation_calls={} requested_bytes={}",
            CALLS.load(Relaxed),
            BYTES.load(Relaxed)
        );
    }
}

fn main() {
    let diagnostics = std::env::var("EM_SOLVER_DIAGNOSTICS").as_deref() == Ok("1");
    let group = std::env::var("EM_SOLVER_EXPERIMENT").unwrap_or_else(|_| "A".into());
    let reference = std::env::var_os("EM_GAME_REFERENCE").is_some();
    em_core::solver::experiment::configure(if reference { "A" } else { &group }, diagnostics);
    let helper = std::env::var_os("EM_TRAJECTORY_WORKER").is_some_and(|v| v == "1");
    if diagnostics {
        allocations::start();
    }
    em_core::solver::with_helper(helper, benchmark);
    if diagnostics {
        allocations::report();
        eprintln!("cache {:?}", em_core::solver::cache_stats());
    }
    if diagnostics {
        em_core::solver::experiment::report();
    }
}

// Subtract like lifetime counters first so a short window on an old snapshot
// retains the small imbalance between its independent transfers.
fn window_energy(
    energy: em_core::observation::EnergyLedger,
    initial: em_core::observation::EnergyLedger,
) -> em_core::observation::EnergyLedger {
    em_core::observation::EnergyLedger {
        initial_stored_joules: 0.0,
        stored_joules: energy.stored_joules - initial.stored_joules,
        source_supplied_joules: energy.source_supplied_joules - initial.source_supplied_joules,
        source_absorbed_joules: energy.source_absorbed_joules - initial.source_absorbed_joules,
        dissipated_joules: energy.dissipated_joules - initial.dissipated_joules,
        numerical_damping_joules: energy.numerical_damping_joules
            - initial.numerical_damping_joules,
        parameter_work_joules: energy.parameter_work_joules - initial.parameter_work_joules,
        removed_joules: energy.removed_joules - initial.removed_joules,
    }
}

// Emit only physical observations for the external accuracy benchmark.
fn accuracy_result(
    session: &CircuitSession,
    result: &Accepted,
    initial: em_core::observation::EnergyLedger,
) {
    let observations = session
        .observations(result.revision)
        .expect("accepted observations");
    let outcome = interval_outcome(result, observations.events.len());
    let energy = window_energy(session.accepted().energy, initial);
    println!(
        concat!(
            r#"{{"window":"{}","start":{},"end":{},"supplied_J":{},"absorbed_J":{},"#,
            r#""dissipated_J":{},"storage_change_J":{},"damping_J":{},"parameter_work_J":{},"removed_J":{},"balance_change_J":{}}}"#
        ),
        outcome,
        result.start,
        result.end,
        energy.source_supplied_joules,
        energy.source_absorbed_joules,
        energy.dissipated_joules,
        energy.stored_joules,
        energy.numerical_damping_joules,
        energy.parameter_work_joules,
        energy.removed_joules,
        energy.balance_residual_joules()
    );
    // Only the standalone game accuracy runner needs the fixed shaft inputs.
    if std::env::var_os("EM_REPLAY_SHAFTS").is_some() {
        for b in session.branches() {
            let omega = match b.element {
                Element::AcShaft { omega, .. }
                | Element::FieldAcShaft { omega, .. }
                | Element::FieldShaft { omega, .. } => omega,
                Element::ShaftBoundary {
                    radians_per_second, ..
                } => radians_per_second,
                _ => continue,
            };
            let [hi, lo] = b.id.0;
            let owner = b.positive.device;
            let [a, c] = owner.instance.0;
            println!(
                r#"{{"shaft":"{hi}/{lo}/branch","owner":"{a}/{c}/{}","omega":{omega}}}"#,
                owner.generation
            );
        }
    }
    for r in observations.readings {
        let [hi, lo] = r.branch.0;
        let source = r.source;
        let torque = r
            .torque_newton_metres
            .map_or_else(|| "null".into(), |v| v.to_string());
        let temperature = r
            .temperature_kelvin
            .map_or_else(|| "null".into(), |v| v.to_string());
        println!(
            concat!(
                r#"{{"reading":"{}/{}/{}","mean_V":{},"rms_V":{},"peak_V":{},"end_V":{},"#,
                r#""mean_A":{},"rms_A":{},"peak_A":{},"end_A":{},"power_W":{},"#,
                r#""absorbed_J":{},"returned_J":{},"dissipated_J":{},"torque_Nm":{},"temperature_K":{}}}"#
            ),
            hi,
            lo,
            match source {
                em_protocol::contract::ReadingSource::Branch => "branch",
                em_protocol::contract::ReadingSource::TerminalDifference => "terminal",
            },
            r.mean_voltage,
            r.rms_voltage,
            r.peak_voltage,
            r.end_voltage,
            r.mean_current,
            r.rms_current,
            r.peak_current,
            r.end_current,
            r.active_power,
            r.absorbed_energy,
            r.returned_energy,
            r.dissipated_energy,
            torque,
            temperature
        );
    }
    for event in observations.events {
        let [hi, lo] = event.branch.0;
        println!(
            r#"{{"event":"{hi}/{lo}/{}","time":{},"temperature_K":{},"stored_J":{}}}"#,
            event.action, event.time, event.temperature_kelvin, event.stored_joules
        );
    }
}

fn refinement_level() -> u32 {
    std::env::var("EM_REPLAY_REFINEMENT")
        .map_or(0, |s| s.parse().expect("reference refinement level"))
}

fn replay_tick_file(path: &std::path::Path, results_only: bool) {
    replay_tick_windows(path, results_only, 0)
}

fn replay_tick_windows(path: &std::path::Path, results_only: bool, followups: usize) {
    let bytes = std::fs::read(path).expect("read tick capture");
    let (length, payload) = bytes.split_at_checked(8).expect("tick capture header");
    let (snapshot, request) = payload
        .split_at_checked(u64::from_le_bytes(length.try_into().unwrap()) as usize)
        .expect("complete accepted snapshot");
    let level = if results_only { refinement_level() } else { 0 };
    let initial_energy = CircuitSession::replay_snapshot(snapshot, 0)
        .expect("accepted snapshot")
        .accepted()
        .energy;
    let clock = Instant::now();
    let mut tick = electromagnetism_native::bridge::replay_tick_refined(snapshot, request, level)
        .expect("apply recorded edits");
    let cancelled = AtomicBool::new(false);
    for slice in 1.. {
        let result = em_core::solver::profile_advance(|| tick.poll(&cancelled))
            .expect("poll captured transaction");
        if !results_only {
            let (accepted, pending) = tick.progress();
            let trial = pending.map_or_else(|| "null".into(), |(a, b)| format!("[{a},{b}]"));
            let p = &tick.profile;
            println!(
                r#"{{"accepted_time":{accepted},"pending_trial":{trial},"resumed_trials":{},"harmonic_trials":{},"slice":{slice},"elapsed_ms":{},"factor_us":{},"assembly_us":{},"substitution_us":{},"newton_iterations":{},"unknowns":{},"factorizations":{},"localization_us":{}}}"#,
                p.resumed_trials,
                p.harmonic_trials,
                clock.elapsed().as_secs_f64() * 1000.0,
                p.factor_us,
                p.assembly_us,
                p.substitution_us,
                p.newton_iterations,
                p.max_unknowns,
                p.factorizations,
                p.localization_us
            );
        }
        if let Some(result) = result {
            check_replay_result(&result);
            let session = tick.into_candidate();
            if results_only {
                accuracy_result(&session, &result, initial_energy);
                return;
            }
            let outcome = interval_outcome(&result, session.pending_events().len());
            if std::env::var_os("EM_REPLAY_ELEMENTS").is_some() {
                for b in session.branches() {
                    eprintln!("{:?} {:?}", b.id, b.element);
                }
            }
            use em_protocol::wire::{self, Command};
            let Command::Tick { edits, .. } = wire::decode(request).expect("tick request").command
            else {
                unreachable!()
            };
            let update = edits
                .iter()
                .any(|edit| !matches!(edit, Command::SetInterval(_)));
            let residual_change =
                window_energy(session.accepted().energy, initial_energy).balance_residual_joules();
            println!(
                r#"{{"outcome":"{outcome}","circuit_update":{update},"energy_residual_change_joules":{residual_change},"seconds":{},"accepted_steps":{},"rejected_steps":{},{}}}"#,
                result.end - result.start,
                result.work.accepted_steps,
                result.work.rejected_steps,
                replay_details(&session)
            );
            if followups > 0 && outcome == "complete" {
                replay_continuation(session, followups, None, false);
            }
            break;
        }
    }
}

fn snapshot_request(
    session: CircuitSession,
    inputs: Vec<em_protocol::contract::BranchInterval>,
) -> em_core::session::circuit::TickContinuation {
    let start = session.accepted().time_seconds;
    let end = start + 0.05;
    let mut candidate = session
        .tick_candidate(start)
        .expect("stage next world tick");
    let mut revision = candidate.revision();
    revision.sequence += 1;
    candidate
        .set_interval(em_protocol::contract::IntervalInputs {
            revision,
            start,
            end,
            inputs,
        })
        .unwrap();
    revision.sequence += 1;
    em_core::session::circuit::TickContinuation::new(
        candidate,
        Advance {
            revision,
            accepted_start: start,
            requested_end: end,
            max_steps: i32::MAX as u32,
            budget_nanos: 10_000_000,
        },
    )
}

fn profile_capture(path: &std::path::Path, compare_failures: bool) {
    use em_core::solver::{profile_advance, replay_profile};
    let bytes = std::fs::read(path).expect("read capture");
    let clock = Instant::now();
    let ((result, counters, outcome, setup_us), profile) = replay_profile::collect(|| {
        if compare_failures {
            replay_profile::compare_failed_systems();
        }
        let mut tick = if path.extension().is_some_and(|ext| ext == "tick") {
            let (header, payload) = bytes.split_at_checked(8).expect("tick header");
            let (snapshot, request) = payload
                .split_at_checked(u64::from_le_bytes(header.try_into().unwrap()) as usize)
                .expect("complete captured request");
            electromagnetism_native::bridge::replay_tick(snapshot, request).unwrap()
        } else {
            let session = CircuitSession::replay_snapshot(&bytes, 0).expect("restore snapshot");
            let inputs = session
                .interval_inputs()
                .map(|i| i.inputs.clone())
                .unwrap_or_default();
            snapshot_request(session, inputs)
        };
        let setup_us = clock.elapsed().as_micros();
        let cancelled = AtomicBool::new(false);
        let result = loop {
            if let Some(result) =
                replay_profile::poll(|| profile_advance(|| tick.poll(&cancelled))).unwrap()
            {
                break result;
            }
        };
        check_replay_result(&result);
        let counters = std::mem::take(&mut tick.profile);
        let outcome = interval_outcome(&result, tick.into_candidate().pending_events().len());
        (result, counters, outcome, setup_us)
    });
    let work = result.work;
    let minimum = profile
        .min_trial_seconds
        .map_or_else(|| "null".into(), |s| s.to_string());
    let min_accepted = profile
        .min_accepted_seconds
        .map_or_else(|| "null".into(), |s| s.to_string());
    let damping = profile
        .min_radau_damping
        .map_or_else(|| "null".into(), |v| v.to_string());
    let newton_damping = profile
        .min_newton_damping
        .map_or_else(|| "null".into(), |v| v.to_string());
    let residual = if profile.max_radau_residual_ratio.is_finite() {
        profile.max_radau_residual_ratio.to_string()
    } else {
        "null".into()
    };
    let recovery_rows = profile
        .failed_recovery_rows
        .iter()
        .map(|(row, count)| format!(r#""{row}":{count}"#))
        .collect::<Vec<_>>()
        .join(",");
    let repeats = profile
        .repeated_failed_systems
        .map_or_else(|| "null".into(), |n| n.to_string());
    println!(
        concat!(
            r#"{{"outcome":"{}","physical_seconds":{},"elapsed_us":{},"setup_us":{},{},"topology_us":{},"layouts":{},"#,
            r#""max_unknowns":{},"max_nonzeros":{},"max_reduced_unknowns":{},"full_factorizations":{},"reduced_factorizations":{},"symbolic_rebuilds":{},{},"#,
            r#""reduced_recovery_us":{},"backward_error_us":{},"stage_fallback_us":{},"failed_recovery_rows":{{{}}},"repeated_failed_systems":{},"#,
            r#""assembly_us":{},"factor_us":{},"factorizations":{},"substitution_us":{},"newton_us":{},"newton_iterations":{},"full_newton_iterations":{},"#,
            r#""integration_us":{},"crossing_search_us":{},"crossing_retries":{},"localization_us":{},"localization_trials":{},"#,
            r#""min_accepted_seconds":{},"max_newton_per_trial":{},"failed_trials":{},"radau_newton_errors":{},"#,
            r#""bridge_solves":{},"bridge_fallbacks":{},"bridge_iterations":{},"max_bridge_iterations":{},"#,
            r#""min_radau_damping":{},"damped_radau_updates":{},"max_radau_residual_ratio":{},"#,
            r#""min_newton_damping":{},"line_search_trials":{},"factor_hits":{},"recovery_failures":{},"#,
            r#""min_trial_seconds":{},"attempted_steps":{},"accepted_steps":{},"rejected_steps":{},"discarded_steps":{}}}"#
        ),
        outcome,
        result.end - result.start,
        clock.elapsed().as_micros(),
        setup_us,
        trial_timing_fields(&profile),
        profile.topology.as_micros(),
        profile.layouts,
        counters.max_unknowns,
        counters.max_nonzeros,
        counters.max_reduced_unknowns,
        counters.factorizations - counters.reduced_factorizations,
        counters.reduced_factorizations,
        counters.symbolic_rebuilds,
        factor_update_fields(counters.factor_updates),
        profile.reduced_recovery.as_micros(),
        profile.backward_error.as_micros(),
        profile.stage_fallback.as_micros(),
        recovery_rows,
        repeats,
        counters.assembly_us,
        counters.factor_us,
        counters.factorizations,
        counters.substitution_us,
        profile.nonlinear.as_micros(),
        counters.newton_iterations,
        profile.full_newton_iterations,
        profile.integration.as_micros(),
        profile.crossing_search.as_micros(),
        profile.crossing_retries,
        counters.localization_us,
        work.localization_trials,
        min_accepted,
        profile.max_newton_per_trial,
        profile.failed_trials,
        profile.radau_newton_errors,
        profile.bridge_solves,
        profile.bridge_fallbacks,
        profile.bridge_iterations,
        profile.max_bridge_iterations,
        damping,
        profile.damped_radau_updates,
        residual,
        newton_damping,
        counters.backtracks,
        counters.factor_hits,
        counters.recovery_failures,
        minimum,
        work.attempted_steps,
        work.accepted_steps,
        work.rejected_steps,
        work.discarded_steps
    );
}

fn replay_snapshot_ticks(
    path: std::ffi::OsString,
    ticks: usize,
    speed: Option<std::ffi::OsString>,
    results_only: bool,
) {
    let level = refinement_level();
    let bytes = std::fs::read(path).expect("accepted snapshot");
    let mut session = CircuitSession::replay_snapshot(&bytes, level).unwrap();
    if let Ok(value) = std::env::var("EM_REPLAY_MAX_STEP_SECONDS") {
        let seconds: f64 = value.parse().expect("maximum reference step in seconds");
        assert!(
            seconds.is_finite() && seconds > 0.0,
            "expected a positive finite step"
        );
        let limit = session
            .adaptive_step_limit()
            .expect("expected an adaptive snapshot");
        session.retain_adaptive_step_limit(Some(seconds.min(limit)));
    }
    replay_continuation(session, ticks, speed, results_only);
}

fn replay_continuation(
    mut session: CircuitSession,
    ticks: usize,
    speed: Option<std::ffi::OsString>,
    results_only: bool,
) {
    let mut inputs = session
        .interval_inputs()
        .map(|input| input.inputs.clone())
        .unwrap_or_default();
    if let Some(speed) = speed {
        let speed: f64 = speed
            .to_str()
            .unwrap()
            .parse()
            .expect("shaft speed in rad/s");
        for input in &mut inputs {
            match &mut input.value {
                em_protocol::contract::IntervalValue::ShaftSpeed(omega) => *omega = speed,
                _ => panic!("speed override requires shaft inputs"),
            }
        }
    }
    for tick in 0..ticks {
        let initial_energy = session.accepted().energy;
        let clock = Instant::now();
        let mut continuation = snapshot_request(session, inputs.clone());
        let mut slices = 0;
        let mut harmonic = 0;
        let result = loop {
            slices += 1;
            let result =
                em_core::solver::profile_advance(|| continuation.poll(&AtomicBool::new(false)))
                    .unwrap();
            harmonic += em_core::solver::last_advance_profile().harmonic_trials;
            if let Some(result) = result {
                break result;
            }
        };
        check_replay_result(&result);
        session = continuation.into_candidate();
        if results_only {
            accuracy_result(&session, &result, initial_energy);
            return;
        }
        let ms = clock.elapsed().as_secs_f64() * 1000.0;
        let residual =
            window_energy(session.accepted().energy, initial_energy).balance_residual_joules();
        let events = session.pending_events();
        if interval_outcome(&result, events.len()) == "protection_event" {
            let branches: Vec<_> = events.iter().map(|e| e.branch.0).collect();
            let owners: Vec<_> = events
                .iter()
                .map(|e| {
                    let branch = session
                        .branches()
                        .iter()
                        .find(|b| b.id == e.branch)
                        .unwrap();
                    let owner = branch.positive.device;
                    [owner.instance.0[0], owner.instance.0[1], owner.generation]
                })
                .collect();
            println!(
                "{{\"tick\":{tick},\"ms\":{ms},\"event_time\":{},\"event_branches\":{branches:?},\"owners\":{owners:?}}}",
                result.end
            );
            break;
        }
        let m = &session.accepted().measurements.branches;
        let rms: Vec<_> = m
            .iter()
            .map(|m| (m.voltage_squared_seconds / 0.05).sqrt())
            .collect();
        let amps: Vec<_> = m
            .iter()
            .map(|m| (m.current_squared_seconds / 0.05).sqrt())
            .collect();
        let torque: Vec<_> = m.iter().map(|m| m.torque_seconds / 0.05).collect();
        let watts: Vec<_> = m
            .iter()
            .map(|m| (m.absorbed_joules - m.returned_joules) / 0.05)
            .collect();
        let work: Vec<_> = m
            .iter()
            .map(|m| m.total_absorbed_joules - m.total_returned_joules)
            .collect();
        println!(
            "{{\"tick\":{tick},\"ms\":{ms},\"energy_residual_change_joules\":{residual},\"slices\":{slices},\"harmonic\":{harmonic},\"watts\":{watts:?},\"torque\":{torque:?},\"steps\":{},\"volts\":{rms:?},\"amps\":{amps:?},\"work\":{work:?}}}",
            result.work.accepted_steps
        );
    }
    let checkpoint = session.snapshot();
    let restored = CircuitSession::from_snapshot(&checkpoint).expect("restore replay endpoint");
    assert_eq!(restored.snapshot(), checkpoint);
    assert_eq!(restored.pending_events(), session.pending_events());
    let mut expected = session.accepted().clone();
    // Published waveform samples expire on restore. The filter poles and
    // sampling clock must still reproduce the accepted boundary exactly.
    expected.sampler.reset_output();
    assert_eq!(restored.accepted(), &expected);
}

#[path = "comparison/domains.rs"]
mod domains;

fn benchmark() {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next();
    let mode_name = mode.as_deref().and_then(|s| s.to_str());
    if mode_name == Some("--domains") {
        let count = args.next().unwrap().to_str().unwrap().parse().unwrap();
        let ticks = args
            .next()
            .map_or(1000, |s| s.to_str().unwrap().parse().unwrap());
        domains::run(count, ticks);
        return;
    }
    if matches!(
        mode_name,
        Some("--ringing-replay" | "--ringing-accuracy" | "--ringing-ports")
    ) {
        use em_core::solver::transient::ringing;
        em_core::model::catalog::initialize();
        let cycles: usize = args
            .next()
            .and_then(|s| s.to_str()?.parse().ok())
            .expect("expected cycle count 0, 1, 2, 4 or 8");
        let path = std::path::PathBuf::from(args.next().expect("loaded bridge tick capture"));
        let bytes = std::fs::read(&path).expect("read tick");
        let (header, payload) = bytes.split_at_checked(8).expect("tick capture header");
        let (snapshot, _) = payload
            .split_at_checked(u64::from_le_bytes(header.try_into().unwrap()) as usize)
            .expect("complete accepted snapshot");
        let session =
            CircuitSession::replay_snapshot(snapshot, 0).expect("restore accepted snapshot");
        let mut options = args.peekable();
        let boundary = if options.next_if(|s| s == "--boundary").is_some() {
            match options.next().as_deref().and_then(|s| s.to_str()) {
                Some("meters") => ringing::Boundary::Meters,
                Some("secondary-local") => ringing::Boundary::SecondaryLocal,
                _ => panic!("expected --boundary meters or secondary-local"),
            }
        } else {
            ringing::Boundary::Meters
        };
        let trace = options.next().map(Into::into);
        let ports = mode_name == Some("--ringing-ports");
        assert!(
            !ports || cycles == 0 && trace.is_some(),
            "port screening requires baseline cycles=0 and an output path"
        );
        assert!(options.next().is_none(), "unexpected ringing option");
        ringing::configure(
            session.accepted().time_seconds,
            cycles,
            boundary,
            ports,
            trace,
        );
        if mode_name == Some("--ringing-accuracy") {
            replay_tick_file(&path, true);
        } else {
            profile_capture(&path, false);
        }
        ringing::report();
        return;
    }
    if matches!(
        mode_name,
        Some("--profile" | "--profile-recovery" | "--matrix-samples")
    ) {
        em_core::model::catalog::initialize();
        let path = args.next().expect("capture path");
        let run = || {
            profile_capture(
                std::path::Path::new(&path),
                mode_name == Some("--profile-recovery"),
            )
        };
        if mode_name == Some("--matrix-samples") {
            em_core::solver::replay_profile::with_matrix_samples(run);
        } else {
            run();
        }
        return;
    }
    if mode_name == Some("--trial-limits") {
        em_core::model::catalog::initialize();
        let path =
            std::path::PathBuf::from(args.next().expect("--trial-limits requires a capture"));
        em_core::solver::profile_trial_limits(|| {
            if path.extension().is_some_and(|ext| ext == "tick") {
                replay_tick_file(&path, false);
            } else {
                replay_snapshot_ticks(path.into_os_string(), 1, None, false);
            }
        });
        return;
    }
    if mode_name == Some("--scenario-case") {
        em_core::model::catalog::initialize();
        let path = std::path::PathBuf::from(args.next().expect("fixture"));
        if path.extension().is_some_and(|ext| ext == "tick") {
            replay_tick_file(&path, false);
        } else {
            replay_snapshots(std::iter::once(path.into_os_string()));
        }
        return;
    }
    if mode_name == Some("--scenario-suite") {
        em_core::model::catalog::initialize();
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/fixtures");
        for fixture in [
            "train-power-loss.tick",
            "three-phase-running-rail-open.tick",
            "three-phase-running-rail-restore.tick",
            "three-phase-motor-phase-open.tick",
            "three-phase-loaded-motor.bin",
            "three-phase-motor-4hz-steady.bin",
            "three-phase-shared-feeder.bin",
            "three-phase-running-rail.bin",
            "three-phase-bridge-open.bin",
            "three-phase-bridge-loaded.bin",
            "three-phase-bridge-pretrip.bin",
            "full-wave-startup.tick",
            "full-wave-loaded-baseline.tick",
            "full-wave-secondary-phase-open.tick",
            "full-wave-restore-secondary-phase-open.tick",
            "full-wave-secondary-neutral-open.tick",
            "full-wave-restore-secondary-neutral-open.tick",
            "full-wave-two-primary-phases-open.tick",
            "full-wave-continuous-two-primary-phases-open.tick",
            "full-wave-restore-two-primary-phases-open.tick",
            "full-wave-restore-secondary-line-to-line.tick",
            "full-wave-restore-positive-bus-split.tick",
            "full-wave-diode-bypass-first-trip.tick",
            "full-wave-diode-bypass-second-trip.tick",
            "full-wave-diode-bypass-after-trips.tick",
            "plant-560.0s.bin",
            "plant-560.1s.bin",
            "plant-startup.tick",
            "plant-reload-a.tick",
            "plant-reload-b.tick",
            "machines-sine-bridge-reload.tick",
            // "radio-am-dc-reload.tick",
            // "radio-am-50hz-reload.tick",
        ] {
            println!(r#"{{"fixture":"{fixture}"}}"#);
            let path = fixtures.join(fixture);
            if fixture.ends_with(".tick") {
                replay_tick_file(&path, false);
            } else {
                replay_snapshots(std::iter::once(path.into_os_string()));
            }
        }
        return;
    }
    if matches!(
        mode_name,
        Some(
            "--broadcast"
                | "--broadcast-game"
                | "--broadcast-game-no-scope"
                | "--broadcast-no-scope"
        )
    ) {
        broadcast::run(
            args.next()
                .map_or(8000.0, |v| v.to_str().unwrap().parse().unwrap()),
            args.next()
                .map_or(1, |v| v.to_str().unwrap().parse().unwrap()),
            args.next()
                .map_or(32, |v| v.to_str().unwrap().parse().unwrap()),
            mode_name.unwrap().contains("-game"),
            !mode_name.unwrap().ends_with("-no-scope"),
        );
        return;
    }
    if matches!(mode_name, Some("--bridge-stages" | "--port-stages")) {
        let path = std::path::PathBuf::from(args.next().expect("checkpoint or tick capture path"));
        let seed = std::fs::read(&path).unwrap();
        let h = args
            .next()
            .expect("step seconds")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let mut session = if path.extension().is_some_and(|ext| ext == "tick") {
            let (size, bytes) = seed.split_at_checked(8).expect("tick capture header");
            let (snapshot, request) = bytes
                .split_at_checked(u64::from_le_bytes(size.try_into().unwrap()) as usize)
                .expect("complete accepted snapshot");
            electromagnetism_native::bridge::replay_tick(snapshot, request)
                .unwrap()
                .into_candidate()
        } else {
            CircuitSession::from_snapshot(&seed).unwrap()
        };
        let [full, reduced] = if mode_name == Some("--bridge-stages") {
            bridge_comparison::prescribe(&mut session, 256.0);
            session.compare_bridge_stages(h)
        } else {
            session.compare_port_stages(h)
        }
        .unwrap();
        for (stage, (a, b)) in full.iter().zip(&reduced).enumerate() {
            let mut worst = 0.0_f64;
            for (p, q) in a.branches.iter().zip(&b.branches) {
                assert_eq!(p.id, q.id);
                for (&x, &y) in p.local_values.iter().zip(&q.local_values) {
                    let error = (x - y).abs() / (1e-8 + 1e-8 * x.abs());
                    assert!(error.is_finite());
                    worst = worst.max(error);
                }
            }
            println!("stage={stage} step_seconds={h} worst_tolerance_multiple={worst}");
            assert!(worst <= 1.0);
        }
        return;
    }
    if mode.as_deref() == Some(std::ffi::OsStr::new("--bridge-comparison")) {
        em_core::model::catalog::initialize();
        bridge_comparison::run(
            args,
            |bytes, level| CircuitSession::replay_snapshot(bytes, level).unwrap(),
            || em_core::solver::last_advance_profile().radau_fallbacks,
        );
        return;
    }
    if mode.as_deref() == Some(std::ffi::OsStr::new("--plant-window")) {
        plant_window(args);
        return;
    }
    if mode.as_deref() == Some(std::ffi::OsStr::new("--replay-tick")) {
        em_core::model::catalog::initialize();
        let path = args.next().expect("capture.tick");
        let followups = args.next().map_or(0, |n| {
            n.to_str()
                .unwrap()
                .parse()
                .expect("number of follow-up windows")
        });
        replay_tick_windows(std::path::Path::new(&path), false, followups);
        return;
    }
    let results_only = mode_name == Some("--accuracy-result");
    if results_only || mode_name == Some("--replay") {
        let path = args.next().expect("accepted snapshot");
        if results_only {
            em_core::model::catalog::initialize();
            let fixture = std::path::Path::new(&path);
            if fixture.extension().is_some_and(|ext| ext == "tick") {
                replay_tick_file(fixture, true);
                return;
            }
        }
        let ticks = args.next().map_or(if results_only { 1 } else { 4 }, |s| {
            s.to_str().unwrap().parse::<usize>().unwrap()
        });
        replay_snapshot_ticks(path, ticks, args.next(), results_only);
        return;
    }
    if mode.as_deref() == Some(std::ffi::OsStr::new("--alternator")) {
        let ticks = args
            .next()
            .map_or(120, |s| s.to_str().unwrap().parse().unwrap());
        let primary_ohms = args
            .next()
            .map_or(0.2, |s| s.to_str().unwrap().parse().unwrap());
        let scale = args
            .next()
            .map_or(1.0, |s| s.to_str().unwrap().parse().unwrap());
        alternator_benchmark(ticks, primary_ohms, scale);
        return;
    }
    if mode.as_deref() == Some(std::ffi::OsStr::new("--antennas")) {
        antenna_density();
        return;
    }
    if mode.as_deref() == Some(std::ffi::OsStr::new("--snapshot")) {
        let first = args
            .next()
            .expect("--snapshot needs at least one native snapshot file");
        replay_snapshots(std::iter::once(first).chain(args));
        return;
    }
    let game = mode.as_deref() == Some(std::ffi::OsStr::new("--scale-game"));
    let reference = mode.as_deref() == Some(std::ffi::OsStr::new("--scale-reference"));
    let full =
        game || reference || mode.as_deref() == Some(std::ffi::OsStr::new("--full-interval"));
    assert!(mode.is_none() || full, "unknown scale benchmark mode");
    let solver_mode = if game
        && !["EM_GAME_REFERENCE", "EM_BRIDGE_REFERENCE"]
            .iter()
            .any(|key| std::env::var(key).as_deref() == Ok("1"))
    {
        "game"
    } else {
        "reference"
    };
    let max_step_seconds = if game || reference { 0.05 } else { 0.0001 };
    let algorithm = if game { "advance_tick" } else { "advance" };
    let budget_ms = if full { "null" } else { "20" };
    let topologies = [
        "chain",
        "grid",
        "rc_islands",
        "nonlinear_islands",
        "coupled_islands",
    ];
    let selected = args.next().map(|s| s.into_string().expect("topology name"));
    if let Some(name) = &selected {
        assert!(
            topologies.contains(&name.as_str()),
            "unknown topology {name}"
        );
    }
    let requests: u32 = args.next().map_or(20, |s| {
        s.to_str().unwrap().parse().expect("positive request count")
    });
    assert!(
        requests > 0 && args.next().is_none(),
        "expected topology and positive request count"
    );
    for name in topologies
        .into_iter()
        .filter(|name| selected.as_deref().is_none_or(|s| s == *name))
    {
        let (branches, initial) = setup(name);
        let build = Instant::now();
        let kernel = TransientCircuit::new(branches, initial.as_ref()).unwrap();
        let revision = Revision {
            session: Id([8, 1]),
            topology: 1,
            parameters: 1,
            sequence: 0,
        };
        let mut session =
            CircuitSession::new_adaptive(revision, kernel, max_step_seconds, accuracy()).unwrap();
        let build_ms = build.elapsed().as_secs_f64() * 1000.0;
        let mut elapsed = vec![];
        let mut rejected = 0;
        let mut accepted = 0;
        let mut discarded = 0;
        let mut error: f64 = 0.0;
        for sequence in 1..=u64::from(requests) {
            let start = session.accepted().time_seconds;
            let request = Advance {
                revision: Revision {
                    sequence,
                    ..revision
                },
                accepted_start: start,
                requested_end: start + 0.05,
                max_steps: if full { i32::MAX as u32 } else { 10000 },
                budget_nanos: if full { i64::MAX as u64 } else { 20_000_000 },
            };
            let clock = Instant::now();
            let cancelled = AtomicBool::new(false);
            let result = if game {
                session.advance_tick(request, &cancelled)
            } else {
                session.advance(request, &cancelled)
            }
            .unwrap();
            elapsed.push(clock.elapsed().as_secs_f64() * 1000.0);
            if full {
                assert_eq!(
                    interval_outcome(&result, session.pending_events().len()),
                    "complete"
                );
            } else if result.diagnostic.status != Status::Partial {
                interval_outcome(&result, session.pending_events().len());
            }
            accepted += u64::from(result.work.accepted_steps);
            rejected += u64::from(result.work.rejected_steps);
            discarded += u64::from(result.work.discarded_steps);
            error = error.max(reference_error(name, &session));
        }
        elapsed.sort_by(f64::total_cmp);
        let percentile = |percent: usize| elapsed[(elapsed.len() * percent).div_ceil(100) - 1];
        let time = session.accepted().time_seconds;
        let snapshot = session.snapshot().len();
        let unit = if name == "chain" || name == "coupled_islands" {
            "A"
        } else {
            "V"
        };
        println!(
            "{{\"topology\":\"{name}\",\"solver_mode\":\"{solver_mode}\",\"algorithm\":\"{algorithm}\",\"max_step_seconds\":{max_step_seconds},\"window_seconds\":0.05,\"branches\":1024,\"build_ms\":{build_ms},\"request_count\":{requests},\"request_budget_ms\":{budget_ms},\"p50_ms\":{},\"p95_ms\":{},\"p99_ms\":{},\"accepted_steps\":{accepted},\"rejected_steps\":{rejected},\"discarded_steps\":{discarded},\"accepted_seconds\":{time},\"uncompleted_seconds\":{},\"max_reference_error\":{error},\"error_unit\":\"{unit}\",\"energy_residual_joules\":{},\"snapshot_bytes\":{snapshot}}}",
            percentile(50),
            percentile(95),
            percentile(99),
            (f64::from(requests) * 0.05 - time).max(0.0),
            session.accepted().energy.balance_residual_joules()
        );
    }
}
