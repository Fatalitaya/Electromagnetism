use super::*;

pub(super) fn repartition(
    request: em_protocol::contract::Repartition,
    bytes: &[u8],
) -> Result<Vec<u8>, String> {
    let mut w = Writer::default();
    // Release the registry lock before waiting for the session to avoid reversing
    // destruction's lock order.
    let registered = registry().lock().map_err(|_| "Registry quarantined")?;
    let mut sources = request.sources;
    let key = sources.first().ok_or("Empty repartition")?.0;
    if let Some(receipt) = registered.repartitions.get(&key) {
        return receipt.replay(bytes);
    }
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
    // Rebuild under the source locks only. Independent sessions must remain accessible.
    let inputs = guards
        .iter()
        .zip(&sources)
        .map(|(session, (_, revision))| (&**session, *revision))
        .collect::<Vec<_>>();
    let clock = inputs
        .iter()
        .map(|(session, _)| session.accepted().time_seconds)
        .fold(0.0, f64::max);
    let candidates =
        CircuitSession::repartition(&inputs, &request.targets, clock).map_err(|d| d.reason)?;

    // Publish after rechecking ownership and capacity under the registry lock.
    let mut registry = registry().lock().map_err(|_| "Registry quarantined")?;
    if let Some(receipt) = registry.repartitions.get(&key) {
        return receipt.replay(bytes);
    }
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
    let last = registry
        .next
        .checked_add(candidates.len() as u64)
        .ok_or("Handle space exhausted")?;
    let first = registry.next + 1;
    for (handle, _) in &sources {
        registry.entries.remove(handle);
    }
    for entry in &entries {
        registry.forget_repartition(entry);
        entry.closed.store(true, Ordering::Release);
    }
    w.u32(candidates.len() as u32);
    for (index, session) in candidates.into_iter().enumerate() {
        let handle = first + index as u64;
        registry
            .entries
            .insert(handle, Arc::new(Entry::new(session, Some(key))));
        w.u64(handle);
    }
    registry.next = last;
    registry.repartitions.insert(
        key,
        RepartitionReceipt {
            request: bytes.to_vec(),
            response: w.0.clone(),
        },
    );
    Ok(w.0)
}
