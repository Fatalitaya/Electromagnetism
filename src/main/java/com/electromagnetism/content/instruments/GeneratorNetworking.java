package com.electromagnetism.content.instruments;

import com.electromagnetism.ElectromagnetismMod;
import net.minecraft.core.BlockPos;
import net.minecraft.network.RegistryFriendlyByteBuf;
import net.minecraft.network.codec.StreamCodec;
import net.minecraft.network.protocol.common.custom.CustomPacketPayload;
import net.neoforged.neoforge.network.event.RegisterPayloadHandlersEvent;

public final class GeneratorNetworking {
    private GeneratorNetworking() {}
    private static double distanceSquared(net.minecraft.world.entity.player.Player player, BlockPos pos) {
        return dev.ryanhcode.sable.companion.SableCompanion.INSTANCE
                .distanceSquaredWithSubLevels(player.level(), player.position(), pos.getCenter());
    }
    public record GeneratorControl(BlockPos pos, int action) implements CustomPacketPayload {
        public static final Type<GeneratorControl> TYPE = new Type<>(ElectromagnetismMod.rl("generator_control"));
        public static final StreamCodec<RegistryFriendlyByteBuf,GeneratorControl> CODEC = StreamCodec.of((b,p)-> { b.writeBlockPos(p.pos()); b.writeByte(p.action()); }, b->new GeneratorControl(b.readBlockPos(),b.readUnsignedByte()));
        @Override public Type<GeneratorControl> type() { return TYPE; }
    }
    public static void register(RegisterPayloadHandlersEvent event) {
        var registrar=event.registrar(net.neoforged.fml.ModList.get().getModContainerById(ElectromagnetismMod.ID).orElseThrow().getModInfo().getVersion().toString());
        registrar.playToServer(GeneratorControl.TYPE,GeneratorControl.CODEC,(packet,context)->context.enqueueWork(()-> {
            var player=context.player(); var level=player.level();
            if(packet.action()<0 || packet.action()>9 || !level.isLoaded(packet.pos()) || distanceSquared(player,packet.pos())>64 || player.isSpectator()) return;
            if(level.getBlockEntity(packet.pos()) instanceof SignalGeneratorBlockEntity be) be.adjust(packet.action());
        }));
    }
}
