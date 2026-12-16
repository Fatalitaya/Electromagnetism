package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.device.*;
import com.electromagnetism.integration.cee.display.*;
import com.electromagnetism.simulation.*;
import com.electromagnetism.content.thermal.heater.HeatingCoilDevice;
import com.electromagnetism.content.acoustics.bell.ElectricBellBlockEntity;
import com.electromagnetism.content.acoustics.bell.ElectricBellDevice;
import com.george_vi.electroenergetics.CEESoundEvents;
import com.george_vi.electroenergetics.content.bulb.BulbDevice;
import com.george_vi.electroenergetics.content.buzzer.BuzzerDevice;
import com.george_vi.electroenergetics.content.frequency_meter.FrequencyMeterDevice;
import com.george_vi.electroenergetics.content.gauge.GaugeDevice;
import com.george_vi.electroenergetics.content.resistive_heater.ResistiveHeaterDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.hv_switch.HVSwitchDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.sf6_breaker.SF6BreakerDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;

import java.util.*;
import java.util.function.Function;

import static com.electromagnetism.simulation.SimulationProtocol.*;
import static com.electromagnetism.integration.cee.BranchIds.branchId;

/** Apply one branch reading to the device instance that still owns it. */
final class BranchDisplayDelivery {
    private BranchDisplayDelivery() {}

    static void apply(InfrastructureSavedData infrastructure, SimulatedDevice owner, Reading reading,
                      SimulationCoordinator.Frame historical, Map<SimulatedDevice, List<SimulatedDevice>> damageAssemblies,
                      Function<Reading, RmsDisplayWindow.Sample> sample) {
        if (owner == null) return;
        if (owner instanceof HVSwitchDevice
                && infrastructure.level.getBlockEntity(owner.pos) instanceof NativeHvDisplay hv)
            hv.electromagnetism$arc(reading.temperatureKelvin().orElse(0), reading.temperatureKelvin().isPresent());
        if (owner instanceof FrequencyMeterDevice
                && infrastructure.level.getBlockEntity(owner.pos) instanceof NativeFrequencyDisplay frequency)
            frequency.electromagnetism$frequency(reading.frequency());
        if (owner instanceof SF6BreakerDevice breaker) {
            boolean closed = historical.branches().stream()
                    .filter(branch -> branch.id().equals(reading.branch())).findFirst().orElseThrow()
                    .parameters().get("ambientOhms") < 1;
            if (breaker.closed != closed)
                CEESoundEvents.playOnServer(infrastructure.level, breaker.pos, CEESoundEvents.SF6_TRIP.get(), 1, 1);
            breaker.closed = closed;
            for (var member : damageAssemblies.getOrDefault(breaker, List.of())) {
                if (member != breaker && member instanceof SF6BreakerDevice other
                        && infrastructure.deviceSD.getDevice(other.pos) == other)
                    other.closed = closed;
            }
        }
        if (owner instanceof NativeFuseHolder holder) {
            for (var slot : holder.electromagnetism$slots()) {
                if (reading.branch().equals(branchId(owner, "fuse-holder/" + slot.identity())))
                    holder.electromagnetism$slotReading(slot.identity(), reading);
            }
        }
        if (owner instanceof BuzzerDevice
                && infrastructure.level.getBlockEntity(owner.pos) instanceof NativeBuzzerDisplay buzzer)
            buzzer.electromagnetism$buzzer(reading.rmsVoltage(), true);
        if (owner instanceof BulbDevice bulb
                && infrastructure.level.getBlockEntity(owner.pos) instanceof NativeBulbDisplay display)
            display.electromagnetism$setNativeLight((reading.temperatureKelvin().orElse(293.15)-293.15)/300, !bulb.destroyed && reading.temperatureKelvin().isPresent());
        if (owner instanceof ResistiveHeaterDevice
                && infrastructure.level.getBlockEntity(owner.pos) instanceof NativeHeaterDisplay heater)
            heater.electromagnetism$acceptHeat(reading);
        if (owner instanceof ElectricBellDevice && reading.branch().equals(branchId(owner, "main"))
                && infrastructure.level.getBlockEntity(owner.pos) instanceof ElectricBellBlockEntity bell)
            bell.acceptNative(reading);
        if (owner instanceof NativeLamp lamp)
            lamp.acceptNative(reading);
        else if (owner instanceof HeatingCoilDevice heater)
            heater.acceptNative(reading);
        if (owner instanceof GaugeDevice gauge
                && infrastructure.level.getBlockEntity(gauge.pos) instanceof NativeGauge consumer)
            consumer.electromagnetism$acceptGauge(reading, sample.apply(reading));
    }
}
