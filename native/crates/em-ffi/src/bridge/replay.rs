use super::*;

/// Reconstruct the same candidate and ordered edits as the JNI tick dispatcher.
pub fn replay_tick(snapshot: &[u8], request: &[u8]) -> Result<TickContinuation, String> {
    replay_tick_refined(snapshot, request, 0)
}

pub fn replay_tick_refined(
    snapshot: &[u8],
    request: &[u8],
    level: u32,
) -> Result<TickContinuation, String> {
    let session = CircuitSession::replay_snapshot(snapshot, level).map_err(|d| d.reason)?;
    replay_tick_from_session(&session, request)
}

/// Run the recorded edits on the same restored session that owns the prepared plans.
pub fn replay_tick_from_session(
    session: &CircuitSession,
    request: &[u8],
) -> Result<TickContinuation, String> {
    let Command::Tick {
        base,
        revision,
        world_tick,
        offset,
        seconds,
        edits,
        ..
    } = wire::decode(request)?.command
    else {
        return Err("Expected a tick request".into());
    };
    if base != session.revision() {
        return Err("Replay base mismatch".into());
    }
    prepare_tick(
        session,
        revision,
        world_tick as f64 * 0.05 + offset,
        offset,
        seconds,
        edits,
        &AtomicBool::new(false),
        None,
    )
}
