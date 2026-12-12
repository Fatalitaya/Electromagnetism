package com.electromagnetism.content.electromechanics;

import com.electromagnetism.config.ModConfigs;
import com.electromagnetism.integration.cee.CeeMechanicalSource;
import com.electromagnetism.simulation.ShaftExchange;
import com.electromagnetism.simulation.NativeLinearBridge;
import com.simibubi.create.content.kinetics.base.GeneratingKineticBlockEntity;
import net.minecraft.core.BlockPos;
import net.minecraft.core.HolderLookup;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.world.level.block.entity.BlockEntityType;
import net.minecraft.world.level.block.state.BlockState;

public class AcMotorBlockEntity extends GeneratingKineticBlockEntity implements CeeMechanicalSource {
    private float generatedRpm;
    private float stressCapacity;
    private double[] supplyPhasors;
    private double supplyHertz;
    private boolean reconcileLoadedRotation;

    public AcMotorBlockEntity(BlockEntityType<?> type, BlockPos pos, BlockState state) {
        super(type, pos, state);
    }

    @Override
    public float electromagnetism$shaftSpeedRpm() {
        return isOverStressed() ? 0 : getSpeed();
    }

    @Override
    public float getGeneratedSpeed() {
        return generatedRpm;
    }

    @Override
    public float calculateAddedStressCapacity() {
        return lastCapacityProvided = stressCapacity;
    }

    public void stopElectricalDrive() {
        supplyPhasors = null;
        acceptElectricalDrive(0, new ShaftExchange(0, 0), 0);
    }

    public void acceptSupply(double[] rmsVoltsAndPhases, double hertz) {
        supplyPhasors = rmsVoltsAndPhases.clone();
        supplyHertz = hertz;
    }

    /** All sources on a Create network see its aggregate stress and capacity in SU. */
    public double rotorResistance(double ohms, double selfHenries, double mutualHenries, double farads) {
        if (supplyPhasors == null || getSpeed() == 0 || capacity <= 0 || stressCapacity <= 0) return ohms;
        double load = Math.clamp((double) stress / capacity, 0, 1);
        return NativeLinearBridge.inductionRotorResistance(supplyPhasors, supplyHertz,
                electromagnetism$shaftSpeedRpm() * Math.PI / 30, ohms, selfHenries, mutualHenries, farads, load);
    }

    public void acceptElectricalDrive(double rpm, double torqueNewtonMetres) {
        acceptElectricalDrive(rpm, new ShaftExchange(electromagnetism$shaftSpeedRpm() * Math.PI / 30, torqueNewtonMetres),
                torqueNewtonMetres);
    }

    public void acceptElectricalDrive(double rpm, ShaftExchange shaft, double availableNewtonMetres) {
        float nextCapacity = (float) Math.max(0, availableNewtonMetres * Math.signum(rpm)
                / ModConfigs.server().nativeTorquePerBaseStress.getF());
        float nextRpm = (float) rpm;
        boolean speedChanged = nextRpm != generatedRpm || reconcileLoadedRotation;
        var metrics=com.electromagnetism.integration.cee.world.CircuitMetrics.of(level);
        metrics.shaft(shaft);
        if (!speedChanged && stressCapacity == nextCapacity) return;
        stressCapacity = nextCapacity;
        generatedRpm = nextRpm;
        reconcileLoadedRotation = false;
        if (speedChanged) {updateGeneratedRotation();metrics.rotationUpdated();}
        if (hasNetwork()) {notifyStressCapacityChange(calculateAddedStressCapacity());metrics.capacityUpdated();}
        sendData();
    }

    @Override
    protected void write(CompoundTag tag, HolderLookup.Provider registries, boolean clientPacket) {
        super.write(tag, registries, clientPacket);
        if (clientPacket) {
            tag.putFloat("GeneratedRpm", generatedRpm);
            tag.putFloat("MotorCapacity", stressCapacity);
        }
    }

    @Override
    protected void read(CompoundTag tag, HolderLookup.Provider registries, boolean clientPacket) {
        super.read(tag, registries, clientPacket);
        generatedRpm = clientPacket ? tag.getFloat("GeneratedRpm") : 0;
        stressCapacity = clientPacket ? tag.getFloat("MotorCapacity") : 0;
        // Create restores the shaft and its neighbours together. Reconcile the restored
        // mechanical network when the server delivers or revokes electrical drive.
        if (!clientPacket) reconcileLoadedRotation = true;
    }
}
