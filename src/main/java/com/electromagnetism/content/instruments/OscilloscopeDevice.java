package com.electromagnetism.content.instruments;
import com.electromagnetism.integration.cee.device.NativeElectricalDevice;
import com.george_vi.electroenergetics.devices.device.*;
import net.minecraft.core.BlockPos;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.world.level.Level;
import net.minecraft.world.level.block.state.BlockState;

/** The scope samples voltage across its 1 MΩ input between terminals 0 and 1. */
public class OscilloscopeDevice extends NativeElectricalDevice {
    public OscilloscopeDevice(Level level, BlockPos pos, DevicesSavedData sd, SimulatedDeviceType<?> type) { super(level,pos,sd,type); }
    @Override public boolean shouldRemove(BlockState oldState, BlockState next) { return !(next.getBlock() instanceof OscilloscopeBlock); }
}
