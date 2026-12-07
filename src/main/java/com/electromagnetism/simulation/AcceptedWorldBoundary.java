package com.electromagnetism.simulation;

import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;
import java.util.UUID;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** World-side data persisted alongside the native snapshot of the same revision. */
record AcceptedWorldBoundary(SimulationCoordinator.Frame installed, Observations awaitingEffects,
                             List<EffectReceipt> acknowledgements, List<UUID> destroyedBranches) {
    byte[] encode(Revision revision, double acceptedTime) {
        var writer = new NativeWireCodec.Writer(WorldInputHistory.CHECKPOINT_BYTES);
        writer.integer(installed == null ? 0 : 1);
        if (installed != null) writer.blob(WorldInputHistory.encodeFrame(installed));
        writer.integer(awaitingEffects == null ? 0 : 1);
        if (awaitingEffects != null) writer.blob(NativeWireCodec.encodeObservations(awaitingEffects));
        if (!acknowledgements.isEmpty()) {
            writer.integer(acknowledgements.size());
            acknowledgements.forEach(receipt -> writer.uuid(receipt.event()));
            writer.integer(destroyedBranches.size());
            destroyedBranches.forEach(writer::uuid);
            writer.revision(revision).number(acceptedTime);
            acknowledgements.forEach(receipt -> writer.integer(receipt.outcome().ordinal()));
        }
        return writer.bytes();
    }

    static AcceptedWorldBoundary decode(byte[] payload, Revision revision, double acceptedTime) {
        var reader = new NativeWireCodec.Reader(payload, WorldInputHistory.CHECKPOINT_BYTES);
        var frame = reader.count(1) == 0 ? null : WorldInputHistory.decodeFrame(reader.blob());
        var effects = reader.count(1) == 0 ? null : NativeWireCodec.savedObservations(new NativeWireCodec.Reader(reader.blob()));
        if (effects != null && (frame == null || !effects.accepted().revision().equals(revision)
                || effects.accepted().end() != acceptedTime)) {
            throw new IllegalArgumentException("Pending effects differ from saved physical state");
        }
        List<EffectReceipt> receipts = List.of();
        List<UUID> destroyed = List.of();
        if (reader.hasRemaining()) {
            var ids = readIds(reader);
            destroyed = readIds(reader);
            if (ids.isEmpty() || new HashSet<>(ids).size() != ids.size() || effects != null) {
                throw new IllegalArgumentException("Invalid saved protection receipts");
            }
            if (reader.hasRemaining()) {
                if (!revision.equals(reader.revision()) || reader.number() != acceptedTime) {
                    throw new IllegalArgumentException("Saved protection receipts differ from native boundary");
                }
                EffectOutcome[] outcomes = EffectOutcome.values();
                receipts = ids.stream().map(id -> new EffectReceipt(id, outcomes[reader.count(outcomes.length - 1)])).toList();
            } else {
                receipts = ids.stream().map(id -> new EffectReceipt(id, EffectOutcome.LEGACY_SETTLED)).toList();
            }
        }
        reader.finish();
        return new AcceptedWorldBoundary(frame, effects, receipts, destroyed);
    }

    private static List<UUID> readIds(NativeWireCodec.Reader reader) {
        int count = reader.count(MAX_BRANCHES);
        var ids = new ArrayList<UUID>(count);
        for (int index = 0; index < count; index++) ids.add(reader.uuid());
        return List.copyOf(ids);
    }
}
