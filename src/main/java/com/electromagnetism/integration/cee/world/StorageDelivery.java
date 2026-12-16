package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.BranchIds;
import com.electromagnetism.config.ModConfigs;
import com.electromagnetism.integration.cee.device.*;
import com.electromagnetism.integration.cee.display.*;
import com.george_vi.electroenergetics.content.accumulator.AccumulatorDevice;
import com.george_vi.electroenergetics.content.converter.ConverterDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import java.util.*;
import net.minecraft.world.level.block.entity.BlockEntity;
import static com.electromagnetism.integration.cee.BranchIds.branchId;
import static com.electromagnetism.simulation.SimulationProtocol.*;

final class StorageDelivery {
    private StorageDelivery() {}

    static void apply(BlockEntity entity, SimulatedDevice device, Map<UUID, Reading> readings) {
        if (device instanceof ConverterDevice converter
                && entity instanceof NativeConverterBoundary display) {
            display.electromagnetism$displayPower(converterPower(converter, readings));
        }
        if (device instanceof AccumulatorDevice accumulator
                && entity instanceof NativeCellDisplay display) {
            double fullVolts = ModConfigs.server().nativeCellFullVolts.getF();
            double capacitanceFarads = ModConfigs.server().nativeCellCapacityCoulombs.getF() / fullVolts;
            for (int cell = 0; cell < (accumulator.isDoubleCell ? 2 : 1); cell++) {
                var observation = readings.get(BranchIds.cellCharge(device, cell));
                if (observation == null) {
                    display.electromagnetism$cellsUnavailable();
                    break;
                }
                double volts = observation.endVoltage();
                display.electromagnetism$cell(cell, volts / fullVolts, 0.5 * capacitanceFarads * volts * volts);
            }
        }
    }

    static void invalidate(BlockEntity entity) {
        if (entity instanceof NativeConverterBoundary converter) converter.electromagnetism$displayPower(0);
        if (entity instanceof NativeCellDisplay cell) cell.electromagnetism$cellsUnavailable();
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
