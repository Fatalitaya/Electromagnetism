//! Native portion of a mixed tick. World capture and delivery require AutoJS.
use super::*;
use std::sync::mpsc;

fn domain(index: usize) -> CircuitSession {
    let source = match index % 4 {
        0 => Element::DcVoltageSource { volts: 0. },
        1 => Element::DcVoltageSource { volts: 12. },
        2 => Element::SineVoltageSource {
            offset: 0.,
            peak: 12.,
            hertz: 50.,
            phase: 0.,
        },
        _ => {
            return CircuitSession::replay_snapshot(
                include_bytes!("../fixtures/three-phase-motor-4hz-steady.bin"),
                0,
            )
            .unwrap();
        }
    };
    let id = index as u64 * 2;
    let branches = vec![
        branch(id + 1, id + 1, id + 2, source),
        branch(id + 2, id + 1, id + 2, Element::Resistor { ohms: 12. }),
    ];
    let revision = Revision {
        session: Id([8, id + 1]),
        topology: 1,
        parameters: 1,
        sequence: 0,
    };
    CircuitSession::new_adaptive(
        revision,
        TransientCircuit::new(branches, None).unwrap(),
        0.05,
        accuracy(),
    )
    .unwrap()
}

fn advance(session: CircuitSession) -> CircuitSession {
    let inputs = session
        .interval_inputs()
        .map(|i| i.inputs.clone())
        .unwrap_or_default();
    let mut continuation = snapshot_request(session, inputs);
    let cancelled = AtomicBool::new(false);
    loop {
        if let Some(result) = continuation.poll(&cancelled).unwrap() {
            let candidate = continuation.into_candidate();
            assert_eq!(
                interval_outcome(&result, candidate.pending_events().len()),
                "complete"
            );
            return candidate;
        }
    }
}

pub(super) fn run(count: usize, ticks: usize) {
    assert!(matches!(count, 32 | 64 | 128) && ticks > 0);
    let workers = std::thread::available_parallelism().unwrap().get().min(16);
    let start = Instant::now();
    let mut batches: Vec<Vec<_>> = (0..workers).map(|_| Vec::new()).collect();
    for i in 0..count {
        // Rotate assignment to distribute mechanical loads across workers.
        batches[(i + i / workers) % workers].push((i % 4, domain(i)));
    }
    let init_ms = start.elapsed().as_secs_f64() * 1000.;
    let mut elapsed = Vec::with_capacity(ticks);
    let mut samples: [Vec<f64>; 4] = Default::default();
    std::thread::scope(|scope| {
        let (done, results) = mpsc::channel();
        let senders: Vec<_> = batches
            .into_iter()
            .map(|mut batch| {
                let (tx, rx) = mpsc::channel();
                let done = done.clone();
                scope.spawn(move || {
                    while rx.recv().is_ok() {
                        let mut times = Vec::with_capacity(batch.len());
                        batch = batch
                            .into_iter()
                            .map(|(kind, session)| {
                                let clock = Instant::now();
                                let session = advance(session);
                                times.push((kind, clock.elapsed().as_secs_f64() * 1000.));
                                (kind, session)
                            })
                            .collect();
                        done.send(times).unwrap();
                    }
                });
                tx
            })
            .collect();
        drop(done);
        for _ in 0..ticks {
            let clock = Instant::now();
            for tx in &senders {
                tx.send(()).unwrap();
            }
            for _ in 0..workers {
                for (kind, ms) in results.recv().unwrap() {
                    samples[kind].push(ms);
                }
            }
            elapsed.push(clock.elapsed().as_secs_f64() * 1000.);
        }
    });
    let cold_ms = elapsed[0];
    elapsed.sort_by(f64::total_cmp);
    let p99 = elapsed[(ticks * 99).div_ceil(100) - 1];
    let over = elapsed.iter().filter(|&&ms| ms > 5.).count();
    let cache = em_core::solver::cache_stats();
    println!(
        "domains={count} workers={workers} ticks={ticks} init_ms={init_ms:.4} cold_ms={cold_ms:.4} p99_ms={p99:.4} over_5ms={over} cache={cache:?}"
    );
    for (name, mut times) in ["idle", "dc", "ac", "motor"].into_iter().zip(samples) {
        times.sort_by(f64::total_cmp);
        println!(
            "{name} median_ms={:.6} p99_ms={:.6}",
            times[times.len() / 2],
            times[(times.len() * 99).div_ceil(100) - 1]
        );
    }
}
