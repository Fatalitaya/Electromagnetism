package com.electromagnetism.integration.cee.mixin;

import com.electromagnetism.integration.cee.nativebridge.CircuitChanges;
import net.minecraft.core.BlockPos;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.level.chunk.LevelChunk;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfoReturnable;

@Mixin(LevelChunk.class)
public abstract class NativeBlockChangesMixin {
    @Inject(method = "setBlockState", at = @At("RETURN"))
    private void electromagnetism$blockChanged(BlockPos pos, BlockState state, boolean moving,
                                              CallbackInfoReturnable<BlockState> result) {
        var previous = result.getReturnValue();
        if (previous == null || previous == state) return;
        var level = ((LevelChunk)(Object)this).getLevel();
        if (!level.isClientSide()) CircuitChanges.blockChanged(level,pos,previous.getBlock()!=state.getBlock());
    }
}
