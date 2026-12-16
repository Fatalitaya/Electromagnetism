package com.electromagnetism.integration.cee.moving;

import com.electromagnetism.ElectromagnetismMod;
import com.electromagnetism.platform.ClientHooks;
import com.simibubi.create.content.contraptions.AbstractContraptionEntity;
import net.minecraft.core.BlockPos;
import net.minecraft.network.RegistryFriendlyByteBuf;
import net.minecraft.network.chat.Component;
import net.minecraft.network.chat.ComponentSerialization;
import net.minecraft.network.codec.StreamCodec;
import net.minecraft.network.protocol.common.custom.CustomPacketPayload;
import net.minecraft.server.level.ServerPlayer;
import net.neoforged.neoforge.network.event.RegisterPayloadHandlersEvent;
import java.util.UUID;

public final class MovingControls {
    private MovingControls() {}

    public record View(int entity, BlockPos pos, UUID owner, String kind, Component settings, String reading,
                       boolean open) implements CustomPacketPayload {
        public static final Type<View> TYPE = new Type<>(ElectromagnetismMod.rl("moving_view"));
        static final StreamCodec<RegistryFriendlyByteBuf, View> CODEC = StreamCodec.of((b, p) -> {
            b.writeVarInt(p.entity); b.writeBlockPos(p.pos); b.writeUUID(p.owner);
            b.writeUtf(p.kind); ComponentSerialization.STREAM_CODEC.encode(b, p.settings); b.writeUtf(p.reading); b.writeBoolean(p.open);
        }, b -> new View(b.readVarInt(), b.readBlockPos(), b.readUUID(), b.readUtf(), ComponentSerialization.STREAM_CODEC.decode(b), b.readUtf(), b.readBoolean()));
        @Override public Type<View> type() { return TYPE; }
    }

    public record Action(int entity, BlockPos pos, UUID owner, int action) implements CustomPacketPayload {
        public static final Type<Action> TYPE = new Type<>(ElectromagnetismMod.rl("moving_control"));
        static final StreamCodec<RegistryFriendlyByteBuf, Action> CODEC = StreamCodec.of((b, p) -> {
            b.writeVarInt(p.entity); b.writeBlockPos(p.pos); b.writeUUID(p.owner); b.writeVarInt(p.action);
        }, b -> new Action(b.readVarInt(), b.readBlockPos(), b.readUUID(), b.readVarInt()));
        @Override public Type<Action> type() { return TYPE; }
    }

    public record Gauge(int entity, BlockPos pos, double volts, double amps) implements CustomPacketPayload {
        public static final Type<Gauge> TYPE = new Type<>(ElectromagnetismMod.rl("moving_gauge"));
        static final StreamCodec<RegistryFriendlyByteBuf, Gauge> CODEC = StreamCodec.of((b, p) -> {
            b.writeVarInt(p.entity); b.writeBlockPos(p.pos); b.writeDouble(p.volts); b.writeDouble(p.amps);
        }, b -> new Gauge(b.readVarInt(), b.readBlockPos(), b.readDouble(), b.readDouble()));
        @Override public Type<Gauge> type() { return TYPE; }
    }

    public record Removed(int entity, BlockPos pos, UUID branch, boolean device) implements CustomPacketPayload {
        public static final Type<Removed> TYPE = new Type<>(ElectromagnetismMod.rl("moving_removed"));
        static final StreamCodec<RegistryFriendlyByteBuf, Removed> CODEC = StreamCodec.of((b, p) -> {
            b.writeVarInt(p.entity); b.writeBlockPos(p.pos); b.writeUUID(p.branch); b.writeBoolean(p.device);
        }, b -> new Removed(b.readVarInt(), b.readBlockPos(), b.readUUID(), b.readBoolean()));
        @Override public Type<Removed> type() { return TYPE; }
    }

    public static void register(RegisterPayloadHandlersEvent event) {
        var registrar = event.registrar(net.neoforged.fml.ModList.get().getModContainerById(ElectromagnetismMod.ID)
                .orElseThrow().getModInfo().getVersion().toString());
        registrar.playToClient(View.TYPE, View.CODEC, (view, context) ->
                context.enqueueWork(() -> ClientHooks.movingDevice.accept(view)));
        registrar.playToClient(Gauge.TYPE, Gauge.CODEC, (gauge, context) -> context.enqueueWork(() -> {
            if (context.player().level().getEntity(gauge.entity) instanceof AbstractContraptionEntity entity
                    && entity.getContraption() != null)
                MovingCircuit.of(entity.getContraption()).updateGauge(gauge);
        }));
        registrar.playToClient(Removed.TYPE, Removed.CODEC, (change, context) -> context.enqueueWork(() -> {
            if (context.player().level().getEntity(change.entity) instanceof AbstractContraptionEntity entity
                    && entity.getContraption() != null)
                MovingCircuit.of(entity.getContraption()).remove(change);
        }));
        registrar.playToServer(Action.TYPE, Action.CODEC, (action, context) -> context.enqueueWork(() -> {
            if (!(context.player() instanceof ServerPlayer player) || player.isSpectator()
                    || !(player.level().getEntity(action.entity) instanceof AbstractContraptionEntity entity)
                    || !entity.isAlive() || entity.getContraption() == null) return;
            var body = entity.getContraption();
            if (!(body.getInteractors().get(action.pos) instanceof MovingInteraction)
                    || !MovingInteraction.inReach(player, entity.toGlobalVector(action.pos.getCenter(), 1))) return;
            MovingCircuit.of(body).control(player, entity, action);
        }));
    }
}
