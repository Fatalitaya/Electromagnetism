use super::*;
use crate::model::element::Element;
use em_protocol::contract::{Id, ProtectionEvent};

pub(super) fn triggered(kernel: &TransientCircuit, state: &AcceptedState) -> Vec<usize> {
    // Structural candidates are already sorted by stable branch identity.
    // Ratings and relay state belong to the current transaction.
    kernel
        .layout
        .region
        .protection_branches
        .iter()
        .copied()
        .filter(|&i| kernel.protection_triggered(i, &state.operating_point.branches[i]))
        .collect()
}

impl CircuitSession {
    pub fn pending_events(&self) -> &[ProtectionEvent] {
        &self.pending_events
    }

    pub(super) fn register_events(&mut self, indices: &[usize]) -> Result<(), Diagnostic> {
        let next = self
            .next_event
            .checked_add(indices.len() as u64)
            .ok_or_else(|| rejected("Protection event identity exhausted"))?;
        let mut events = Vec::with_capacity(indices.len());
        for (offset, &i) in indices.iter().enumerate() {
            let branch = &self.kernel.branches[i];
            let state = &self.kernel.accepted.operating_point.branches[i];
            let (action, temperature) =
                if let Some(active) = branch.element.relay_transition(state.voltage) {
                    (if active { 2 } else { 1 }, 0.0)
                } else if let Some((model, row)) = branch.element.thermal_node() {
                    (0, model.ambient_kelvin + state.local_values[row])
                } else {
                    return Err(rejected("Invalid native event target"));
                };
            events.push(ProtectionEvent {
                action,
                id: Id([
                    self.revision.session.0[0] ^ self.revision.session.0[1],
                    self.next_event + offset as u64,
                ]),
                branch: branch.id,
                time: self.accepted().time_seconds,
                temperature_kelvin: temperature,
                stored_joules: state.stored_joules,
            });
        }
        self.next_event = next;
        self.pending_events = events;
        Ok(())
    }

    /// Commit the electrical transition for the event branches at the accepted boundary.
    pub fn acknowledge_events(
        &mut self,
        revision: Revision,
        accepted_time: f64,
        ids: Vec<Id>,
    ) -> Result<(), Diagnostic> {
        self.acknowledge_destruction(revision, accepted_time, ids, Vec::new())
    }

    /// A protection event can remove a whole assembly. Its remaining electrical and thermal energy
    /// is dissipated by destruction. Ordinary removal has a separate ledger.
    pub fn acknowledge_destruction(
        &mut self,
        revision: Revision,
        accepted_time: f64,
        ids: Vec<Id>,
        destroyed: Vec<Id>,
    ) -> Result<(), Diagnostic> {
        self.settle_protection(revision, accepted_time, ids, destroyed, true)
    }

    /// Settle disconnected branches atomically. Physical delivery receipts belong to the world.
    pub fn commit_protection(
        &mut self,
        revision: Revision,
        accepted_time: f64,
        ids: Vec<Id>,
        destroyed: Vec<Id>,
    ) -> Result<(), Diagnostic> {
        self.settle_protection(revision, accepted_time, ids, destroyed, false)
    }

    fn settle_protection(
        &mut self,
        revision: Revision,
        accepted_time: f64,
        ids: Vec<Id>,
        destroyed: Vec<Id>,
        include_damage_targets: bool,
    ) -> Result<(), Diagnostic> {
        if let Some((damage, rev, time, events, targets)) = &self.event_cached
            && *damage == include_damage_targets
            && *rev == revision
            && *time == accepted_time
            && *events == ids
            && *targets == destroyed
        {
            return Ok(());
        }
        if self.pending_events.is_empty()
            || !ids
                .iter()
                .copied()
                .eq(self.pending_events.iter().map(|e| e.id))
            || revision.session != self.revision.session
            || Some(revision.topology) != self.revision.topology.checked_add(1)
            || revision.parameters != self.revision.parameters
            || revision.sequence <= self.revision.sequence
            || accepted_time != self.accepted().time_seconds
        {
            return Err(rejected(
                "Protection acknowledgement identities, boundary or revision mismatch",
            ));
        }
        let mut removed = self
            .pending_events
            .iter()
            .filter(|e| include_damage_targets && e.action == 0)
            .map(|e| e.branch)
            .collect::<std::collections::HashSet<_>>();
        let mut explicit = std::collections::HashSet::new();
        for id in &destroyed {
            if !explicit.insert(*id) || !self.kernel.layout.branch_indices.contains_key(id) {
                return Err(rejected("Duplicate or unknown destroyed physical branch"));
            }
            removed.insert(*id);
        }
        let mut branches = self.kernel.branches.as_ref().clone();
        for event in &self.pending_events {
            if event.action != 0 {
                let &index = self
                    .kernel
                    .layout
                    .branch_indices
                    .get(&event.branch)
                    .ok_or_else(|| rejected("Missing relay event target"))?;
                let Element::Relay { ref mut active, .. } = branches[index].element else {
                    return Err(rejected("Invalid relay event model"));
                };
                *active = event.action == 2;
            }
        }
        branches.retain(|b| !removed.contains(&b.id));
        let candidate = self.kernel.with_protection(branches)?;
        self.kernel = candidate;
        self.revision = revision;
        self.pending_events.clear();
        self.cached = None;
        self.localization = None;
        self.trial = Default::default();
        self.parameter_cached = None;
        self.topology_cached = None;
        self.subscription_cached = None;
        self.event_cached = Some((
            include_damage_targets,
            revision,
            accepted_time,
            ids,
            destroyed,
        ));
        self.reset_step_after_edit();
        Ok(())
    }
}
