package com.electromagnetism.integration.cee.device;

import com.electromagnetism.simulation.NativeSimulation;
import com.george_vi.electroenergetics.devices.device.*;
import com.george_vi.electroenergetics.foundation.device.SimpleElectricalDevice;
import com.george_vi.electroenergetics.simulation.*;
import net.minecraft.core.BlockPos;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.world.level.Level;

/** Subclasses own their settings. CEE callbacks would run a second simulation. */
public abstract class NativeElectricalDevice extends SimpleElectricalDevice {
    protected NativeElectricalDevice(Level level, BlockPos pos, DevicesSavedData sd, SimulatedDeviceType<?> type) {
        super(level, pos, sd, type);
    }
    @Override public final void preTick(BridgeCollector bridges) { throw NativeSimulation.legacyCall("preTick"); }
    @Override public final void postTick(SimulationResults results) { throw NativeSimulation.legacyCall("postTick"); }
    @Override public void read(CompoundTag tag) {}
    @Override public void write(CompoundTag tag) {}
}
