package com.electromagnetism.simulation;

import java.util.*;
import com.electromagnetism.simulation.SimulationCoordinator.DeliverySink;
import com.electromagnetism.simulation.SimulationCoordinator.Frame;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Owner-thread receipts for a single accepted boundary, retained until native acknowledgement. */
final class WorldEffectDelivery {
    private List<EffectReceipt> acknowledgements = List.of();
    private List<UUID> destroyedBranches = List.of();
    private Set<DeviceId> destroyedDevices = Set.of();
    private boolean applying;
    private Frame postEffectFrame;
    private Observations awaitingEffects;

    Observations awaitingEffects() { return awaitingEffects; }
    Frame takeUpdatedFrame() {
        var updated = postEffectFrame;
        postEffectFrame = null;
        return updated;
    }

    void accept(Observations observations) {
        if (phase() != Phase.IDLE) throw new IllegalStateException("Outstanding world effects");
        awaitingEffects = Objects.requireNonNull(observations);
    }

    private static Frame withoutDestroyed(SimulationCoordinator.Frame frame,Set<DeviceId> devices,Set<UUID> branches) {
        return new SimulationCoordinator.Frame(frame.devices().stream().filter(d->!devices.contains(d.id())).toList(),
                frame.branches().stream().filter(b->!branches.contains(b.id()) && !devices.contains(b.positive().device())
                        && !devices.contains(b.negative().device()) && b.additionalPorts().stream().noneMatch(p->devices.contains(p.device()))).toList(),
                frame.blockers(),frame.removalDisposition(),frame.waveforms().stream().filter(c->!devices.contains(c.positive().device())
                        && !devices.contains(c.negative().device())).toList(),frame.recipients());
    }


    enum Phase { IDLE, APPLYING, AWAITING_WORLD, AWAITING_NATIVE }

    Phase phase() {
        if (applying) return Phase.APPLYING;
        if (awaitingEffects != null) return Phase.AWAITING_WORLD;
        return pending() ? Phase.AWAITING_NATIVE : Phase.IDLE;
    }

    boolean applying() { return applying; }
    boolean pending() { return !acknowledgements.isEmpty(); }

    List<UUID> pendingEvents() {
        if (awaitingEffects != null) return awaitingEffects.events().stream().map(ProtectionEvent::id).toList();
        return acknowledgements.stream().map(EffectReceipt::event).toList();
    }

    void restore(AcceptedWorldBoundary boundary) {
        awaitingEffects = boundary.awaitingEffects();
        acknowledgements = boundary.acknowledgements();
        destroyedBranches = boundary.destroyedBranches();
    }

    AcceptedWorldBoundary boundary(Frame installed) {
        // A failed world callback may have reported removals before returning its receipt.
        // Recompute those removals from the installed frame on retry.
        return new AcceptedWorldBoundary(installed, awaitingEffects, acknowledgements,
                pending() ? destroyedBranches : List.of());
    }

    private void destroyed(List<UUID> branches, Frame live, Frame installed) {
        if (!applying) throw new IllegalStateException("Destruction must belong to the active event boundary");
        destroyedBranches = List.copyOf(branches);
        postEffectFrame = live;
        var remaining = new HashSet<DeviceId>();
        for (var device : live.devices()) remaining.add(device.id());
        var removed = new HashSet<DeviceId>();
        for (var device : installed.devices()) if (!remaining.contains(device.id())) removed.add(device.id());
        destroyedDevices = removed;
    }

    List<EffectReceipt> apply(Frame installed, Frame live, DeliverySink sink) {
        var result = Objects.requireNonNull(awaitingEffects);
        postEffectFrame = null;
        destroyedBranches = List.of();
        destroyedDevices = Set.of();
        applying = true;
        try {
            var receipt = sink.apply(installed, live, result, (branches, updated) -> destroyed(branches, updated, installed));
            if (!result.accepted().revision().equals(receipt.revision())
                    || receipt.acceptedTime() != result.accepted().end())
                throw new IllegalStateException("World receipt belongs to a different accepted boundary");
            return receipt.effects();
        } finally {
            applying = false;
        }
    }

    Frame settle(Frame installed, List<EffectReceipt> confirmed) {
        var expected = awaitingEffects.events().stream().map(ProtectionEvent::id).toList();
        if (!confirmed.isEmpty() && !confirmed.stream().map(EffectReceipt::event).toList().equals(expected)) {
            throw new SimulationFailure(Status.REJECTED, "World confirmed an incomplete event boundary");
        }
        if (!expected.isEmpty() && confirmed.isEmpty()) return installed;
        if (!confirmed.isEmpty() && (!destroyedBranches.isEmpty() || !destroyedDevices.isEmpty())) {
            var removed = new HashSet<>(destroyedBranches);
            installed = withoutDestroyed(installed, destroyedDevices, removed);
        }
        acknowledgements = confirmed;
        awaitingEffects = null;
        return installed;
    }

    Revision acknowledge(SimulationBackend backend, Revision revision) {
        var next = new Revision(revision.session(), Math.incrementExact(revision.topology()),
                revision.parameters(), Math.incrementExact(revision.sequence()));
        backend.commitProtection(next, pendingEvents(), destroyedBranches);
        acknowledgements = List.of();
        destroyedBranches = List.of();
        destroyedDevices = Set.of();
        return next;
    }
}
