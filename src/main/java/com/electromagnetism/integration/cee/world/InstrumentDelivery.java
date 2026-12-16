package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.BranchIds;
import com.electromagnetism.integration.cee.NativeEnergyMeter;
import com.electromagnetism.integration.cee.device.*;
import com.electromagnetism.integration.cee.display.*;
import com.george_vi.electroenergetics.content.energy_meter.TriPolarEnergyMeterDevice;
import com.george_vi.electroenergetics.content.frequency_meter.FrequencyMeterDevice;
import com.george_vi.electroenergetics.content.gauge.GaugeDevice;
import com.george_vi.electroenergetics.content.synchroscope.SynchroscopeDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import java.util.*;
import java.util.function.Function;
import net.minecraft.world.level.block.entity.BlockEntity;
import static com.electromagnetism.integration.cee.BranchIds.meterBranchId;
import static com.electromagnetism.simulation.SimulationProtocol.*;

final class InstrumentDelivery {
    private InstrumentDelivery() {}

    static void apply(BlockEntity entity, SimulatedDevice owner, Reading reading,
                      Function<Reading, RmsDisplayWindow.Sample> sample) {
        if (owner instanceof FrequencyMeterDevice
                && entity instanceof NativeFrequencyDisplay frequency)
            frequency.electromagnetism$frequency(reading.frequency());
        if (owner instanceof GaugeDevice
                && entity instanceof NativeGauge consumer)
            consumer.electromagnetism$acceptGauge(reading, sample.apply(reading));
    }

    static void apply(BlockEntity entity, SimulatedDevice device, Map<UUID, Reading> readings, Accepted accepted) {
        if (device instanceof SynchroscopeDevice
                && entity instanceof NativeSynchroscopeDisplay display) {
            var probes = java.util.stream.IntStream.range(0, 6).mapToObj(n -> readings.get(BranchIds.synchroscopeProbe(device, n))).toList();
            var result = NativeThreePhaseReading.from(probes);
            display.electromagnetism$synchroscope(result.degrees(), result.correctOrder());
        }
        if (device instanceof NativeEnergyMeter && accepted.end() > accepted.start()
                && entity instanceof NativeEnergyDisplay display) {
            var contacts = device instanceof TriPolarEnergyMeterDevice
                    ? List.of(meterBranchId(device, 0), meterBranchId(device, 1))
                    : List.of(meterBranchId(device, 0));
            EnergyMeterSample.from(contacts, readings, accepted.start(), accepted.end()).ifPresentOrElse(
                    meter -> display.electromagnetism$acceptEnergy(meter.watts(), meter.joules()),
                    display::electromagnetism$energyUnavailable);
        }
    }

    static void invalidate(BlockEntity entity, boolean clearInstrumentHistory) {
        if (entity instanceof NativeSynchroscopeDisplay sync) sync.electromagnetism$synchroscope(Double.NaN, false);
        if (entity instanceof NativeFrequencyDisplay frequency) frequency.electromagnetism$frequency(java.util.OptionalDouble.empty());
        if (entity instanceof NativeGauge gauge) gauge.electromagnetism$gaugeUnavailable();
        if (entity instanceof NativeEnergyDisplay meter) meter.electromagnetism$energyUnavailable();
        // Invalidate instantaneous displays when an input boundary changes. Existing waveform
        // history and accepted audio remain usable.
        if (clearInstrumentHistory && entity instanceof com.electromagnetism.content.instruments.InstrumentBlockEntity instrument) instrument.nativeUnavailable();
    }
}
