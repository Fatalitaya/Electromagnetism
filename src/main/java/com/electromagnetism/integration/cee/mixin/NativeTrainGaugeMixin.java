package com.electromagnetism.integration.cee.mixin;

import com.george_vi.electroenergetics.content.gauge.ElectricGaugeMovementBehaviour;
import com.simibubi.create.content.contraptions.behaviour.MovementContext;
import org.spongepowered.asm.mixin.*;
import org.spongepowered.asm.mixin.injection.*;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

/** Hide the needle when a train sample is missing so a valid zero remains distinguishable. */
@Mixin(value=ElectricGaugeMovementBehaviour.class,remap=false)
public abstract class NativeTrainGaugeMixin {
    @Shadow @Final private boolean voltmeter;
    @Inject(method="tick",at=@At("HEAD"),cancellable=true)
    private void electromagnetism$tick(MovementContext context,CallbackInfo ci){
        ci.cancel();double value=Double.NaN;
        var circuit = com.electromagnetism.integration.cee.moving.MovingCircuit.of(context.contraption);
        value = circuit.gauge(context.localPos, voltmeter);
        boolean available=Double.isFinite(value);context.data.putBoolean("NativeAvailable",available);
        // The dial assumes a 3 kV bank and 5 Ω armature, giving 600 A at stall.
        float target=available?(float)Math.clamp(Math.abs(value)/(voltmeter?3000:600),0,1):0;
        float previous=context.data.contains("Initialized")?context.data.getFloat("DialState"):target;
        if(!Float.isFinite(previous))previous=target;
        context.data.putFloat("PrevDialState",previous);context.data.putFloat("DialState",previous+(target-previous)*0.25f);
        context.data.putFloat("DialTarget",target);context.data.putBoolean("Initialized",true);
    }
    @Inject(method="renderInContraption",at=@At("HEAD"),cancellable=true)
    private void electromagnetism$missing(MovementContext context,com.simibubi.create.foundation.virtualWorld.VirtualRenderWorld world,com.simibubi.create.content.contraptions.render.ContraptionMatrices matrices,net.minecraft.client.renderer.MultiBufferSource buffer,CallbackInfo ci){if(!context.data.getBoolean("NativeAvailable"))ci.cancel();}
}
