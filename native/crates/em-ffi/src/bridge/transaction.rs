use super::*;

pub(super) fn retain_tick(
    entry: &Entry,
    session: &CircuitSession,
    base: Revision,
    candidate: Revision,
    restore: bool,
) -> Result<Vec<u8>, String> {
    if session.revision() != base {
        return Err("Stale retained tick base".into());
    }
    let mut staged = entry
        .staged
        .lock()
        .map_err(|_| "Tick candidate quarantined")?;
    let mut retained = entry
        .retained
        .lock()
        .map_err(|_| "Retained candidate quarantined")?;
    let mut receipt = entry
        .tick_receipt
        .lock()
        .map_err(|_| "Tick receipt quarantined")?;
    let active = staged
        .as_ref()
        .is_some_and(|(b, s)| *b == base && s.revision() == candidate);
    let parked = retained
        .as_ref()
        .is_some_and(|(b, s, _)| *b == base && s.revision() == candidate);
    if restore {
        if active && retained.is_none() {
            return Ok(Vec::new());
        }
        if !parked || staged.is_some() {
            return Err("Cannot restore retained candidate".into());
        }
        let (b, s, r) = retained.take().unwrap();
        *staged = Some((b, s));
        *receipt = r;
    } else {
        if parked && staged.is_none() {
            return Ok(Vec::new());
        }
        if !active || retained.is_some() {
            return Err("Cannot retain staged candidate".into());
        }
        let (b, s) = staged.take().unwrap();
        *retained = Some((b, s, receipt.take()));
    }
    Ok(Vec::new())
}

pub(super) fn resolve_tick(
    entry: &Entry,
    session: &mut CircuitSession,
    base: Revision,
    candidate: Revision,
    accept: bool,
) -> Result<Vec<u8>, String> {
    let mut slot = entry
        .staged
        .lock()
        .map_err(|_| "Tick candidate quarantined")?;
    let mut decision = entry
        .decision
        .lock()
        .map_err(|_| "Tick decision quarantined")?;
    if let Some((old_base, old_candidate, old_accept)) = *decision
        && (old_base, old_candidate) == (base, candidate)
    {
        return if old_accept == accept {
            Ok(Vec::new())
        } else {
            Err("Conflicting tick decision".into())
        };
    }
    if !accept && session.revision() == base {
        let mut retained = entry
            .retained
            .lock()
            .map_err(|_| "Retained candidate quarantined")?;
        if retained
            .as_ref()
            .is_some_and(|(b, s, _)| *b == base && s.revision() == candidate)
        {
            retained.take();
            *decision = Some((base, candidate, false));
            return Ok(Vec::new());
        }
    }
    if !accept && slot.is_none() && session.revision() == base {
        let mut pending = entry
            .continuation
            .lock()
            .map_err(|_| "Tick continuation quarantined")?;
        if let Some((key, r, _)) = pending.as_ref() {
            if *r != base
                || !matches!(wire::decode(key)?.command,Command::Tick {revision,base:b,..}
                                    if revision==candidate && b==base)
            {
                return Err("Stale abort request".into());
            }
            pending.take();
        } else {
            return Err("No matching candidate to discard".into());
        }
        *decision = Some((base, candidate, false));
        return Ok(Vec::new());
    }
    if session.revision() != base
        || !slot
            .as_ref()
            .is_some_and(|(r, s)| *r == base && s.revision() == candidate)
    {
        return Err("Staged tick revision conflict".into());
    }
    let (_, next) = slot.take().unwrap();
    if accept {
        entry
            .retained
            .lock()
            .map_err(|_| "Retained candidate quarantined")?
            .take();
        *session = next;
    }
    *decision = Some((base, candidate, accept));
    Ok(Vec::new())
}

pub(super) fn run_tick(
    entry: &Entry,
    session: &CircuitSession,
    command: Command,
    bytes: &[u8],
    deadline: Option<std::time::Instant>,
) -> Result<Vec<u8>, String> {
    let mut w = Writer::default();
    let Command::Tick {
        base,
        revision,
        world_tick,
        offset,
        seconds,
        edits,
    } = command
    else {
        unreachable!()
    };
    let mut receipt = entry
        .tick_receipt
        .lock()
        .map_err(|_| "Tick receipt quarantined")?;
    if session.revision() == revision
        && let Some((request, response)) = receipt.as_ref()
        && request == bytes
    {
        return Ok(response.clone());
    }
    if base != session.revision() {
        return Err("Stale tick base".into());
    }
    let mut prepared = entry
        .staged
        .lock()
        .map_err(|_| "Tick candidate quarantined")?;
    if prepared.is_some() {
        if let Some((request, response)) = receipt.as_ref()
            && request == bytes
        {
            return Ok(response.clone());
        }
        return Err("Previous tick awaits disposition".into());
    }
    if let Some((_, held, _)) = entry
        .retained
        .lock()
        .map_err(|_| "Retained candidate quarantined")?
        .as_ref()
        && revision.sequence <= held.revision().sequence
    {
        return Err("Invalid alternate candidate revision".into());
    }
    let start = world_tick as f64 * 0.05 + offset;
    if start + 1e-9 < session.accepted().time_seconds {
        return Err("Tick transaction overlaps committed physics".into());
    }
    let mut slot = entry
        .continuation
        .lock()
        .map_err(|_| "Tick continuation quarantined")?;
    let remaining = || {
        deadline.map_or(u64::MAX, |end| {
            end.saturating_duration_since(std::time::Instant::now())
                .as_nanos() as u64
        })
    };
    if let Some((key, owner, _)) = slot.as_ref()
        && (key != bytes || *owner != session.revision())
    {
        return Err("Tick continuation belongs to different inputs or revision".into());
    }
    if remaining() == 0 {
        slot.take();
        w.u32(2);
        w.string("Tick deadline expired");
        return Ok(w.0);
    }
    let first_slice = slot.is_none();
    let clock = std::time::Instant::now();
    let mut continuation = if let Some((_, _, pending)) = slot.take() {
        pending
    } else {
        if let Some((previous_base, previous_candidate, _)) = *entry
            .decision
            .lock()
            .map_err(|_| "Tick decision quarantined")?
            && base == previous_base
            && revision.sequence <= previous_candidate.sequence
        {
            return Err("Expired candidate revision".into());
        }
        capture_tick(session, bytes, world_tick, revision.sequence, "switch");
        // A sub-window request includes the committed boundary state
        // and the real edits for the remainder of this world tick.
        if offset > 0.0 {
            capture_tick(session, bytes, world_tick, revision.sequence, "subwindow");
        }
        if revision.topology != session.revision().topology
            || revision.parameters != session.revision().parameters
        {
            capture_tick(session, bytes, world_tick, revision.sequence, "edit");
        }
        prepare_tick(
            session,
            revision,
            start,
            offset,
            seconds,
            edits,
            &entry.cancelled,
            deadline,
        )?
    };
    static TICK_LOG: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();
    let log = TICK_LOG.get_or_init(|| {
        let path = std::env::var_os("EM_NATIVE_TICK_LOG")?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map(Mutex::new)
            .map_err(|e| eprintln!("Opening native tick log: {e}"))
            .ok()
    });
    let result = if log.is_some() {
        em_core::solver::profile_advance(|| {
            continuation.poll_for(&entry.cancelled, remaining().max(1))
        })
    } else {
        continuation.poll_for(&entry.cancelled, remaining().max(1))
    };
    if first_slice && (clock.elapsed().as_millis() >= 10 || result.is_err()) {
        capture_tick(session, bytes, world_tick, revision.sequence, "slow");
    }
    if continuation.profile.slices == 100 {
        // The accepted session is still intact while its candidate is pending.
        capture_tick(session, bytes, world_tick, revision.sequence, "stalled");
    }
    if result.as_ref().map_or(true, |r| {
        r.as_ref()
            .is_some_and(|v| v.diagnostic.status == Status::Rejected)
    }) {
        capture_tick(session, bytes, world_tick, revision.sequence, "rejected");
    }
    if remaining() == 0 {
        w.u32(2);
        w.string("Tick deadline expired");
        return Ok(w.0);
    }
    let Some(result) = result.map_err(|d| d.reason)? else {
        *slot = Some((bytes.to_vec(), session.revision(), continuation));
        w.u32(0);
        return Ok(w.0);
    };
    if entry.cancelled.load(Ordering::Acquire) {
        w.u32(3);
        w.string("Tick cancelled");
        return Ok(w.0);
    }
    if let Some(log) = log {
        use std::io::Write;
        let record = format!(
            "tick={world_tick} revision={revision:?} profile={:?} work={:?} status={:?}\n",
            continuation.profile, result.work, result.diagnostic.status
        );
        if let Ok(mut file) = log.lock() {
            let _ = file.write_all(record.as_bytes());
        }
    }
    let candidate = continuation.into_candidate();
    if result.diagnostic.status == Status::Rejected
        || result.diagnostic.status != Status::Ready && candidate.pending_events().is_empty()
    {
        w.u32(if result.diagnostic.status == Status::Partial {
            3
        } else {
            2
        });
        w.string(&result.diagnostic.reason);
        return Ok(w.0);
    }
    if !candidate.pending_events().is_empty() {
        capture_tick(session, bytes, world_tick, revision.sequence, "protection");
    }
    w.u32(1);
    w.revision(result.revision);
    w.f64(result.end - start);
    write_work(&mut w, &result);
    write_observations(
        &mut w,
        candidate.observations(revision).map_err(|d| d.reason)?,
    );
    if w.0.len() + 16 > wire::MAX_BYTES {
        return Err("Tick observations exceed response limit".into());
    }
    *receipt = Some((bytes.to_vec(), w.0.clone()));
    *prepared = Some((base, candidate));
    Ok(w.0)
}

// replay_tick_file reads a little-endian u64 snapshot length, the accepted snapshot, then the request.
fn capture_tick(
    session: &CircuitSession,
    request: &[u8],
    world_tick: u64,
    sequence: u64,
    kind: &str,
) {
    use std::io::Write;
    static DIR: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    let Some(dir) = DIR.get_or_init(|| std::env::var_os("EM_TICK_CAPTURE_DIR").map(Into::into))
    else {
        return;
    };
    let id = session.revision().session.0;
    // The event file arms the switch trigger. Other triggers can also run without it.
    let event = match std::fs::read_to_string(dir.join("event")) {
        Ok(name) => {
            let name = name.trim();
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return;
            }
            name.to_owned()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && kind != "switch" => {
            "default".to_owned()
        }
        Err(_) => return,
    };
    let group = dir.join(format!("{event}-{:016x}-{:016x}-{kind}", id[0], id[1]));
    let path = group.join(format!("{world_tick}-{sequence}.tick"));
    let save = || -> std::io::Result<()> {
        // Creating the directory claims the first capture even while the writer is flushing it.
        match std::fs::create_dir(&group) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
            Err(e) => return Err(e),
        }
        let temporary = group.join("capture.partial");
        let mut file = std::fs::File::create_new(&temporary)?;
        let snapshot = session.snapshot();
        file.write_all(&(snapshot.len() as u64).to_le_bytes())?;
        file.write_all(&snapshot)?;
        file.write_all(request)?;
        file.flush()?;
        drop(file);
        std::fs::rename(temporary, &path)
    };
    if let Err(error) = save() {
        eprintln!("Tick capture {path:?}: {error}");
    }
}

pub(super) fn prepare_tick(
    session: &CircuitSession,
    revision: em_protocol::contract::Revision,
    start: f64,
    offset: f64,
    seconds: f64,
    edits: Vec<Command>,
    cancelled: &AtomicBool,
    deadline: Option<std::time::Instant>,
) -> Result<TickContinuation, String> {
    let mut candidate = session.tick_candidate(start).map_err(|d| d.reason)?;
    let update = edits
        .iter()
        .any(|edit| !matches!(edit, Command::SetInterval(_)));
    for mut edit in edits {
        if deadline.is_some_and(|end| std::time::Instant::now() >= end) {
            return Err("Tick deadline expired".into());
        }
        match &mut edit {
            Command::ApplyTopology { accepted_time, .. }
            | Command::SetParameters { accepted_time, .. } => *accepted_time = start,
            Command::SetInterval(input) => {
                input.start = start;
                input.end = start + seconds;
                for value in &mut input.inputs {
                    if let em_protocol::contract::IntervalValue::Audio {
                        start: audio_start, ..
                    } = &mut value.value
                    {
                        *audio_start = start - offset;
                    }
                }
            }
            _ => {}
        }
        session_command(edit, cancelled, &mut candidate)?;
    }
    let advance = em_protocol::contract::Advance {
        revision,
        accepted_start: start,
        requested_end: start + seconds,
        max_steps: i32::MAX as u32,
        budget_nanos: 10_000_000,
    };
    Ok(TickContinuation::with_update(candidate, advance, update))
}
