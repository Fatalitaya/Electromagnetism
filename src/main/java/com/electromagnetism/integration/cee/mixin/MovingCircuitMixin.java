package com.electromagnetism.integration.cee.mixin;

import com.electromagnetism.integration.cee.moving.*;
import com.simibubi.create.content.contraptions.Contraption;
import com.simibubi.create.content.contraptions.StructureTransform;
import net.minecraft.core.BlockPos;
import net.minecraft.core.HolderLookup;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.server.level.ServerLevel;
import net.minecraft.world.level.Level;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.Unique;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.*;

@Mixin(value = Contraption.class, remap = false)
public abstract class MovingCircuitMixin implements CircuitCarrier {
    @Unique private final MovingCircuit electromagnetism$mobile = new MovingCircuit();

    @Override
    public MovingCircuit electromagnetism$circuit() {
        return electromagnetism$mobile;
    }

    @Inject(method = "removeBlocksFromWorld", at = @At("HEAD"))
    private void electromagnetism$assemble(Level world, BlockPos offset, CallbackInfo ci) {
        if (world instanceof ServerLevel server) {
            var body = (Contraption) (Object) this;
            electromagnetism$mobile.assemble(server, body, body.anchor.offset(offset));
        }
    }

    @Inject(method = "addBlocksToWorld", at = @At("RETURN"))
    private void electromagnetism$place(Level world, StructureTransform transform, CallbackInfo ci) {
        if (world instanceof ServerLevel server)
            electromagnetism$mobile.place(server, (Contraption) (Object) this, transform);
    }

    @Inject(method = "writeNBT", at = @At("RETURN"))
    private void electromagnetism$save(HolderLookup.Provider registries, boolean spawnPacket,
                                       CallbackInfoReturnable<CompoundTag> cir) {
        electromagnetism$mobile.write(cir.getReturnValue(), spawnPacket);
    }

    @Inject(method = "readNBT", at = @At("RETURN"))
    private void electromagnetism$load(Level world, CompoundTag nbt, boolean spawnData, CallbackInfo ci) {
        electromagnetism$mobile.read(nbt, world.isClientSide);
        MovingInteraction.restore((Contraption) (Object) this);
    }
}
