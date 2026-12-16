package com.electromagnetism.integration.cee.mixin;

import com.george_vi.electroenergetics.content.electrical_panel.special_interaction.*;
import dev.ryanhcode.sable.companion.SableCompanion;
import net.minecraft.client.player.LocalPlayer;
import net.minecraft.world.phys.Vec3;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Redirect;

@Mixin(value = {AnalogLeverHoldInteraction.class, SteeringWheelHoldInteraction.class}, remap = false)
public abstract class SablePanelHoldMixin {
    @Redirect(method = "isStillActive", at = @At(value = "INVOKE",
            target = "Lnet/minecraft/client/player/LocalPlayer;distanceToSqr(Lnet/minecraft/world/phys/Vec3;)D"))
    private double electromagnetism$panelDistance(LocalPlayer player, Vec3 center) {
        return SableCompanion.INSTANCE.distanceSquaredWithSubLevels(player.level(), player.position(), center);
    }
}
