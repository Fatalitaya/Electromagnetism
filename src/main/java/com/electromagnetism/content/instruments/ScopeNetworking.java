package com.electromagnetism.content.instruments;

import com.electromagnetism.ElectromagnetismMod;
import com.electromagnetism.core.signal.WaveformBuffer;
import net.minecraft.core.BlockPos;
import net.minecraft.network.RegistryFriendlyByteBuf;
import net.minecraft.network.codec.StreamCodec;
import net.minecraft.network.protocol.common.custom.CustomPacketPayload;
import net.minecraft.server.level.ServerPlayer;
import net.neoforged.neoforge.network.PacketDistributor;
import net.neoforged.neoforge.network.event.RegisterPayloadHandlersEvent;
import java.util.*;

/**
 * Each observer renews a subscription to one instrument. Subscriptions only access loaded world
 * objects.
 */
public final class ScopeNetworking {
    private ScopeNetworking() {}
    private static double distanceSquared(net.minecraft.world.entity.player.Player player, BlockPos pos) {
        return dev.ryanhcode.sable.companion.SableCompanion.INSTANCE
                .distanceSquaredWithSubLevels(player.level(), player.position(), pos.getCenter());
    }
    private record Subscription(BlockPos pos,net.minecraft.resources.ResourceKey<net.minecraft.world.level.Level> dimension,long expires,UUID lease) {}
    private static final Map<UUID,Subscription> SUBSCRIPTIONS=new HashMap<>();
    public static boolean subscribed(ServerPlayer player,BlockPos pos,long tick) {
        var sub=SUBSCRIPTIONS.get(player.getUUID());
        if(sub!=null && (sub.expires()<tick || !sub.dimension().equals(player.level().dimension())
                || distanceSquared(player,sub.pos())>64)) { SUBSCRIPTIONS.remove(player.getUUID()); return false; }
        return sub!=null && sub.pos().equals(pos) && sub.dimension().equals(player.level().dimension()) && distanceSquared(player,pos)<=64;
    }
    static UUID lease(ServerPlayer player) { return SUBSCRIPTIONS.get(player.getUUID()).lease(); }
    /** The queue retains its head when subscribers join or leave between deliveries. */
    static final class Rotation {
        private final LinkedHashSet<UUID> waiting = new LinkedHashSet<>();
        List<ServerPlayer> select(List<ServerPlayer> eligible) {
            var players = new LinkedHashMap<UUID,ServerPlayer>();
            for (var player : eligible) players.put(player.getUUID(), player);
            waiting.retainAll(players.keySet());
            waiting.addAll(players.keySet());
            var result = new ArrayList<ServerPlayer>();
            int count = Math.min(16, waiting.size());
            for (int j = 0; j < count; j++) {
                var id = waiting.removeFirst();
                result.add(players.get(id));
                waiting.addLast(id);
            }
            return result;
        }
    }
    public record Request(BlockPos pos,boolean active) implements CustomPacketPayload {
        public Request(BlockPos pos){this(pos,true);}
        public static final Type<Request> TYPE=new Type<>(ElectromagnetismMod.rl("scope_request"));
        public static final StreamCodec<RegistryFriendlyByteBuf,Request> CODEC=StreamCodec.of((b,p)->{b.writeBlockPos(p.pos());b.writeBoolean(p.active());}, b->new Request(b.readBlockPos(),b.readBoolean()));
        @Override public Type<Request> type() { return TYPE; }
    }
    public record Frame(BlockPos pos,UUID epoch,List<WaveformBuffer.Sample> samples) implements CustomPacketPayload {
        static final int MAX_SAMPLES = 256;
        public Frame { samples=List.copyOf(samples); if(samples.size()>MAX_SAMPLES) throw new IllegalArgumentException("Scope packet budget"); }
        public static final Type<Frame> TYPE=new Type<>(ElectromagnetismMod.rl("scope_frame"));
        public static final StreamCodec<RegistryFriendlyByteBuf,Frame> CODEC=StreamCodec.of((b,p)-> {
            b.writeBlockPos(p.pos());b.writeUUID(p.epoch());b.writeVarInt(p.samples().size());
            for(var s:p.samples()) { b.writeDouble(s.timeSeconds());b.writeByte(s.quality().ordinal());if(s.value().isPresent()) b.writeDouble(s.value().getAsDouble()); }
        },b-> {
            var pos=b.readBlockPos();var epoch=b.readUUID();int count=b.readVarInt();
            if(count<0||count>MAX_SAMPLES) throw new IllegalArgumentException("Scope frame too large");
            var samples=new ArrayList<WaveformBuffer.Sample>(count);
            for(int i=0;i<count;i++) {
                double time=b.readDouble();int q=b.readUnsignedByte();
                if(q>=WaveformBuffer.Quality.values().length) throw new IllegalArgumentException("Bad scope quality");
                var quality=WaveformBuffer.Quality.values()[q];
                samples.add(new WaveformBuffer.Sample(time,quality.hasValue()?OptionalDouble.of(b.readDouble()):OptionalDouble.empty(),quality));
            }
            return new Frame(pos,epoch,samples);
        });
        @Override public Type<Frame> type() { return TYPE; }
    }
    public record GeneratorControl(BlockPos pos, int action) implements CustomPacketPayload {
        public static final Type<GeneratorControl> TYPE = new Type<>(ElectromagnetismMod.rl("generator_control"));
        public static final StreamCodec<RegistryFriendlyByteBuf,GeneratorControl> CODEC = StreamCodec.of((b,p)-> { b.writeBlockPos(p.pos()); b.writeByte(p.action()); }, b->new GeneratorControl(b.readBlockPos(),b.readUnsignedByte()));
        @Override public Type<GeneratorControl> type() { return TYPE; }
    }
    public static void forget(UUID player) { SUBSCRIPTIONS.remove(player); }
    public static void register(RegisterPayloadHandlersEvent event) {
        var registrar=event.registrar(net.neoforged.fml.ModList.get().getModContainerById(ElectromagnetismMod.ID).orElseThrow().getModInfo().getVersion().toString());
        registrar.playToServer(GeneratorControl.TYPE,GeneratorControl.CODEC,(packet,context)->context.enqueueWork(()-> {
            var player=context.player(); var level=player.level();
            if(packet.action()<0 || packet.action()>9 || !level.isLoaded(packet.pos()) || distanceSquared(player,packet.pos())>64 || player.isSpectator()) return;
            if(level.getBlockEntity(packet.pos()) instanceof SignalGeneratorBlockEntity be) be.adjust(packet.action());
        }));
        /* Oscilloscope subscriptions and delivery disabled.
        registrar.playToServer(Request.TYPE,Request.CODEC,(request,context)->context.enqueueWork(()-> {
            if(!(context.player() instanceof ServerPlayer player)) return;
            var level=player.serverLevel();
            if (!request.active()) {
                var sub=SUBSCRIPTIONS.get(player.getUUID());
                if (sub!=null && sub.pos().equals(request.pos()) && sub.dimension().equals(level.dimension())) forget(player.getUUID());
                return;
            }
            if(!level.isLoaded(request.pos())||distanceSquared(player,request.pos())>64
                    ||!(level.getBlockEntity(request.pos()) instanceof InstrumentBlockEntity)) return;
            long now=level.getGameTime();
            var lease=subscribed(player,request.pos(),now) ? lease(player) : UUID.randomUUID();
            SUBSCRIPTIONS.put(player.getUUID(),new Subscription(request.pos(),level.dimension(),now+40,lease));
        }));
        registrar.playToClient(Frame.TYPE,Frame.CODEC,(frame,context)->context.enqueueWork(()-> {
            var level=context.player().level();
            if(level.isLoaded(frame.pos()) && level.getBlockEntity(frame.pos()) instanceof InstrumentBlockEntity be) be.receive(frame.epoch(),frame.samples());
        }));
        */
    }
    public static void request(BlockPos pos) { PacketDistributor.sendToServer(new Request(pos)); }
    public static void unsubscribe(BlockPos pos) { PacketDistributor.sendToServer(new Request(pos,false)); }
    public static void send(ServerPlayer player,Frame frame) { PacketDistributor.sendToPlayer(player,frame); }
}
