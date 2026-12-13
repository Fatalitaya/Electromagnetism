package com.electromagnetism.content.instruments;
import com.electromagnetism.integration.cee.device.NativeElectricalDevice;
import com.george_vi.electroenergetics.devices.device.*;
import net.minecraft.core.BlockPos;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.world.level.Level;
import net.minecraft.world.level.block.state.BlockState;

/** The block entity supplies settings. The native session tracks phase for each harmonic. */
public class SignalGeneratorDevice extends NativeElectricalDevice {
    public SignalGeneratorDevice(Level level, BlockPos pos, DevicesSavedData sd, SimulatedDeviceType<?> type) { super(level,pos,sd,type); }
    @Override public boolean shouldRemove(BlockState oldState, BlockState next) { return !(next.getBlock() instanceof SignalGeneratorBlock); }
}
