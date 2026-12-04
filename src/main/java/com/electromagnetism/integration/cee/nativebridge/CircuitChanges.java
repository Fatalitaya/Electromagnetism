package com.electromagnetism.integration.cee.nativebridge;

import com.george_vi.electroenergetics.foundation.nodes.InWorldNodeConnection;
import java.util.*;
import net.minecraft.core.BlockPos;
import net.minecraft.world.level.Level;

/** Server-thread mutations are coalesced until the next electrical boundary. */
public final class CircuitChanges {
    private CircuitChanges() {}
    private static final Map<Level, Changes> pending = new WeakHashMap<>();
    private static final Map<Level,Set<Long>> active = new WeakHashMap<>();

    private static final Map<Level,Set<BlockPos>> devicePositions = new WeakHashMap<>();

    static synchronized void watchDevices(Level level, Set<BlockPos> positions) {
        devicePositions.put(level,Set.copyOf(positions));
    }

    public static synchronized void blockChanged(Level level, BlockPos pos, boolean replaced) {
        var positions = devicePositions.get(level);
        if (positions == null || !positions.contains(pos)) return;
        if (replaced) deviceChanged(level,pos);
        else settingsChanged(level,pos);
    }

    static final class Changes {
        boolean all, wires;
        final Set<InWorldNodeConnection> connections = new HashSet<>();
        final Set<BlockPos> settings = new HashSet<>();
        final Set<Long> chunks = new HashSet<>();
        final Set<BlockPos> devices = new HashSet<>();
    }

    public static synchronized void configurationChanged() {
        for (var level : active.keySet()) invalidate(level);
    }

    public static synchronized void invalidate(Level level) {
        if (level != null && !level.isClientSide()) pending.computeIfAbsent(level,k -> new Changes()).all = true;
    }

    public static synchronized void wireChanged(Level level) {
        if (level != null && !level.isClientSide()) pending.computeIfAbsent(level,k -> new Changes()).wires = true;
    }

    public static synchronized void wireChanged(Level level, InWorldNodeConnection connection) {
        if (level != null && !level.isClientSide()) pending.computeIfAbsent(level,k -> new Changes()).connections.add(connection);
    }

    public static synchronized void settingsChanged(Level level, BlockPos pos) {
        if (level != null && !level.isClientSide()) pending.computeIfAbsent(level,k -> new Changes()).settings.add(pos.immutable());
    }

    public static synchronized void deviceChanged(Level level, BlockPos pos) {
        if (level != null && !level.isClientSide()) pending.computeIfAbsent(level,k -> new Changes()).devices.add(pos.immutable());
    }

    static synchronized void watchChunks(Level level, Set<Long> chunks) {
        active.put(level, Set.copyOf(chunks));
    }

    public static synchronized void chunkChanged(Level level, long chunk) {
        var chunks = active.get(level);
        if (chunks != null && chunks.contains(chunk)) pending.computeIfAbsent(level,k -> new Changes()).chunks.add(chunk);
    }

    static synchronized boolean pending(Level level) { return pending.containsKey(level); }

    static synchronized Changes take(Level level) {
        return pending.remove(level);
    }
}
