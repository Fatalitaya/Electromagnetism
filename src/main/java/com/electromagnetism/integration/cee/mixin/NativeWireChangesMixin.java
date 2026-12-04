package com.electromagnetism.integration.cee.mixin;

import com.electromagnetism.integration.cee.nativebridge.CircuitChanges;
import com.george_vi.electroenergetics.simulation.infrastructure.WireSimulationState;
import net.minecraft.world.level.Level;
import com.george_vi.electroenergetics.foundation.nodes.InWorldNodeConnection;
import com.george_vi.electroenergetics.simulation.infrastructure.WireData;
import com.george_vi.electroenergetics.simulation.infrastructure.ConnectionEntry;
import org.spongepowered.asm.mixin.*;
import org.spongepowered.asm.mixin.injection.*;
import org.spongepowered.asm.mixin.injection.callback.*;

@Mixin(value = WireSimulationState.class, remap = false)
public abstract class NativeWireChangesMixin {
    @Shadow @Final public Level level;

    @Inject(method = "onReloadConfigs", at = @At("RETURN"))
    private void electromagnetism$configChanged(CallbackInfo ci) {
        CircuitChanges.invalidate(level);
    }

    @Inject(method = {"addCatenaryConnection", "onNodeChange",
            "rebuild", "removeCutsFrom", "removeCut", "relocateCut"}, at = @At("RETURN"))
    private void electromagnetism$wireChanged(CallbackInfo ci) {
        CircuitChanges.wireChanged(level);
    }

    @Inject(method = "createCut", at = @At("RETURN"))
    private void electromagnetism$geometryChanged(CallbackInfoReturnable<?> cir) {
        CircuitChanges.wireChanged(level);
    }

    @Inject(method = "addConnection", at = @At("RETURN"))
    private void electromagnetism$connected(InWorldNodeConnection link, WireData wire, boolean update, CallbackInfo ci) {
        CircuitChanges.wireChanged(level,link);
    }

    @Inject(method = "removeConnection", at = @At("RETURN"))
    private void electromagnetism$disconnected(InWorldNodeConnection link, CallbackInfoReturnable<ConnectionEntry> cir) {
        if (cir.getReturnValue()!=null) CircuitChanges.wireChanged(level,link);
    }

    @Inject(method = "relocateConnection", at = @At("RETURN"))
    private void electromagnetism$relocated(InWorldNodeConnection link, WireData wire, CallbackInfoReturnable<Boolean> cir) {
        if (cir.getReturnValue()) CircuitChanges.wireChanged(level,link);
    }
}
