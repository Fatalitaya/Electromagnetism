package com.electromagnetism.integration.cee;

import com.electromagnetism.simulation.SimulationProtocol.Diagnostic;

/** SimulationTicker exposes native status and accepted observations through this interface. */
public interface CeeSimulationAccess {
    boolean electromagnetism$exchangeEnergy(java.util.UUID branch,double joules,double maximumJoules,boolean commit);
    com.electromagnetism.simulation.SimulationProtocol.PortId electromagnetism$terminal(com.george_vi.electroenergetics.foundation.nodes.InWorldNode node);
    Diagnostic electromagnetism$nativeStatus();
    java.util.Optional<com.electromagnetism.simulation.FaultDomainManager.TickReport> electromagnetism$nativeProgress();
    net.minecraft.nbt.Tag electromagnetism$saveNative();
    void electromagnetism$restoreNative(net.minecraft.nbt.Tag state);
    void electromagnetism$prepareNative();
    void electromagnetism$closeNative();
    java.util.OptionalDouble electromagnetism$displayCurrent(java.util.UUID branch);
    java.util.Optional<com.electromagnetism.simulation.SimulationProtocol.Reading> electromagnetism$reading(java.util.UUID branch);
    java.util.Optional<com.electromagnetism.simulation.SimulationProtocol.Reading> electromagnetism$meterReading(net.minecraft.world.item.ItemStack stack);

    com.electromagnetism.simulation.SimulationCoordinator.Frame electromagnetism$captureInputs();

    record ProtectionDelivery(java.util.UUID session, com.electromagnetism.simulation.SimulationProtocol.ProtectionEvent event,
                              double boundarySeconds, com.electromagnetism.simulation.SimulationProtocol.EffectOutcome outcome) {}
    java.util.List<ProtectionDelivery> electromagnetism$protectionDeliveries();
    java.util.Optional<java.util.UUID> electromagnetism$solvingDomain(java.util.UUID branch);

    /** Capture diagnostics on the server thread without submitting a solve. */
    CeeInputInventory electromagnetism$inspectInputs();
}
