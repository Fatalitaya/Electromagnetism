package com.electromagnetism.integration.cee.world;

import com.george_vi.electroenergetics.devices.device.DevicesSavedData;
import com.george_vi.electroenergetics.foundation.nodes.InWorldNodeConnection;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import net.minecraft.core.BlockPos;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.nbt.Tag;
import net.minecraft.server.level.ServerLevel;

import java.util.ArrayList;
import java.util.HashSet;
import java.util.Map;
import java.util.Set;
import java.util.WeakHashMap;

/** CEE loads devices during infrastructure construction, before wire endpoints are available. */
public final class RetiredScopes {
    private static final Map<ServerLevel, Set<BlockPos>> REMOVED = new WeakHashMap<>();

    private RetiredScopes() {}

    public static void filter(ServerLevel level, CompoundTag data) {
        // CEE rejects the entire device store on an unknown registry ID.
        var records = data.getList("Devices", Tag.TAG_COMPOUND);
        for (int i = records.size() - 1; i >= 0; i--) {
            var record = records.getCompound(i);
            if (!"electromagnetism:oscilloscope".equals(record.getString("ID"))) continue;
            var pos = DevicesSavedData.readBlockPos(record, "Pos");
            REMOVED.computeIfAbsent(level, ignored -> new HashSet<>()).add(pos);
            records.remove(i);
        }
    }

    public static void detach(InfrastructureSavedData infrastructure) {
        var removed = REMOVED.remove(infrastructure.level);
        if (removed == null) return;
        // Preserve any replacement device and its connections. Reconcile the original native
        // snapshot through the normal topology edit, including the old channel unsubscribe.
        removed.removeIf(pos -> infrastructure.deviceSD.getDevice(pos) != null);
        var connections = new ArrayList<InWorldNodeConnection>();
        for (var entry : infrastructure.wireSimulationState.getAllConnections()) {
            var wire = entry.getKey();
            if (removed.contains(wire.node1().sourcePos()) || removed.contains(wire.node2().sourcePos()))
                connections.add(wire);
        }
        connections.forEach(infrastructure::removeConnectionNoDrops);
        removed.forEach(infrastructure::removeNodes);
        infrastructure.deviceSD.setDirty();
        infrastructure.setDirty();
    }
}
