package com.electromagnetism.integration.cee.nativebridge;

import com.electromagnetism.simulation.SimulationProtocol.Diagnostic;

/** SimulationTicker exposes native status and accepted observations through this interface. */
public interface CeeSimulationAccess {
    boolean electromagnetism$exchangeEnergy(java.util.UUID branch,double joules,double maximumJoules,boolean commit);
    com.electromagnetism.simulation.SimulationProtocol.PortId electromagnetism$terminal(com.george_vi.electroenergetics.foundation.nodes.InWorldNode node);
    Diagnostic electromagnetism$nativeStatus();
    java.util.Optional<com.electromagnetism.simulation.FaultDomainManager.TickReport> electromagnetism$nativeProgress();
    net.minecraft.nbt.CompoundTag electromagnetism$saveNative();
    void electromagnetism$restoreNative(net.minecraft.nbt.CompoundTag state);
    void electromagnetism$closeNative();
    java.util.OptionalDouble electromagnetism$displayCurrent(java.util.UUID branch);
    java.util.Optional<com.electromagnetism.simulation.SimulationProtocol.Reading> electromagnetism$reading(java.util.UUID branch);
    java.util.Optional<com.electromagnetism.simulation.SimulationProtocol.Reading> electromagnetism$meterReading(net.minecraft.world.item.ItemStack stack);

    com.electromagnetism.simulation.SimulationCoordinator.Frame electromagnetism$captureInputs();

    /** Capture diagnostics on the server thread without submitting a solve. */
    CeeInputInventory electromagnetism$inspectInputs();
}
