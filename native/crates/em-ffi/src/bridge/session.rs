use super::*;

pub(super) fn create_session(
    revision: Revision,
    max_step: f64,
    accuracy: Option<[f64; 7]>,
    explicit_initial: bool,
    branches: Vec<wire::BranchInput>,
) -> Result<Vec<u8>, String> {
    let mut w = Writer::default();
    let mut initial = InitialConditions::new();
    let mut inputs = Vec::with_capacity(branches.len());
    for b in branches {
        let mut parameters = vec![b.parameter];
        parameters.extend(b.auxiliary);
        let element = Element::from_parameters(b.model, &parameters).map_err(|d| d.reason)?;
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
    registry
        .entries
        .insert(handle, Arc::new(Entry::new(session, None)));
    w.u64(handle);
    Ok(w.0)
}

pub(super) fn dispatch_session(
    handle: u64,
    command: Command,
    bytes: &[u8],
    deadline: Option<std::time::Instant>,
) -> Result<Vec<u8>, String> {
    let entry = {
        let mut registry = registry().lock().map_err(|_| "Registry quarantined")?;
        let entry = registry
            .entries
            .get(&handle)
            .cloned()
            .ok_or("Unknown or expired handle")?;
        if !matches!(command, Command::Prepare(_)) {
            registry.forget_repartition(&entry);
        }
        entry
    };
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
                .remove(&handle);
        }
        Command::Prepare(_)
        | Command::SetInterval(_)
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
            match command {
                Command::RetainTick {
                    base,
                    candidate,
                    restore,
                } => return retain_tick(&entry, &session, base, candidate, restore),
                Command::ResolveTick {
                    base,
                    candidate,
                    accept,
                } => return resolve_tick(&entry, &mut session, base, candidate, accept),
                tick @ Command::Tick { .. } => {
                    return run_tick(&entry, &session, tick, bytes, deadline);
                }
                _ => {}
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
                let mut continuation = entry
                    .continuation
                    .lock()
                    .map_err(|_| "Tick continuation quarantined")?;
                if let Command::Prepare(revision) = command {
                    if continuation.is_some() || entry.cancelled.load(Ordering::Acquire) {
                        return Err("Preparation requires an idle session".into());
                    }
                    // Keep the session guard outside the unwind boundary. Preparation
                    // only publishes complete, immutable plans and can be retried lazily.
                    drop(continuation);
                    let report = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        session.prepare(revision)
                    }))
                    .map_err(|_| "Native preparation failed")?
                    .map_err(|d| d.reason)?;
                    let mut w = Writer::default();
                    w.u32(report.islands as u32);
                    w.u32(report.newton_plans as u32);
                    w.u32(report.linear_plans as u32);
                    w.u32(report.reused as u32);
                    w.u64(report.elapsed_us);
                    return Ok(w.0);
                }
                continuation.take();
            }
            return session_command(command, &entry.cancelled, &mut session);
        }
        _ => unreachable!("handled creation/info"),
    }
    Ok(Vec::new())
}
