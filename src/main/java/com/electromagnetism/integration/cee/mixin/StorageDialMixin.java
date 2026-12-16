package com.electromagnetism.integration.cee.mixin;

import net.createmod.catnip.math.VecHelper;
import net.minecraft.world.phys.Vec3;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfoReturnable;

@Mixin(targets = {
        "com.george_vi.electroenergetics.content.electronic_components.inductor.InductorBlockEntity$ValueBox",
        "com.george_vi.electroenergetics.content.electronic_components.capacitor.CapacitorBlockEntity$ValueBox"
}, remap = false)
public abstract class StorageDialMixin {
    @Inject(method = "getSouthLocation", at = @At("HEAD"), cancellable = true)
    private void electromagnetism$dialPosition(CallbackInfoReturnable<Vec3> cir) {
        cir.setReturnValue(VecHelper.voxelSpace(8, 8, 8));
    }
}
