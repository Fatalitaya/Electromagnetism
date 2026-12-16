package com.electromagnetism.integration.cee.world;

import com.electromagnetism.content.electromechanics.excitation.ExcitationStatorBlockEntity;
import com.electromagnetism.content.electromechanics.excitation.ExcitationStatorDevice;
import com.electromagnetism.integration.cee.device.*;
import com.electromagnetism.integration.cee.display.*;
import com.george_vi.electroenergetics.content.electric_pump.ElectricPumpDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.transformer.TransformerCoreDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.transformer.TransformerDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.voltage_regulator.VoltageRegulatorDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import java.util.*;
import java.util.function.Function;
import net.minecraft.world.level.block.entity.BlockEntity;
import static com.electromagnetism.integration.cee.BranchIds.branchId;
import static com.electromagnetism.simulation.SimulationProtocol.*;

final class MachineDelivery {
    private MachineDelivery() {}

    static void apply(InfrastructureSavedData infrastructure, BlockEntity entity, SimulatedDevice device, Map<UUID, Reading> readings,
                      Map<SimulatedDevice, List<SimulatedDevice>> damageAssemblies,
                      Function<Reading, RmsDisplayWindow.Sample> sample) {
        if (device instanceof ElectricPumpDevice
                && entity instanceof NativePumpBoundary display) {
            display.electromagnetism$displayPower(NativeFluidPump.inputPower(device, readings));
        }
        if (device instanceof VoltageRegulatorDevice regulator && regulator.bottom
                && entity instanceof NativeRegulatorDisplay display) {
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
                && entity instanceof ExcitationStatorBlockEntity field) {
            var coil = readings.get(branchId(device, "main"));
            if (coil != null) field.acceptNative(coil);
            else field.nativeUnavailable();
        }
        if ((device instanceof TransformerDevice
                || device instanceof TransformerCoreDevice)
                && entity instanceof NativeTransformerDisplay display) {
            transformer(infrastructure, device, display, readings, damageAssemblies, sample);
        }
    }

    static void invalidate(BlockEntity entity) {
        if (entity instanceof NativePumpBoundary pump) pump.electromagnetism$displayPower(OptionalDouble.empty());
        if (entity instanceof NativeRegulatorDisplay regulator) regulator.electromagnetism$displayRegulator(0, 0, 0);
        if (entity instanceof ExcitationStatorBlockEntity field) field.nativeUnavailable();
        if (entity instanceof NativeTransformerDisplay transformer) transformer.electromagnetism$transformerUnavailable();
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
}
