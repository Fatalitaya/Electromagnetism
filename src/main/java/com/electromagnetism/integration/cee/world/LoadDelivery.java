package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.BranchIds;
import com.electromagnetism.content.acoustics.bell.ElectricBellBlockEntity;
import com.electromagnetism.content.acoustics.bell.ElectricBellDevice;
import com.electromagnetism.content.thermal.heater.HeatingCoilDevice;
import com.electromagnetism.integration.cee.device.*;
import com.electromagnetism.integration.cee.display.*;
import com.george_vi.electroenergetics.content.bulb.BulbDevice;
import com.george_vi.electroenergetics.content.buzzer.BuzzerDevice;
import com.george_vi.electroenergetics.content.indicator_bulb.IndicatorBulbDevice;
import com.george_vi.electroenergetics.content.resistive_heater.ResistiveHeaterDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import java.util.*;
import net.minecraft.world.level.block.entity.BlockEntity;
import static com.electromagnetism.integration.cee.BranchIds.branchId;
import static com.electromagnetism.simulation.SimulationProtocol.*;

final class LoadDelivery {
    private LoadDelivery() {}

    static void apply(BlockEntity entity, SimulatedDevice owner, Reading reading) {
        if (owner instanceof BuzzerDevice
                && entity instanceof NativeBuzzerDisplay buzzer)
            buzzer.electromagnetism$buzzer(reading.rmsVoltage(), true);
        if (owner instanceof BulbDevice bulb
                && entity instanceof NativeBulbDisplay display)
            display.electromagnetism$setNativeLight(NativeBulbDisplay.brightness(reading), !bulb.destroyed && reading.temperatureKelvin().isPresent());
        if (owner instanceof ResistiveHeaterDevice
                && entity instanceof NativeHeaterDisplay heater)
            heater.electromagnetism$acceptHeat(reading);
        if (owner instanceof ElectricBellDevice && reading.branch().equals(branchId(owner, "main"))
                && entity instanceof ElectricBellBlockEntity bell)
            bell.acceptNative(reading);
        if (owner instanceof NativeLamp lamp)
            lamp.acceptNative(reading);
        else if (owner instanceof HeatingCoilDevice heater)
            heater.acceptNative(reading);
    }

    static void apply(BlockEntity entity, SimulatedDevice device, Map<UUID, Reading> readings) {
        if (device instanceof IndicatorBulbDevice indicator
                && entity instanceof NativeIndicatorDisplay display) {
            var first = readings.get(BranchIds.indicator(device, 0));
            var second = readings.get(BranchIds.indicator(device, 1));
            boolean valid = (indicator.side == 1 || first != null) && (indicator.side == 0 || second != null);
            display.electromagnetism$indicators(first == null ? 0 : first.rmsVoltage() / 70,
                    second == null ? 0 : second.rmsVoltage() / 70, valid);
        }
    }

    static void invalidate(BlockEntity entity, SimulatedDevice device) {
        if (device instanceof NativeLamp lamp) lamp.nativeUnavailable();
        else if (device instanceof HeatingCoilDevice heater) heater.nativeUnavailable();
        if (entity instanceof ElectricBellBlockEntity bell) bell.nativeUnavailable();
        if (entity instanceof NativeIndicatorDisplay indicator) indicator.electromagnetism$indicators(0, 0, false);
        if (entity instanceof NativeBuzzerDisplay buzzer) buzzer.electromagnetism$buzzer(0, false);
        if (entity instanceof NativeBulbDisplay bulb) bulb.electromagnetism$setNativeLight(0, false);
        if (entity instanceof NativeHeaterDisplay heater) heater.electromagnetism$heatUnavailable();
    }
}
