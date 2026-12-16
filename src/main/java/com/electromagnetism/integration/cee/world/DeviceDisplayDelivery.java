package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.NativeEnergyMeter;
import com.electromagnetism.integration.cee.device.*;
import com.electromagnetism.integration.cee.display.*;
import com.electromagnetism.simulation.*;
import com.electromagnetism.config.ModConfigs;
import com.electromagnetism.content.electromechanics.excitation.ExcitationStatorBlockEntity;
import com.electromagnetism.content.electromechanics.excitation.ExcitationStatorDevice;
import com.george_vi.electroenergetics.content.accumulator.AccumulatorDevice;
import com.george_vi.electroenergetics.content.converter.ConverterDevice;
import com.george_vi.electroenergetics.content.electric_pump.ElectricPumpDevice;
import com.george_vi.electroenergetics.content.energy_meter.TriPolarEnergyMeterDevice;
import com.george_vi.electroenergetics.content.indicator_bulb.IndicatorBulbDevice;
import com.george_vi.electroenergetics.content.synchroscope.SynchroscopeDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.transformer.TransformerCoreDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.transformer.TransformerDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.voltage_regulator.VoltageRegulatorDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;

import java.util.*;
import java.util.function.Function;

import static com.electromagnetism.simulation.SimulationProtocol.*;
import static com.electromagnetism.integration.cee.BranchIds.branchId;
import static com.electromagnetism.integration.cee.BranchIds.meterBranchId;

/** Publish multi-branch measurements after all branch readings have arrived. */
final class DeviceDisplayDelivery {
    private DeviceDisplayDelivery() {}

    static void apply(InfrastructureSavedData infrastructure, SimulatedDevice device, Map<UUID, Reading> readings,
                      Map<SimulatedDevice, List<SimulatedDevice>> damageAssemblies,
                      Function<Reading, RmsDisplayWindow.Sample> sample, Accepted accepted) {
        if (device instanceof ConverterDevice converter
                && infrastructure.level.getBlockEntity(device.pos) instanceof NativeConverterBoundary display) {
            display.electromagnetism$displayPower(converterPower(converter, readings));
        }
        if (device instanceof ElectricPumpDevice
                && infrastructure.level.getBlockEntity(device.pos) instanceof NativePumpBoundary display) {
            display.electromagnetism$displayPower(NativeFluidPump.inputPower(device, readings));
        }
        if (device instanceof VoltageRegulatorDevice regulator && regulator.bottom
                && infrastructure.level.getBlockEntity(device.pos) instanceof NativeRegulatorDisplay display) {
            var input = readings.get(branchId(device, "regulator/input-voltage"));
            var output = readings.get(branchId(device, "regulator/output-voltage"));
            var transfer = readings.get(branchId(device, "regulator/input-power"));
            if (input == null || output == null || transfer == null)
                display.electromagnetism$displayRegulator(0, 0, 0);
            else {
                var in = sample.apply(input);
                var out = sample.apply(output);
                var power = sample.apply(transfer);
                if (in != null && out != null && power != null && in.end() == input.windowEnd() && out.end() == in.end() && power.end() == in.end())
                    display.electromagnetism$displayRegulator(in.voltage(), out.voltage(), Math.abs(power.activePower()));
            }
        }
        if (device instanceof ExcitationStatorDevice
                && infrastructure.level.getBlockEntity(device.pos) instanceof ExcitationStatorBlockEntity field) {
            var coil = readings.get(branchId(device, "main"));
            if (coil != null) field.acceptNative(coil);
            else field.nativeUnavailable();
        }
        if (device instanceof SynchroscopeDevice
                && infrastructure.level.getBlockEntity(device.pos) instanceof NativeSynchroscopeDisplay display) {
            var probes = java.util.stream.IntStream.range(0, 6).mapToObj(n -> readings.get(branchId(device, "sync/" + n))).toList();
            var result = NativeThreePhaseReading.from(probes);
            display.electromagnetism$synchroscope(result.degrees(), result.correctOrder());
        }
        if (device instanceof IndicatorBulbDevice indicator
                && infrastructure.level.getBlockEntity(device.pos) instanceof NativeIndicatorDisplay display) {
            var first = readings.get(branchId(device, "main"));
            var second = readings.get(branchId(device, "indicator/1"));
            boolean valid = (indicator.side == 1 || first != null) && (indicator.side == 0 || second != null);
            display.electromagnetism$indicators(first == null ? 0 : first.rmsVoltage() / 70,
                    second == null ? 0 : second.rmsVoltage() / 70, valid);
        }
        if ((device instanceof TransformerDevice
                || device instanceof TransformerCoreDevice)
                && infrastructure.level.getBlockEntity(device.pos) instanceof NativeTransformerDisplay display) {
            transformer(infrastructure, device, display, readings, damageAssemblies, sample);
        }
        if (device instanceof NativeEnergyMeter && accepted.end() > accepted.start()
                && infrastructure.level.getBlockEntity(device.pos) instanceof NativeEnergyDisplay display) {
            var contacts = device instanceof TriPolarEnergyMeterDevice
                    ? List.of(meterBranchId(device, 0), meterBranchId(device, 1))
                    : List.of(meterBranchId(device, 0));
            EnergyMeterSample.from(contacts, readings, accepted.start(), accepted.end()).ifPresentOrElse(
                    meter -> display.electromagnetism$acceptEnergy(meter.watts(), meter.joules()),
                    display::electromagnetism$energyUnavailable);
        }
        if (device instanceof AccumulatorDevice accumulator
                && infrastructure.level.getBlockEntity(device.pos) instanceof NativeCellDisplay display) {
            double fullVolts = ModConfigs.server().nativeCellFullVolts.getF();
            double capacitanceFarads = ModConfigs.server().nativeCellCapacityCoulombs.getF() / fullVolts;
            for (int cell = 0; cell < (accumulator.isDoubleCell ? 2 : 1); cell++) {
                var observation = readings.get(branchId(device, "cell/" + cell + "/charge"));
                if (observation == null) {
                    display.electromagnetism$cellsUnavailable();
                    break;
                }
                double volts = observation.endVoltage();
                display.electromagnetism$cell(cell, volts / fullVolts, 0.5 * capacitanceFarads * volts * volts);
            }
        }
    }

    private static void transformer(InfrastructureSavedData infrastructure, SimulatedDevice device,
                                    NativeTransformerDisplay display, Map<UUID, Reading> readings,
                                    Map<SimulatedDevice, List<SimulatedDevice>> damageAssemblies,
                                    Function<Reading, RmsDisplayWindow.Sample> sample) {
        var primary = readings.get(branchId(device, "primary-meter"));
        var secondary = readings.get(branchId(device, "secondary-meter"));
        var voltage = readings.get(branchId(device, "secondary-voltage"));
        if (primary == null || secondary == null || voltage == null)
            display.electromagnetism$transformerUnavailable();
        else {
            var in = sample.apply(primary);
            var out = sample.apply(voltage);
            var power = sample.apply(secondary);
            if (in == null || out == null || power == null || in.end() != primary.windowEnd() || out.end() != in.end() || power.end() != in.end()) return;
            if (device instanceof TransformerCoreDevice) {
                double dissipation = 2*100*NativeTransformerGeometry.coolingPerWinding(infrastructure.level, device.pos);
                if (display instanceof NativeCoreCooling cooling) cooling.electromagnetism$coolingLimit(dissipation);
                for (var partner : damageAssemblies.getOrDefault(device, List.of())) {
                    if (partner == device || infrastructure.deviceSD.getDevice(partner.pos) != partner
                            || !(infrastructure.level.getBlockEntity(partner.pos) instanceof NativeTransformerDisplay other)) continue;
                    if (other instanceof NativeCoreCooling cooling) cooling.electromagnetism$coolingLimit(dissipation);
                    other.electromagnetism$acceptTransformer(in.voltage(), out.voltage(), Math.abs(power.activePower()));
                }
            }
            display.electromagnetism$acceptTransformer(in.voltage(), out.voltage(), Math.abs(power.activePower()));
        }
    }

    private static double converterPower(ConverterDevice converter, Map<UUID, Reading> readings) {
        var roles = converter.isSource ? List.of("main", "output-copper", "buffer-gate", "fe-buffer")
                : List.of("main", "rectifier/1", "rectifier/2", "rectifier/3", "buffer-gate", "fe-buffer");
        // CEE uses positive values for power flowing from FE into the circuit.
        double watts = Math.max(0, converter.isSource ? -electricalPower(converter, roles, readings) : electricalPower(converter, roles, readings));
        return converter.isSource ? watts : -watts;
    }
    private static double electricalPower(SimulatedDevice device, List<String> roles, Map<UUID, Reading> readings) {
        double watts = 0;
        for (String role : roles) {
            var reading = readings.get(branchId(device, role));
            if (reading == null) return 0;
            watts += reading.activePower();
        }
        return watts;
    }
}
