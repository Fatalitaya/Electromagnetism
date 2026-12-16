package com.electromagnetism.content.electronics;

import com.electromagnetism.integration.cee.device.NativeElectricalDevice;
import com.george_vi.electroenergetics.devices.device.DevicesSavedData;
import com.george_vi.electroenergetics.devices.device.SimulatedDeviceType;
import net.minecraft.core.BlockPos;
import net.minecraft.world.level.Level;
import net.minecraft.world.level.block.state.BlockState;

public final class RatedPassiveDevice extends NativeElectricalDevice {
    public final ComponentRatings.Passive rating;

    public RatedPassiveDevice(Level level, BlockPos pos, DevicesSavedData data, SimulatedDeviceType<?> type,
                              ComponentRatings.Passive rating) {
        super(level, pos, data, type);
        this.rating = rating;
    }

    @Override
    public boolean shouldRemove(BlockState oldState, BlockState newState) {
        return !(newState.getBlock() instanceof RatedPassiveBlock block) || block.rating != rating;
    }
}
