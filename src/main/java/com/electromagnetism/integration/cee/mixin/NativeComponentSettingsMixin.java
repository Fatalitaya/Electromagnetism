package com.electromagnetism.integration.cee.mixin;

import com.electromagnetism.integration.cee.nativebridge.CircuitChanges;
import com.george_vi.electroenergetics.content.creative_battery.CreativeBatteryBlockEntity;
import com.george_vi.electroenergetics.content.electronic_components.capacitor.CapacitorBlockEntity;
import com.george_vi.electroenergetics.content.electronic_components.inductor.InductorBlockEntity;
import net.minecraft.world.level.block.entity.BlockEntity;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

@Mixin(value = {CreativeBatteryBlockEntity.class, CapacitorBlockEntity.class, InductorBlockEntity.class}, remap = false)
public abstract class NativeComponentSettingsMixin {
    @Inject(method = {"updateVoltage", "updateCapacitance", "updateInductance"}, at = @At("RETURN"))
    private void electromagnetism$settingsChanged(CallbackInfo ci) {
        var entity = (BlockEntity)(Object)this;
        CircuitChanges.settingsChanged(entity.getLevel(), entity.getBlockPos());
    }
}
