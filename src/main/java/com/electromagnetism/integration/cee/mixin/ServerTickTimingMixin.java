package com.electromagnetism.integration.cee.mixin;

import net.minecraft.server.MinecraftServer;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.Unique;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

/** Measure the complete virtual tickServer call, including integrated server overrides. */
@Mixin(MinecraftServer.class)
public abstract class ServerTickTimingMixin {
    @Unique private long electromagnetism$tickStartedNanos;
    @Unique private long electromagnetism$lastTickNanos;

    @Inject(method = "runServer", at = @At(value = "INVOKE",
            target = "Lnet/minecraft/server/MinecraftServer;tickServer(Ljava/util/function/BooleanSupplier;)V"))
    private void electromagnetism$startTickTiming(CallbackInfo ci) {
        electromagnetism$tickStartedNanos = System.nanoTime();
    }

    @Inject(method = "runServer", at = @At(value = "INVOKE", shift = At.Shift.AFTER,
            target = "Lnet/minecraft/server/MinecraftServer;tickServer(Ljava/util/function/BooleanSupplier;)V"))
    private void electromagnetism$finishTickTiming(CallbackInfo ci) {
        electromagnetism$lastTickNanos = System.nanoTime() - electromagnetism$tickStartedNanos;
    }

    @Unique
    public long electromagnetism$lastServerTickNanos() {
        return electromagnetism$lastTickNanos;
    }
}
