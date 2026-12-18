//! Dispatch decoded requests and manage bounded, single-use handle identities. JNI owns the
//! cross-language references.
use em_core::{
    model::element::Element,
    session::circuit::{CircuitSession, TickContinuation},
    solver::{
        dc::DcBranch,
        transient::{Accuracy, TransientCircuit},
    },
    state::{AcceptedState, InitialConditions, InitialStorage},
};
use em_protocol::{
    contract::{Id, Revision, Status},
    wire::{self, Command, Reader, Writer},
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

mod commands;
mod encode;
mod registry;
mod repartition;
mod replay;
mod session;
mod transaction;

use commands::session_command;
use encode::{write_accepted, write_observations, write_state, write_work};
use registry::{Entry, MAX_LIVE_SESSIONS, RepartitionReceipt, registry};
use repartition::repartition;
pub use replay::{replay_tick, replay_tick_from_session, replay_tick_refined};
use session::{create_session, dispatch_session};
use transaction::{prepare_tick, resolve_tick, retain_tick, run_tick};

pub fn response(status: u32, reason: &str, payload: &[u8]) -> Vec<u8> {
    let mut w = Writer::default();
    w.u32(wire::MAGIC);
    w.u32(status);
    w.string(reason);
    w.0.extend(payload);
    w.0
}

pub fn dispatch(bytes: &[u8]) -> Vec<u8> {
    dispatch_until(bytes, None)
}

pub fn dispatch_until(bytes: &[u8], deadline: Option<std::time::Instant>) -> Vec<u8> {
    contain(|| execute(bytes, deadline))
}

fn contain(action: impl FnOnce() -> Result<Vec<u8>, String> + std::panic::UnwindSafe) -> Vec<u8> {
    match std::panic::catch_unwind(action) {
        Ok(Ok(payload)) => response(0, "", &payload),
        // A panic during publication can leave ownership uncertain. A poisoned
        // registry cannot prove a previous request was rejected.
        Ok(Err(reason)) if registry().is_poisoned() => response(2, &reason, &[]),
        Ok(Err(reason)) => response(1, &reason, &[]),
        // Stop using a poisoned session because a panic may have interrupted a mutation.
        Err(_) => response(
            2,
            "Recoverable native panic; affected locked session is quarantined",
            &[],
        ),
    }
}

fn execute(bytes: &[u8], deadline: Option<std::time::Instant>) -> Result<Vec<u8>, String> {
    // Decode before taking a session lock so malformed input cannot partially apply an edit.
    let request = wire::decode(bytes)?;
    let mut w = Writer::default();
    match request.command {
        Command::Repartition(request) => return repartition(request, bytes),
        Command::InspectSnapshot(bytes) => {
            let mut reader = Reader::new(&bytes)?;
            if reader.u32()? > 1 {
                return Err("Invalid snapshot cancellation flag".into());
            }
            let snapshot = reader.blob()?;
            reader.finish()?;
            let session = CircuitSession::from_snapshot(&snapshot).map_err(|d| d.reason)?;
            w.revision(session.revision());
            w.f64(session.accepted().time_seconds);
            w.u32(session.pending_events().len() as u32);
            for event in session.pending_events() {
                w.id(event.id);
            }
        }
        Command::Info => {}
        Command::PlanStatistics => {
            let stats = em_core::solver::cache_stats();
            w.u64(stats.hits);
            w.u64(stats.misses);
            w.u64(stats.evictions);
            w.u64(stats.charged_bytes as u64);
            w.u64(em_core::solver::transient::plan_builds());
        }
        Command::Create {
            revision,
            max_step,
            accuracy,
            explicit_initial,
            branches,
        } => return create_session(revision, max_step, accuracy, explicit_initial, branches),
        command => return dispatch_session(request.handle, command, bytes, deadline),
    }
    Ok(w.0)
}
