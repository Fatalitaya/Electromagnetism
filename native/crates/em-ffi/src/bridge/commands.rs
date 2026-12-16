use super::*;

pub(super) fn session_command(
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
