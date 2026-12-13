package com.electromagnetism.integration.cee.device;

import com.electromagnetism.simulation.NativeSimulation;
import com.george_vi.electroenergetics.devices.device.*;
import com.george_vi.electroenergetics.foundation.device.SimpleElectricalDevice;
import com.george_vi.electroenergetics.simulation.*;
import net.minecraft.core.BlockPos;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.world.level.Level;

/**
 * Preserve unknown NBT fields across device saves. Subclasses write current settings after
 * the merge. CEE tick callbacks would run a second simulation and must stay disabled.
 */
public abstract class NativeElectricalDevice extends SimpleElectricalDevice {
    private CompoundTag legacyState = new CompoundTag();
    protected NativeElectricalDevice(Level level, BlockPos pos, DevicesSavedData sd, SimulatedDeviceType<?> type) {
        super(level, pos, sd, type);
    }
    @Override public final void preTick(BridgeCollector bridges) { throw NativeSimulation.legacyCall("preTick"); }
    @Override public final void postTick(SimulationResults results) { throw NativeSimulation.legacyCall("postTick"); }
    @Override public void read(CompoundTag tag) { legacyState = tag.copy(); }
    @Override public void write(CompoundTag tag) { tag.merge(legacyState.copy()); }
}
