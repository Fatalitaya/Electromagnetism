package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.BranchIds;
import com.electromagnetism.integration.cee.device.*;
import com.electromagnetism.simulation.*;
import com.electromagnetism.config.ModConfigs;
import com.electromagnetism.content.electromechanics.AcMotorBlockEntity;
import static com.electromagnetism.registry.ModDeviceTypes.AC_MOTOR_TERMINALS;
import com.george_vi.electroenergetics.content.electric_motor.ElectricMotorDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;

import java.util.*;

import static com.electromagnetism.simulation.SimulationProtocol.*;
import static com.electromagnetism.integration.cee.BranchIds.branchId;

/** Deliver accepted mechanical outputs only to the captured shaft network. */
final class MotorDelivery {
    private MotorDelivery() {}

    static void invalidate(net.minecraft.world.level.block.entity.BlockEntity entity) {
        if (entity instanceof NativeMotorBoundary motor) motor.electromagnetism$motor(0, 0, 0, 0, false);
        if (entity instanceof AcMotorBlockEntity motor) motor.stopElectricalDrive();
    }

    static void apply(InfrastructureSavedData infrastructure, SimulatedDevice device, Map<UUID, Reading> readings,
                      SimulationCoordinator.Frame historical, SimulationCoordinator.Frame live) {
        if (device.type == AC_MOTOR_TERMINALS.get()
                && infrastructure.level.getBlockEntity(device.pos) instanceof AcMotorBlockEntity motor)
            NativeInductionMotor.deliver(device, motor, live, historical, readings);
        if (device instanceof ElectricMotorDevice
                && infrastructure.level.getBlockEntity(device.pos) instanceof NativeMotorBoundary motor
                && SimulationCoordinator.currentMechanicalBranch(live, historical, branchId(device, "main"))) {
            var driveId = BranchIds.motorDrive(device);
            if (!SimulationCoordinator.currentMechanicalBranch(live, historical, driveId)) return;
            var drive = readings.get(driveId);
            var exchange = ShaftExchange.from(historical, List.of(branchId(device, "main")), readings);
            var input = readings.get(BranchIds.motorInput(device));
            if (drive == null || exchange.isEmpty() || input == null) {
                motor.electromagnetism$motor(0, 0, 0, 0, false);
            } else {
                var shaft = exchange.get();
                CircuitMetrics.of(infrastructure.level).shaft(shaft);
                var k = ModConfigs.server().dcMotorTorqueConstant.getF();
                var ohms = ModConfigs.server().dcMotorWindingOhms.getF();
                double available = NativeLinearBridge.dcTorqueCapacity(drive.meanVoltage(), shaft.radiansPerSecond(), k, ohms);
                motor.electromagnetism$motor(shaft.torqueNewtonMetres(), available, drive.meanVoltage(), input.activePower(), true);
            }
        }
    }
}
