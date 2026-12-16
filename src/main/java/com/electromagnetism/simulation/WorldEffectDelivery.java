package com.electromagnetism.simulation;

import java.util.*;
import com.electromagnetism.simulation.WorldInputHistory.PauseKind;
import java.util.function.BiConsumer;
import java.util.function.Function;
import com.electromagnetism.simulation.SimulationCoordinator.DeliverySink;
import com.electromagnetism.simulation.SimulationCoordinator.Frame;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Owner-thread receipts for a single accepted boundary, retained until native acknowledgement. */
final class WorldEffectDelivery {
    private List<EffectReceipt> acknowledgements = List.of();
    private List<UUID> destroyedBranches = List.of();
    private Set<DeviceId> destroyedDevices = Set.of();
    private boolean applying;
    Frame postEffectFrame;

    enum Phase { IDLE, APPLYING, AWAITING_WORLD, AWAITING_NATIVE }

    Phase phase(WorldInputHistory history) {
        if (applying) return Phase.APPLYING;
        if (history.awaitingEffects != null) return Phase.AWAITING_WORLD;
        return pending() ? Phase.AWAITING_NATIVE : Phase.IDLE;
    }

    boolean applying() { return applying; }
    boolean pending() { return !acknowledgements.isEmpty(); }

    List<UUID> pendingEvents() {
        return acknowledgements.stream().map(EffectReceipt::event).toList();
    }

    void restore(AcceptedWorldBoundary boundary) {
        acknowledgements = boundary.acknowledgements();
        destroyedBranches = boundary.destroyedBranches();
    }

    AcceptedWorldBoundary boundary(Frame installed, Observations awaitingEffects) {
        return new AcceptedWorldBoundary(installed, awaitingEffects, acknowledgements, destroyedBranches);
    }

    void destroyed(List<UUID> branches) {
        if (!applying) throw new IllegalStateException("Destruction must belong to the active event boundary");
        destroyedBranches = List.copyOf(branches);
    }

    void destroyed(List<UUID> branches, Frame live, Frame installed, boolean liveTick) {
        destroyed(branches);
        if (liveTick) postEffectFrame = live;
        var remaining = new HashSet<DeviceId>();
        for (var device : live.devices()) remaining.add(device.id());
        var removed = new HashSet<DeviceId>();
        for (var device : installed.devices()) if (!remaining.contains(device.id())) removed.add(device.id());
        destroyedDevices = removed;
    }

    List<EffectReceipt> apply(Frame installed, Frame live, Observations result, BiConsumer<List<UUID>, Frame> destroyed,
                              Function<Observations, List<UUID>> sink) {
        applying = true;
        try {
            if (sink instanceof DeliverySink delivery) {
                var receipt = delivery.apply(installed, live, result, destroyed);
                if (!result.accepted().revision().equals(receipt.revision())
                        || receipt.acceptedTime() != result.accepted().end())
                    throw new IllegalStateException("World receipt belongs to a different accepted boundary");
                return receipt.effects();
            }
            return sink.apply(result).stream().map(id -> new EffectReceipt(id, EffectOutcome.LEGACY_SETTLED)).toList();
        } finally {
            applying = false;
        }
    }

    Frame settle(WorldInputHistory history, Frame installed, List<EffectReceipt> confirmed) {
        var expected = history.awaitingEffects.events().stream().map(ProtectionEvent::id).toList();
        if (!confirmed.isEmpty() && !confirmed.stream().map(EffectReceipt::event).toList().equals(expected)) {
            history.pause(PauseKind.DELIVERY, "World confirmed an incomplete event boundary");
            throw new SimulationFailure(Status.REJECTED, history.pauseReason());
        }
        if (!expected.isEmpty() && confirmed.isEmpty()) {
            history.pause(PauseKind.DELIVERY, "Protection events await world confirmation");
            return installed;
        }
        if (!confirmed.isEmpty() && (!destroyedBranches.isEmpty() || !destroyedDevices.isEmpty())) {
            var removed = new HashSet<>(destroyedBranches);
            history.removeDestroyed(destroyedDevices, removed);
            installed = WorldInputHistory.withoutDestroyed(installed, destroyedDevices, removed);
        }
        acknowledgements = confirmed;
        history.awaitingEffects = null;
        return installed;
    }

    Revision acknowledge(SimulationBackend backend, Revision revision) {
        var next = new Revision(revision.session(), Math.incrementExact(revision.topology()),
                revision.parameters(), Math.incrementExact(revision.sequence()));
        if (acknowledgements.stream().allMatch(receipt -> receipt.outcome() == EffectOutcome.LEGACY_SETTLED))
            backend.acknowledgeDestruction(next, pendingEvents(), destroyedBranches);
        else backend.commitProtection(next, pendingEvents(), destroyedBranches);
        acknowledgements = List.of();
        destroyedBranches = List.of();
        destroyedDevices = Set.of();
        return next;
    }
}
