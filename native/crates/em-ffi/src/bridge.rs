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
    contract::{Id, Status},
    wire::{self, Command, Reader, Writer},
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

// Allow three 128-domain dimensions and one additional set of staging
// handles while a world is being restored.
const MAX_LIVE_SESSIONS: usize = 512;

struct Entry {
    identity: Id,
    session: Mutex<CircuitSession>,
    continuation: Mutex<Option<(Vec<u8>, em_protocol::contract::Revision, TickContinuation)>>,
    staged: Mutex<Option<(em_protocol::contract::Revision, CircuitSession)>>,
    retained: Mutex<
        Option<(
            em_protocol::contract::Revision,
            CircuitSession,
            Option<(Vec<u8>, Vec<u8>)>,
        )>,
    >,
    decision: Mutex<
        Option<(
            em_protocol::contract::Revision,
            em_protocol::contract::Revision,
            bool,
        )>,
    >,
    tick_receipt: Mutex<Option<(Vec<u8>, Vec<u8>)>>,
    cancelled: AtomicBool,
    closed: AtomicBool,
}
#[derive(Default)]
struct Registry {
    next: u64,
    entries: HashMap<u64, Arc<Entry>>,
}
static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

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
        Command::Repartition(request) => {
            // Release the registry lock before waiting for the session to avoid reversing
            // destruction's lock order.
            let registered = registry().lock().map_err(|_| "Registry quarantined")?;
            let mut sources = request.sources.clone();
            sources.sort_by_key(|(handle, _)| *handle);
            if sources.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                return Err("Duplicate repartition source".into());
            }
            let entries = sources
                .iter()
                .map(|(handle, _)| {
                    registered
                        .entries
                        .get(handle)
                        .cloned()
                        .ok_or("Unknown repartition source")
                })
                .collect::<Result<Vec<_>, _>>()?;
            drop(registered);
            let guards = entries
                .iter()
                .map(|e| e.session.lock().map_err(|_| "Session quarantined"))
                .collect::<Result<Vec<_>, _>>()?;
            for entry in &entries {
                if entry
                    .staged
                    .lock()
                    .map_err(|_| "Tick candidate quarantined")?
                    .is_some()
                    || entry
                        .retained
                        .lock()
                        .map_err(|_| "Retained candidate quarantined")?
                        .is_some()
                    || entry
                        .continuation
                        .lock()
                        .map_err(|_| "Tick continuation quarantined")?
                        .is_some()
                {
                    return Err("Repartition requires resolved source ticks".into());
                }
            }
            let mut registry = registry().lock().map_err(|_| "Registry quarantined")?;
            for ((handle, _), entry) in sources.iter().zip(&entries) {
                if entry.closed.load(Ordering::Acquire)
                    || entry.cancelled.load(Ordering::Acquire)
                    || !registry
                        .entries
                        .get(handle)
                        .is_some_and(|current| Arc::ptr_eq(current, entry))
                {
                    return Err("Repartition source changed ownership".into());
                }
            }
            if registry.entries.len() - sources.len() + request.targets.len() > MAX_LIVE_SESSIONS {
                return Err("Live session limit exceeded".into());
            }
            for (revision, _) in &request.targets {
                if registry
                    .entries
                    .values()
                    .any(|entry| entry.identity == revision.session)
                {
                    return Err("Destination identity already owned".into());
                }
            }
            let inputs = guards
                .iter()
                .zip(&sources)
                .map(|(session, (_, revision))| (&**session, *revision))
                .collect::<Vec<_>>();
            let clock = inputs
                .iter()
                .map(|(session, _)| session.accepted().time_seconds)
                .fold(0.0, f64::max);
            let candidates = CircuitSession::repartition(&inputs, &request.targets, clock)
                .map_err(|d| d.reason)?;
            let last = registry
                .next
                .checked_add(candidates.len() as u64)
                .ok_or("Handle space exhausted")?;
            let first = registry.next + 1;
            for (handle, _) in &sources {
                registry.entries.remove(handle);
            }
            for entry in &entries {
                entry.closed.store(true, Ordering::Release);
            }
            w.u32(candidates.len() as u32);
            for (index, session) in candidates.into_iter().enumerate() {
                let handle = first + index as u64;
                let identity = session.revision().session;
                registry.entries.insert(
                    handle,
                    Arc::new(Entry {
                        identity,
                        session: Mutex::new(session),
                        continuation: Mutex::default(),
                        staged: Mutex::default(),
                        retained: Mutex::default(),
                        decision: Mutex::default(),
                        tick_receipt: Mutex::default(),
                        cancelled: AtomicBool::new(false),
                        closed: AtomicBool::new(false),
                    }),
                );
                w.u64(handle);
            }
            registry.next = last;
        }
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
        }
        Command::Info => {
            w.u64(1);
        }
        Command::Create {
            revision,
            max_step,
            accuracy,
            explicit_initial,
            branches,
        } => {
            let mut initial = InitialConditions::new();
            let mut inputs = Vec::with_capacity(branches.len());
            for b in branches {
                let mut parameters = vec![b.parameter];
                parameters.extend(b.auxiliary);
                let element =
                    Element::from_parameters(b.model, &parameters).map_err(|d| d.reason)?;
                if explicit_initial {
                    if matches!(element, Element::Regulator(_)) {
                        initial.insert(b.id, InitialStorage::DetectorVoltageSquared(b.initial));
                    } else if element.thermal_node().is_some() {
                        initial.insert(b.id, InitialStorage::TemperatureKelvin(b.initial));
                    } else if matches!(element, Element::Windings(_)) {
                        initial.insert(
                            b.id,
                            InitialStorage::WindingFluxes {
                                primary: b.initial,
                                secondary: b.initial_extra,
                            },
                        );
                    } else if element.control_capacitances().is_some() {
                        initial.insert(
                            b.id,
                            InitialStorage::PortCharges {
                                control_return: b.initial,
                                control_output: b.initial_extra,
                            },
                        );
                    } else if element.capacitance().is_some() {
                        initial.insert(b.id, InitialStorage::ChargeCoulombs(b.initial));
                    } else if matches!(element, Element::Inductor { .. }) {
                        initial.insert(b.id, InitialStorage::FluxWebers(b.initial));
                    } else if b.initial != 0.0 {
                        return Err("Unexpected storage on stateless branch".into());
                    }
                }
                inputs.push(DcBranch {
                    additional_ports: b.additional_ports,
                    id: b.id,
                    positive: b.positive,
                    negative: b.negative,
                    element,
                });
            }
            let kernel = TransientCircuit::new(inputs, explicit_initial.then_some(&initial))
                .map_err(|d| d.reason)?;
            let session = match accuracy {
                Some(
                    [
                        relative,
                        voltage,
                        current,
                        charge,
                        flux,
                        energy,
                        minimum_step,
                    ],
                ) => CircuitSession::new_adaptive(
                    revision,
                    kernel,
                    max_step,
                    Accuracy {
                        relative,
                        voltage,
                        current,
                        charge,
                        flux,
                        energy,
                        minimum_step,
                    },
                ),
                None => CircuitSession::new(revision, kernel, max_step),
            }
            .map_err(|d| d.reason)?;
            let mut registry = registry().lock().map_err(|_| "Registry quarantined")?;
            if registry.entries.len() >= MAX_LIVE_SESSIONS {
                return Err("Live session limit exceeded".into());
            }
            if registry
                .entries
                .values()
                .any(|entry| entry.identity == revision.session)
            {
                return Err("Session identity already has an active owner".into());
            }
            let handle = registry
                .next
                .checked_add(1)
                .ok_or("Handle space exhausted")?;
            registry.next = handle;
            registry.entries.insert(
                handle,
                Arc::new(Entry {
                    identity: revision.session,
                    session: Mutex::new(session),
                    continuation: Mutex::default(),
                    staged: Mutex::default(),
                    retained: Mutex::default(),
                    decision: Mutex::default(),
                    tick_receipt: Mutex::default(),
                    cancelled: AtomicBool::new(false),
                    closed: AtomicBool::new(false),
                }),
            );
            w.u64(handle);
        }
        command => {
            let entry = registry()
                .lock()
                .map_err(|_| "Registry quarantined")?
                .entries
                .get(&request.handle)
                .cloned()
                .ok_or("Unknown or expired handle")?;
            if entry.closed.load(Ordering::Acquire) {
                return Err("Closed session".into());
            }
            match command {
                Command::Cancel => {
                    entry.cancelled.store(true, Ordering::Release);
                }
                Command::Destroy => {
                    if entry
                        .closed
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_err()
                    {
                        return Err("Closed session".into());
                    }
                    entry.cancelled.store(true, Ordering::Release);
                    // Wait for in-flight operations before removing ownership, even when the
                    // session lock is poisoned.
                    let _guard = entry.session.lock().unwrap_or_else(|e| e.into_inner());
                    registry()
                        .lock()
                        .map_err(|_| "Registry quarantined")?
                        .entries
                        .remove(&request.handle);
                }
                Command::SetInterval(_)
                | Command::Read
                | Command::ExchangeEnergy { .. }
                | Command::ReadObservations(_)
                | Command::SubscribeWaveforms(_)
                | Command::RetainTick { .. }
                | Command::ResolveTick { .. }
                | Command::Tick { .. }
                | Command::Advance(_)
                | Command::AcknowledgeEvents { .. }
                | Command::Snapshot
                | Command::Restore(_)
                | Command::AnalyzeAc { .. }
                | Command::SetParameters { .. }
                | Command::ApplyTopology { .. } => {
                    let mut session = entry
                        .session
                        .lock()
                        .map_err(|_| "Session quarantined after panic")?;
                    if entry.closed.load(Ordering::Acquire) {
                        return Err("Closed session".into());
                    }
                    if let Command::RetainTick {
                        base,
                        candidate,
                        restore,
                    } = command
                    {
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
                                return Ok(w.0);
                            }
                            if !parked || staged.is_some() {
                                return Err("Cannot restore retained candidate".into());
                            }
                            let (b, s, r) = retained.take().unwrap();
                            *staged = Some((b, s));
                            *receipt = r;
                        } else {
                            if parked && staged.is_none() {
                                return Ok(w.0);
                            }
                            if !active || retained.is_some() {
                                return Err("Cannot retain staged candidate".into());
                            }
                            let (b, s) = staged.take().unwrap();
                            *retained = Some((b, s, receipt.take()));
                        }
                        return Ok(w.0);
                    }
                    if let Command::ResolveTick {
                        base,
                        candidate,
                        accept,
                    } = command
                    {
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
                                Ok(w.0)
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
                                return Ok(w.0);
                            }
                        }
                        if !accept && slot.is_none() && session.revision() == base {
                            let mut pending = entry
                                .continuation
                                .lock()
                                .map_err(|_| "Tick continuation quarantined")?;
                            if let Some((key, r, _)) = pending.as_ref() {
                                if *r != base
                                    || !matches!(wire::decode(key)?.command,Command::Tick {revision,base:Some(b),..}
                                    if revision==candidate && b==base)
                                {
                                    return Err("Stale abort request".into());
                                }
                                pending.take();
                            } else {
                                return Err("No matching candidate to discard".into());
                            }
                            *decision = Some((base, candidate, false));
                            return Ok(w.0);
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
                        return Ok(w.0);
                    }
                    if let Command::Tick {
                        staged,
                        base,
                        revision,
                        world_tick,
                        offset,
                        seconds,
                        edits,
                    } = command
                    {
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
                        if base.is_some_and(|r| r != session.revision()) {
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
                            && (!staged || revision.sequence <= held.revision().sequence)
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
                            return Err(
                                "Tick continuation belongs to different inputs or revision".into(),
                            );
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
                                && base == Some(previous_base)
                                && revision.sequence <= previous_candidate.sequence
                            {
                                return Err("Expired candidate revision".into());
                            }
                            capture_tick(&session, bytes, world_tick, revision.sequence, "switch");
                            // A sub-window request includes the committed boundary state
                            // and the real edits for the remainder of this world tick.
                            if offset > 0.0 {
                                capture_tick(
                                    &session,
                                    bytes,
                                    world_tick,
                                    revision.sequence,
                                    "subwindow",
                                );
                            }
                            if revision.topology != session.revision().topology
                                || revision.parameters != session.revision().parameters
                            {
                                capture_tick(
                                    &session,
                                    bytes,
                                    world_tick,
                                    revision.sequence,
                                    "edit",
                                );
                            }
                            prepare_tick(
                                &session,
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
                            capture_tick(&session, bytes, world_tick, revision.sequence, "slow");
                        }
                        if continuation.profile.slices == 100 {
                            // The accepted session is still intact while its candidate is pending.
                            capture_tick(&session, bytes, world_tick, revision.sequence, "stalled");
                        }
                        if result.as_ref().map_or(true, |r| {
                            r.as_ref()
                                .is_some_and(|v| v.diagnostic.status == Status::Rejected)
                        }) {
                            capture_tick(
                                &session,
                                bytes,
                                world_tick,
                                revision.sequence,
                                "rejected",
                            );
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
                            || result.diagnostic.status != Status::Ready
                                && candidate.pending_events().is_empty()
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
                            capture_tick(
                                &session,
                                bytes,
                                world_tick,
                                revision.sequence,
                                "protection",
                            );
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
                        if staged {
                            *prepared = Some((session.revision(), candidate));
                        } else {
                            *session = candidate;
                        }
                        return Ok(w.0);
                    }
                    if !matches!(
                        &command,
                        Command::Snapshot
                            | Command::Read
                            | Command::ReadObservations(_)
                            | Command::AnalyzeAc { .. }
                    ) {
                        if entry
                            .staged
                            .lock()
                            .map_err(|_| "Tick candidate quarantined")?
                            .is_some()
                            || entry
                                .retained
                                .lock()
                                .map_err(|_| "Retained candidate quarantined")?
                                .is_some()
                        {
                            return Err("Mutation requires a resolved tick".into());
                        }
                        entry
                            .continuation
                            .lock()
                            .map_err(|_| "Tick continuation quarantined")?
                            .take();
                    }
                    return session_command(command, &entry.cancelled, &mut session);
                }
                _ => unreachable!("handled creation/info"),
            }
        }
    }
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

fn prepare_tick(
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

/// Reconstruct the same candidate and ordered edits as the JNI tick dispatcher.
pub fn replay_tick(snapshot: &[u8], request: &[u8]) -> Result<TickContinuation, String> {
    replay_tick_refined(snapshot, request, 0)
}

pub fn replay_tick_refined(
    snapshot: &[u8],
    request: &[u8],
    level: u32,
) -> Result<TickContinuation, String> {
    let (session, mut removed) =
        CircuitSession::decode_replay(snapshot, level).map_err(|d| d.reason)?;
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
    if base.is_some_and(|r| r != session.revision()) {
        return Err("Replay base mismatch".into());
    }
    let mut edits = edits;
    let mut insulation: std::collections::HashSet<_> = session
        .branches()
        .iter()
        .filter(|b| matches!(b.element, Element::Insulation(_)))
        .map(|b| b.id)
        .collect();
    for edit in &mut edits {
        if let Command::ApplyTopology { branches, .. } = edit {
            let junctions: std::collections::HashSet<_> = branches
                .iter()
                .filter(|b| b.model == 30)
                .map(|b| (b.positive, b.negative))
                .collect();
            removed.clear();
            branches.retain(|b| {
                let legacy = b.model == 3
                    && b.parameter == 1e-11
                    && b.positive.device == b.negative.device
                    && junctions.contains(&(b.positive, b.negative));
                if legacy {
                    removed.insert(b.id);
                }
                !legacy
            });
            let storage: std::collections::HashSet<_> = branches
                .iter()
                .filter(|b| matches!(b.model, 3 | 4))
                .map(|b| (b.positive, b.negative))
                .collect();
            insulation.clear();
            for b in branches {
                if b.model == 38 {
                    insulation.insert(b.id);
                } else if matches!(b.model, 12 | 13)
                    && b.positive.device == b.negative.device
                    && storage.contains(&(b.positive, b.negative))
                {
                    let mut p = vec![b.parameter];
                    p.extend_from_slice(&b.auxiliary);
                    if let Some(model) = Element::from_parameters(b.model, &p)
                        .map_err(|d| d.reason)?
                        .legacy_insulation()
                    {
                        let (tag, params) = model.parameters();
                        b.model = tag;
                        b.parameter = params[0];
                        b.auxiliary = params[1..].to_vec();
                        insulation.insert(b.id);
                    }
                }
            }
        } else if let Command::SetParameters { changes, .. } = edit {
            for (id, tag, p) in changes.iter_mut() {
                if insulation.contains(id)
                    && let Some(model) = Element::from_parameters(*tag, p)
                        .map_err(|d| d.reason)?
                        .legacy_insulation()
                {
                    (*tag, *p) = model.parameters();
                }
            }
            changes.retain(|(id, tag, p)| {
                !(*tag == 3 && p.as_slice() == [1e-11] && removed.contains(id))
            });
        }
    }
    prepare_tick(
        &session,
        revision,
        world_tick as f64 * 0.05 + offset,
        offset,
        seconds,
        edits,
        &AtomicBool::new(false),
        None,
    )
}

fn session_command(
    command: Command,
    cancelled_flag: &AtomicBool,
    session: &mut CircuitSession,
) -> Result<Vec<u8>, String> {
    let mut w = Writer::default();
    if let Command::SetInterval(input) = command {
        if cancelled_flag.load(Ordering::Acquire) {
            return Err("Cancelled session".into());
        }
        session.set_interval(input).map_err(|d| d.reason)?;
        return Ok(w.0);
    }
    if let Command::ExchangeEnergy {
        revision,
        branch,
        delta,
        maximum,
        commit,
    } = command
    {
        if cancelled_flag.load(Ordering::Acquire) {
            return Err("Cancelled session".into());
        }
        w.u32(u32::from(
            session
                .exchange_energy(
                    revision,
                    session.accepted().time_seconds,
                    branch,
                    delta,
                    maximum,
                    commit,
                )
                .map_err(|d| d.reason)?,
        ));
        return Ok(w.0);
    } else if let Command::AcknowledgeEvents {
        accepted_time,
        revision,
        ids,
        destroyed,
    } = command
    {
        let time = session.accepted().time_seconds;
        if let Some(boundary) = accepted_time {
            session.commit_protection(revision, boundary, ids, destroyed)
        } else {
            session.acknowledge_destruction(revision, time, ids, destroyed)
        }
        .map_err(|d| d.reason)?;
        return Ok(w.0);
    }
    if let Command::ReadObservations(revision) = command {
        let observations = session.observations(revision).map_err(|d| d.reason)?;
        write_accepted(&mut w, &observations.accepted);
        write_observations(&mut w, observations);
        return Ok(w.0);
    }
    if let Command::SubscribeWaveforms(subscription) = command {
        if cancelled_flag.load(Ordering::Acquire) {
            return Err("Cancelled session cannot change subscriptions".into());
        }
        session
            .subscribe_waveforms(subscription)
            .map_err(|d| d.reason)?;
        return Ok(w.0);
    }
    if let Command::ApplyTopology {
        revision,
        accepted_time,
        branches,
        export_removed_energy,
        parameter_edit,
    } = command
    {
        if cancelled_flag.load(Ordering::Acquire) {
            return Err("Cancelled session cannot accept topology edits".into());
        }
        let branches = branches
            .into_iter()
            .map(|b| {
                let mut parameters = vec![b.parameter];
                parameters.extend(b.auxiliary);
                Element::from_parameters(b.model, &parameters).map(|element| DcBranch {
                    additional_ports: b.additional_ports,
                    id: b.id,
                    positive: b.positive,
                    negative: b.negative,
                    element,
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|d| d.reason)?;
        if parameter_edit {
            session.apply_boundary(revision, accepted_time, branches, export_removed_energy)
        } else {
            session.apply_topology_with_disposition(
                revision,
                accepted_time,
                branches,
                export_removed_energy,
            )
        }
        .map_err(|d| d.reason)?;
        return Ok(w.0);
    }
    if let Command::SetParameters {
        revision,
        accepted_time,
        changes,
    } = command
    {
        if cancelled_flag.load(Ordering::Acquire) {
            return Err("Cancelled session cannot accept parameter edits".into());
        }
        let changes = changes
            .into_iter()
            .map(|(id, model, parameters)| {
                Element::from_parameters(model, &parameters).map(|element| (id, element))
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|d| d.reason)?;
        session
            .set_parameters(revision, accepted_time, changes)
            .map_err(|d| d.reason)?;
        return Ok(w.0);
    }
    if let Command::AnalyzeAc { hertz, excitations } = command {
        let sources: Vec<_> = excitations
            .into_iter()
            .map(|(id, [real, imaginary])| (id, em_core::solver::ac::Phasor { real, imaginary }))
            .collect();
        let result = session.analyze_ac(hertz, &sources).map_err(|d| d.reason)?;
        w.f64(result.hertz);
        w.u32(result.branches.len() as u32);
        for branch in result.branches {
            w.id(branch.id);
            for value in [
                branch.voltage.real,
                branch.voltage.imaginary,
                branch.current.real,
                branch.current.imaginary,
            ] {
                w.f64(value);
            }
        }
        return Ok(w.0);
    }
    if matches!(command, Command::Snapshot) {
        let snapshot = session.snapshot();
        w.u32((snapshot.len() + 8) as u32);
        w.u32(u32::from(cancelled_flag.load(Ordering::Acquire)));
        w.u32(snapshot.len() as u32);
        w.0.extend(snapshot);
        return Ok(w.0);
    }
    if let Command::Restore(bytes) = command {
        let mut reader = Reader::new(&bytes)?;
        let cancelled = match reader.u32()? {
            0 => false,
            1 => true,
            _ => return Err("Invalid snapshot cancellation flag".into()),
        };
        let snapshot = reader.blob()?;
        reader.finish()?;
        let runtime_step_limit = session.adaptive_step_limit();
        session.restore(&snapshot).map_err(|d| d.reason)?;
        session.retain_adaptive_step_limit(runtime_step_limit);
        // Preserve concurrent cancellation across snapshot restoration.
        cancelled_flag.fetch_or(cancelled, Ordering::AcqRel);
        return Ok(w.0);
    }
    if let Command::Advance(advance) = command {
        let result = session
            .advance(advance, cancelled_flag)
            .map_err(|d| d.reason)?;
        write_accepted(&mut w, &result);
    }
    write_state(&mut w, session.accepted());
    Ok(w.0)
}

fn write_observations(w: &mut Writer, observations: em_protocol::contract::Observations) {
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

fn write_accepted(w: &mut Writer, result: &em_protocol::contract::Accepted) {
    w.revision(result.revision);
    w.f64(result.start);
    w.f64(result.end);
    w.f64(result.requested_end);
    write_work(w, result);
}

fn write_work(w: &mut Writer, result: &em_protocol::contract::Accepted) {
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

fn write_state(w: &mut Writer, state: &AcceptedState) {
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
