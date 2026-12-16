package com.electromagnetism.integration.cee.mixin;

import com.electromagnetism.integration.cee.moving.MovingCircuit;
import com.mojang.blaze3d.vertex.PoseStack;
import com.simibubi.create.content.contraptions.AbstractContraptionEntity;
import com.simibubi.create.content.contraptions.render.ContraptionEntityRenderer;
import net.minecraft.client.renderer.MultiBufferSource;
import net.minecraft.client.renderer.RenderType;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

@Mixin(value = ContraptionEntityRenderer.class, remap = false)
public abstract class MovingWireRendererMixin {
    @Inject(method = "render(Lcom/simibubi/create/content/contraptions/AbstractContraptionEntity;FFLcom/mojang/blaze3d/vertex/PoseStack;Lnet/minecraft/client/renderer/MultiBufferSource;I)V",
            at = @At("HEAD"))
    private void electromagnetism$render(AbstractContraptionEntity entity, float yaw, float partial,
                                         PoseStack poses, MultiBufferSource buffers, int light, CallbackInfo ci) {
        var body = entity.getContraption();
        if (body == null) return;
        var wires = MovingCircuit.of(body).wires();
        if (wires.isEmpty()) return;
        poses.pushPose();
        try {
            entity.applyLocalTransforms(poses, partial);
            var vertex = buffers.getBuffer(RenderType.lines());
            var pose = poses.last();
            for (var wire : wires) {
                var from = wire.start();
                var delta = wire.end().subtract(from);
                double sag = wire.wire().getSag(delta.length());
                var previous = from;
                for (int step = 1; step <= 16; step++) {
                    double t = step / 16.0;
                    var next = from.add(delta.scale(t)).add(0, -4 * sag * t * (1 - t), 0);
                    var normal = next.subtract(previous).normalize();
                    vertex.addVertex(pose.pose(), (float) previous.x, (float) previous.y, (float) previous.z)
                            .setColor(128, 81, 51, 255).setNormal(pose, (float) normal.x, (float) normal.y, (float) normal.z);
                    vertex.addVertex(pose.pose(), (float) next.x, (float) next.y, (float) next.z)
                            .setColor(128, 81, 51, 255).setNormal(pose, (float) normal.x, (float) normal.y, (float) normal.z);
                    previous = next;
                }
            }
        } finally {
            poses.popPose();
        }
    }
}
