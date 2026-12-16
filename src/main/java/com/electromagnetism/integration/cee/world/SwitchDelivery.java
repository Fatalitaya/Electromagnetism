package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.BranchIds;
import com.electromagnetism.integration.cee.device.*;
import com.electromagnetism.integration.cee.display.*;
import com.electromagnetism.simulation.*;
import com.george_vi.electroenergetics.CEESoundEvents;
import com.george_vi.electroenergetics.content.transmission_distribution.hv_switch.HVSwitchDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.sf6_breaker.SF6BreakerDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import java.util.*;
import net.minecraft.world.level.block.entity.BlockEntity;
import static com.electromagnetism.simulation.SimulationProtocol.*;

final class SwitchDelivery {
    private SwitchDelivery() {}

    static void apply(InfrastructureSavedData infrastructure, BlockEntity entity, SimulatedDevice owner, Reading reading,
                      SimulationCoordinator.Frame historical,
                      Map<SimulatedDevice, List<SimulatedDevice>> damageAssemblies) {
        if (owner instanceof HVSwitchDevice
                && entity instanceof NativeHvDisplay hv)
            hv.electromagnetism$arc(reading.temperatureKelvin().orElse(0), reading.temperatureKelvin().isPresent());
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
                if (reading.branch().equals(BranchIds.fuseSlot(owner, slot.identity())))
                    holder.electromagnetism$slotReading(slot.identity(), reading);
            }
        }
    }

    static void invalidate(BlockEntity entity, SimulatedDevice device) {
        if (device instanceof NativeFuseHolder holder) holder.electromagnetism$slotsUnavailable();
        if (entity instanceof NativeHvDisplay hv) hv.electromagnetism$arc(0, false);
    }
}
