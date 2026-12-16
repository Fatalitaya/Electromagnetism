package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.BranchIds;
import com.electromagnetism.integration.cee.device.NativeFuseHolder;
import com.electromagnetism.integration.cee.device.NativeLamp;
import com.electromagnetism.integration.cee.display.NativeBulbDisplay;

import com.electromagnetism.content.thermal.heater.HeatingCoilDevice;
import com.electromagnetism.simulation.SimulationProtocol.ProtectionEvent;
import com.electromagnetism.simulation.SimulationProtocol;
import com.george_vi.electroenergetics.CEEBlocks;
import com.george_vi.electroenergetics.content.bulb.BulbBlock;
import com.george_vi.electroenergetics.content.bulb.BulbDevice;
import com.george_vi.electroenergetics.content.fuse.FuseBlock;
import com.george_vi.electroenergetics.content.fuse.FuseBlockEntity;
import com.george_vi.electroenergetics.content.fuse.FuseDevice;
import com.george_vi.electroenergetics.content.relay.RelayDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import net.minecraft.sounds.SoundEvents;
import net.minecraft.sounds.SoundSource;
import static com.electromagnetism.integration.cee.BranchIds.branchId;

final class DeviceProtection {
    private DeviceProtection() {}

    static boolean ownsBlock(InfrastructureSavedData infrastructure, SimulatedDevice device) {
        var state=infrastructure.level.getBlockState(device.pos);
        return infrastructure.deviceSD.getDevice(device.pos)==device
                && state.getBlock() instanceof com.george_vi.electroenergetics.devices.device.DeviceBlock<?> block
                && block.getDevice()==device.type;
    }

    static boolean appliesToPart(SimulatedDevice device) {
        return device instanceof NativeFuseHolder || device instanceof NativeLamp || device instanceof HeatingCoilDevice
                || device instanceof BulbDevice || device instanceof FuseDevice;
    }

    static boolean apply(InfrastructureSavedData infrastructure, SimulatedDevice device, ProtectionEvent event) {
        if(device instanceof NativeFuseHolder holder) {
            var owned=holder.electromagnetism$slots().stream().filter(part->event.branch().equals(BranchIds.fuseSlot(device, part.identity())))
                    .findFirst();
            if(owned.isEmpty())return false;
            holder.electromagnetism$slotBurn(owned.get().identity());
        }
        else if(device instanceof NativeLamp lamp) {
            if (!event.branch().equals(branchId(device,"bulb/"+lamp.nativeBulbIdentity())))return false;
            if (!lamp.isBurned())lamp.acceptNativeBurn(event);
        }
        else if(device instanceof HeatingCoilDevice heater)heater.acceptNativeBurn(event);
        else if(device instanceof BulbDevice bulb) {
            bulb.destroyed=true;
            var state=infrastructure.level.getBlockState(device.pos);
            if(state.getBlock() instanceof BulbBlock)
                infrastructure.level.setBlockAndUpdate(device.pos,CEEBlocks.BROKEN_BULB.get().withPropertiesOf(state).setValue(BulbBlock.LIGHT,0));
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeBulbDisplay display)display.electromagnetism$setNativeLight(0,false);
        }
        else if(device instanceof FuseDevice fuse) {
            burnFuse(infrastructure,fuse);
        }
        else return false;
        infrastructure.deviceSD.setDirty();
        return true;
    }

    static void switchRelay(InfrastructureSavedData infrastructure,
                            RelayDevice relay, ProtectionEvent event) {
        relay.closed=event.action()==SimulationProtocol.EventAction.ENERGIZE;
        if(relay.behaviour!=null)relay.behaviour.isClosed=relay.closed^relay.inverted;
        infrastructure.level.playSound(null,relay.pos,SoundEvents.LEVER_CLICK,SoundSource.BLOCKS,0.1f,relay.closed?1.0f:0.8f);
        infrastructure.deviceSD.setDirty();
    }

    static void destroy(InfrastructureSavedData sd, SimulatedDevice device) {
        if (!sd.level.destroyBlock(device.pos,true))
            throw new IllegalStateException("Protection could not destroy block at "+device.pos);
        if (sd.deviceSD.getDevice(device.pos)==device) sd.deviceSD.removeDevice(device.pos);
    }

    private static void burnFuse(InfrastructureSavedData infrastructure, FuseDevice fuse) {
        fuse.isBroken=true;
        var state=infrastructure.level.getBlockState(fuse.pos);
        if(state.getBlock() instanceof FuseBlock) {
            infrastructure.level.setBlockAndUpdate(fuse.pos,CEEBlocks.BROKEN_FUSE.get().withPropertiesOf(state));
            if(infrastructure.level.getBlockEntity(fuse.pos) instanceof FuseBlockEntity be) {
                be.setAmperage=fuse.setAmperage;be.setChanged();be.sendData();
            }
        }
        infrastructure.deviceSD.setDirty();
    }

}
