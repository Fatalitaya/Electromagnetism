package com.electromagnetism.simulation;

import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;
import java.util.UUID;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** World-side data persisted alongside the native snapshot of the same revision. */
record AcceptedWorldBoundary(SimulationCoordinator.Frame installed, Observations awaitingEffects,
                             List<EffectReceipt> acknowledgements, List<UUID> destroyedBranches) {
    private static final int MAX_BYTES = 21 * 1024 * 1024;

    byte[] encode(Revision revision, double acceptedTime) {
        var writer = new NativeWireCodec.Writer(MAX_BYTES);
        writer.revision(revision).number(acceptedTime).blob(WorldFrameCodec.encodeFrame(installed));
        writer.integer(awaitingEffects == null ? 0 : 1);
        if (awaitingEffects != null) writer.blob(NativeWireCodec.encodeObservations(awaitingEffects));
        writer.integer(acknowledgements.size());
        acknowledgements.forEach(receipt -> writer.uuid(receipt.event()).integer(receipt.outcome().ordinal()));
        writer.integer(destroyedBranches.size());
        destroyedBranches.forEach(writer::uuid);
        return writer.bytes();
    }

    static AcceptedWorldBoundary decode(byte[] payload, Revision revision, double acceptedTime) {
        var reader = new NativeWireCodec.Reader(payload, MAX_BYTES);
        if (!revision.equals(reader.revision()) || reader.number() != acceptedTime)
            throw new IllegalArgumentException("World boundary differs from native snapshot");
        var frame = WorldFrameCodec.decodeFrame(reader.blob());
        var effects = reader.count(1) == 0 ? null : NativeWireCodec.observations(new NativeWireCodec.Reader(reader.blob()));
        if (effects != null && (!effects.accepted().revision().equals(revision)
                || effects.accepted().end() != acceptedTime)) {
            throw new IllegalArgumentException("Pending effects differ from saved physical state");
        }
        int count = reader.count(MAX_BRANCHES);
        var receipts = new ArrayList<EffectReceipt>(count);
        var events = new HashSet<UUID>();
        var outcomes = EffectOutcome.values();
        for (int i = 0; i < count; i++) {
            var id = reader.uuid();
            if (effects != null || !events.add(id))
                throw new IllegalArgumentException("Invalid saved protection receipt");
            receipts.add(new EffectReceipt(id, outcomes[reader.count(outcomes.length - 1)]));
        }
        var destroyed = readIds(reader);
        if ((!destroyed.isEmpty() && receipts.isEmpty()) || new HashSet<>(destroyed).size() != destroyed.size())
            throw new IllegalArgumentException("Invalid destroyed branch set");
        reader.finish();
        return new AcceptedWorldBoundary(frame, effects, List.copyOf(receipts), destroyed);
    }

    private static List<UUID> readIds(NativeWireCodec.Reader reader) {
        int count = reader.count(MAX_BRANCHES);
        var ids = new ArrayList<UUID>(count);
        for (int index = 0; index < count; index++) ids.add(reader.uuid());
        return List.copyOf(ids);
    }
}
