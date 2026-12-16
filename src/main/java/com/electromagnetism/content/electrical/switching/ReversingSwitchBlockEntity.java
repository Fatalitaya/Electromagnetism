package com.electromagnetism.content.electrical.switching;

import com.george_vi.electroenergetics.content.cut_off_switch.CutOffSwitchBlock;
import com.george_vi.electroenergetics.devices.device.DevicesSavedData;
import com.simibubi.create.content.kinetics.base.KineticBlockEntity;
import com.simibubi.create.content.kinetics.transmission.sequencer.SequencerInstructions;
import net.minecraft.core.BlockPos;
import net.minecraft.core.HolderLookup;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.server.level.ServerLevel;
import net.minecraft.sounds.SoundEvents;
import net.minecraft.sounds.SoundSource;
import net.minecraft.world.level.block.entity.BlockEntityType;
import net.minecraft.world.level.block.state.BlockState;

public class ReversingSwitchBlockEntity extends KineticBlockEntity {
    private double travelDegrees;
    private double remainingDegrees = -1;

    public ReversingSwitchBlockEntity(BlockEntityType<?> type, BlockPos pos, BlockState state) {
        super(type, pos, state);
    }

    @Override
    public void onSpeedChanged(float previousSpeed) {
        super.onSpeedChanged(previousSpeed);
        // Valve handles and sequenced gearshifts round their running time up to whole ticks.
        remainingDegrees = sequenceContext != null && sequenceContext.instruction() == SequencerInstructions.TURN_ANGLE
                ? sequenceContext.getEffectiveValue(getTheoreticalSpeed()) : -1;
    }

    @Override
    public void tick() {
        super.tick();
        if (!(level instanceof ServerLevel server) || isRemoved()) return;
        double step = convertToAngular(getSpeed());
        if (step == 0 || remainingDegrees == 0) return;
        if (remainingDegrees > 0) {
            step = Math.copySign(Math.min(Math.abs(step), remainingDegrees), step);
            remainingDegrees -= Math.abs(step);
        }
        // Reversing a partial turn unwinds it. Keep the signed remainder across stops and saves.
        travelDegrees += step;
        setChanged();
        int turns = (int) ((Math.abs(travelDegrees) + 1e-5) / 90);
        if (turns == 0) return;
        travelDegrees -= Math.copySign(90.0 * turns, travelDegrees);
        if (Math.abs(travelDegrees) < 1e-5) travelDegrees = 0;
        if ((turns & 1) == 0) return;

        var next = getBlockState().cycle(CutOffSwitchBlock.CLOSED);
        if (!server.setBlockAndUpdate(worldPosition, next)) return;
        boolean closed = next.getValue(CutOffSwitchBlock.CLOSED);
        server.playSound(null, worldPosition, SoundEvents.LEVER_CLICK, SoundSource.BLOCKS,
                0.15f, closed ? 1.1f : 0.9f);
        var device = DevicesSavedData.load(server).getDevice(worldPosition, ReversingSwitchDevice.class);
        if (device != null) {
            device.closed = closed;
            device.update();
        }
    }

    @Override
    protected void write(CompoundTag tag, HolderLookup.Provider registries, boolean clientPacket) {
        super.write(tag, registries, clientPacket);
        tag.putDouble("TravelDegrees", travelDegrees);
        tag.putDouble("RemainingDegrees", remainingDegrees);
    }

    @Override
    protected void read(CompoundTag tag, HolderLookup.Provider registries, boolean clientPacket) {
        super.read(tag, registries, clientPacket);
        travelDegrees = tag.getDouble("TravelDegrees");
        remainingDegrees = tag.contains("RemainingDegrees") ? tag.getDouble("RemainingDegrees") : -1;
    }
}
