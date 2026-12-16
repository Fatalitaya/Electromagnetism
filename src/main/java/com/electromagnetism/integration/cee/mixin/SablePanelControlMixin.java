package com.electromagnetism.integration.cee.mixin;

import com.george_vi.electroenergetics.content.electrical_panel.special_interaction.*;
import dev.ryanhcode.sable.companion.SableCompanion;
import net.minecraft.server.level.ServerPlayer;
import net.minecraft.world.phys.Vec3;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Redirect;

@Mixin(value = AnalogPanelAttachmentChangeStatePacket.class, remap = false)
public abstract class SablePanelControlMixin {
    @Redirect(method = "handle(Lnet/minecraft/server/level/ServerPlayer;)V", at = @At(value = "INVOKE",
            target = "Lnet/minecraft/server/level/ServerPlayer;distanceToSqr(Lnet/minecraft/world/phys/Vec3;)D"))
    private double electromagnetism$panelDistance(ServerPlayer player, Vec3 center) {
        return SableCompanion.INSTANCE.distanceSquaredWithSubLevels(player.level(), player.position(), center);
    }
}
