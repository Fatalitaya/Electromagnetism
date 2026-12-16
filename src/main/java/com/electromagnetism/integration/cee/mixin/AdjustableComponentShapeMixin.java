package com.electromagnetism.integration.cee.mixin;

import com.electromagnetism.content.electronics.ComponentPackage;
import com.george_vi.electroenergetics.content.electronic_components.capacitor.CapacitorBlock;
import com.george_vi.electroenergetics.content.electronic_components.inductor.InductorBlock;
import com.george_vi.electroenergetics.content.electronic_components.resistor.ResistorBlock;
import net.minecraft.core.BlockPos;
import net.minecraft.world.level.BlockGetter;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.phys.shapes.CollisionContext;
import net.minecraft.world.phys.shapes.VoxelShape;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfoReturnable;

@Mixin(value = {CapacitorBlock.class, InductorBlock.class, ResistorBlock.class}, remap = false)
public abstract class AdjustableComponentShapeMixin {
    @Inject(method = "getShape", at = @At("HEAD"), cancellable = true)
    private void electromagnetism$packageShape(BlockState state, BlockGetter level, BlockPos pos,
                                               CollisionContext context, CallbackInfoReturnable<VoxelShape> cir) {
        if (state.getBlock() instanceof ResistorBlock resistor && resistor.creative) return;
        var housing = state.getBlock() instanceof ResistorBlock
                ? ComponentPackage.ADJUSTABLE_RESISTOR : ComponentPackage.ADJUSTABLE_STORAGE;
        cir.setReturnValue(housing.shape(state));
    }
}
