package com.electromagnetism.integration.cee.mixin;

import com.electromagnetism.integration.cee.CeeDeviceIdentity;
import com.electromagnetism.integration.cee.world.CircuitChanges;
import com.electromagnetism.integration.cee.world.NativeSableTransfers;

import com.george_vi.electroenergetics.devices.device.*;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import it.unimi.dsi.fastutil.longs.*;
import net.createmod.catnip.data.Pair;
import net.minecraft.core.BlockPos;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.server.level.ServerLevel;
import org.spongepowered.asm.mixin.*;
import org.spongepowered.asm.mixin.injection.*;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;
import java.util.*;

/**
 * Keep device identity and native stored energy across main-thread transfers. Ordinary deferred
 * initialization still runs.
 */
@Mixin(value=DevicesSavedData.class,remap=false)
public abstract class NativeSableTransfersMixin implements NativeSableTransfers {
    @Shadow @Final public ServerLevel level;
    @Shadow @Final Long2ObjectMap<SimulatedDevice> DEVICES_BY_POS;
    @Shadow List<SimulatedDevice>[] DEVICES_BY_FEATURE_TYPE;
    @Shadow public Deque<Pair<BlockPos,SimulatedDevice>> devicesToAddSable;
    @Shadow public Deque<SimulatedDevice> devicesToInitialize;
    @Unique private String electromagnetism$problem="";
    @Override public String electromagnetism$transferProblem(){return electromagnetism$problem;}
    @Inject(method="tick",at=@At("HEAD"),cancellable=true)
    private void electromagnetism$transfer(CallbackInfo ci) {
        try {electromagnetism$completeTransfers();}
        catch(IllegalArgumentException | IllegalStateException invalid) {
            electromagnetism$problem=invalid.getMessage();
            // Preserve the initialization queue while skipping CEE's device-copy loop.
            var destinations = new HashSet<BlockPos>();
            for (var transfer : devicesToAddSable) destinations.add(transfer.getFirst());
            for (int remaining = devicesToInitialize.size(); remaining > 0; remaining--) {
                var device = devicesToInitialize.removeFirst();
                if (destinations.contains(device.pos)) devicesToInitialize.addLast(device);
                else device.initialize();
            }
            ci.cancel();
        }
    }
    @Override public void electromagnetism$completeTransfers() {
        if(devicesToAddSable.isEmpty())return;
        if(devicesToAddSable.size()>4096)throw new IllegalArgumentException("Sable device transfer exceeds bounded batch");
        var self=(DevicesSavedData)(Object)this;
        var destinations=new HashSet<BlockPos>();var sources=Collections.newSetFromMap(new IdentityHashMap<SimulatedDevice,Boolean>());
        var identities=new HashSet<com.electromagnetism.simulation.SimulationProtocol.DeviceId>();
        var prepared=new ArrayList<SimulatedDevice>();
        var moving=Collections.newSetFromMap(new IdentityHashMap<SimulatedDevice,Boolean>());
        for(var entry:devicesToAddSable)moving.add(entry.getSecond());
        // Construct and validate all successors before replacing the live maps.
        for(var entry:devicesToAddSable) {
            var source=entry.getSecond();var destination=entry.getFirst();
            if(source.level!=level || !sources.add(source) || !destinations.add(destination))throw new IllegalArgumentException("Duplicate or cross-session Sable transfer");
            var identity=(CeeDeviceIdentity)source;
            if(!identity.electromagnetism$identityProblem().isBlank() || !identities.add(identity.electromagnetism$nativeIdentity()))throw new IllegalArgumentException("Invalid Sable source identity");
            if(!level.getChunkSource().hasChunk(destination.getX()>>4,destination.getZ()>>4))throw new IllegalStateException("Sable destination owner is unloaded: "+destination);
            var existing=self.getDevice(destination);
            // Sable places the destination block before CEE transfers the original device.
            // Retire its still-uninitialized placement instance when installing the successor.
            boolean pendingPlacement = existing != null && existing.type == source.type
                    && devicesToInitialize.contains(existing);
            if(existing!=null && !moving.contains(existing) && !pendingPlacement
                    && (existing.type!=source.type || !(existing instanceof CeeDeviceIdentity occupant)
                    || !occupant.electromagnetism$nativeIdentity().equals(identity.electromagnetism$nativeIdentity())))
                throw new IllegalArgumentException("Sable destination is owned by a different device instance: "+destination);
            var data=new CompoundTag();source.write(data);
            var successor=source.type.create(level,destination,self);successor.read(data);
            ((CeeDeviceIdentity)successor).electromagnetism$restoreIdentity(identity.electromagnetism$saveIdentity());
            prepared.add(successor);
        }
        var next=new Long2ObjectOpenHashMap<SimulatedDevice>(DEVICES_BY_POS);
        for(var source:sources)if(next.get(source.pos.asLong())==source)next.remove(source.pos.asLong());
        var retired=Collections.newSetFromMap(new IdentityHashMap<SimulatedDevice,Boolean>());retired.addAll(sources);
        for(var successor:prepared){var old=next.put(successor.pos.asLong(),successor);if(old!=null)retired.add(old);}
        var nextIdentities=new HashSet<com.electromagnetism.simulation.SimulationProtocol.DeviceId>();
        for(var device:next.values()) {
            if(!(device instanceof CeeDeviceIdentity owner) || !owner.electromagnetism$identityProblem().isBlank()
                    || !nextIdentities.add(owner.electromagnetism$nativeIdentity()))
                throw new IllegalArgumentException("Sable transfer would duplicate or invalidate a device identity at "+device.pos);
        }
        // Prepare feature indices before swapping ownership on the main thread.
        var features=new ArrayList<List<SimulatedDevice>>(DEVICES_BY_FEATURE_TYPE.length);
        for(int n=0;n<DEVICES_BY_FEATURE_TYPE.length;n++)features.add(new ArrayList<>());
        for(var device:next.values())for(var feature:DevicesSavedData.getFeatureTypesOf(device))features.get(feature.id).add(device);
        DEVICES_BY_POS.clear();DEVICES_BY_POS.putAll(next);
        for(int n=0;n<DEVICES_BY_FEATURE_TYPE.length;n++)DEVICES_BY_FEATURE_TYPE[n]=features.get(n);
        CircuitChanges.invalidate(level);
        devicesToAddSable.clear();devicesToInitialize.removeIf(retired::contains);
        for(var old:retired)((CeeDeviceIdentity)old).electromagnetism$retireTransferredDevice();
        var infrastructure=InfrastructureSavedData.load(level);
        for(var source:sources)if(!destinations.contains(source.pos))infrastructure.removeNodes(source.pos);
        for (var successor : prepared) {
            successor.update();
            devicesToInitialize.add(successor);
            var state = level.getBlockState(successor.pos);
            if (state.getBlock() instanceof com.george_vi.electroenergetics.foundation.device.ElectricalDeviceBlock<?> block)
                block.ensureNodesExist(level, successor.pos, state);
        }
        electromagnetism$problem="";self.setDirty();infrastructure.setDirty();
    }
}
