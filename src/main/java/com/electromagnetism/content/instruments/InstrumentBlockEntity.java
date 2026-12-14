package com.electromagnetism.content.instruments;

import com.electromagnetism.core.signal.*;
import com.simibubi.create.foundation.blockEntity.SmartBlockEntity;
import com.simibubi.create.foundation.blockEntity.behaviour.BlockEntityBehaviour;
import net.minecraft.core.*;
import net.minecraft.server.level.ServerLevel;
import net.minecraft.world.level.block.entity.BlockEntityType;
import net.minecraft.world.level.block.state.BlockState;
import java.util.*;

/** Keep instrument history in memory and send it to nearby subscribed players. */
public class InstrumentBlockEntity extends SmartBlockEntity implements com.electromagnetism.integration.cee.CeeWaveformConsumer {
    @Override public void onLoad() {
        super.onLoad();
        if (level instanceof ServerLevel server && getBlockState().getBlock() instanceof RadioBlock radio) {
            // Reuse CEE's placement tick to register missing terminals on existing radios.
            server.scheduleTick(worldPosition, radio, 1);
        }
    }

    private WaveformBuffer waveform=new WaveformBuffer(1024);
    private UUID epoch=UUID.randomUUID();
    private record Cursor(UUID lease,double through) {}
    private final Map<UUID,Cursor> sentThrough=new HashMap<>();
    private final ScopeNetworking.Rotation observers = new ScopeNetworking.Rotation();
    private double evictedThrough = -1;
    private final ScopeNetworking.Rotation audioRotation = new ScopeNetworking.Rotation();
    private final Set<UUID> playbackRecipients = new HashSet<>();
    private UUID playbackInstance;
    private static final class AudioDelivery {
        double through=-1;
        final Map<UUID,Double> listeners=new HashMap<>();
    }
    // Keep cursors for all 32 possible channels at a boundary so delivery can be retried.
    private final LinkedHashMap<UUID,AudioDelivery> audioChannels=new LinkedHashMap<>(32,0.75f,true);
    private boolean nativeAvailable;
    private boolean audioInputAvailable;
    public void audioInput(boolean available){if(audioInputAvailable!=available){audioInputAvailable=available;sendData();}}
    @Override protected void write(net.minecraft.nbt.CompoundTag tag,HolderLookup.Provider registry,boolean packet){super.write(tag,registry,packet);if(packet)tag.putBoolean("NativeAudioInput",audioInputAvailable);
        else if(!audioChannels.isEmpty()){
            var channels=new net.minecraft.nbt.ListTag();
            audioChannels.forEach((id,audio)->{
                var channel=new net.minecraft.nbt.CompoundTag();
                channel.putUUID("Channel",id);
                channel.putDouble("Through",audio.through);
                var listeners=new net.minecraft.nbt.CompoundTag();
                audio.listeners.forEach((player,end)->listeners.putDouble(player.toString(),end));
                channel.put("Listeners",listeners);
                channels.add(channel);
            });
            tag.put("AudioDelivery",channels);
        }
    }
    @Override protected void read(net.minecraft.nbt.CompoundTag tag,HolderLookup.Provider registry,boolean packet){super.read(tag,registry,packet);if(packet)audioInputAvailable=tag.getBoolean("NativeAudioInput");
        else {
            audioChannels.clear();
            for(var entry:tag.getList("AudioDelivery",net.minecraft.nbt.Tag.TAG_COMPOUND)){
                var channel=(net.minecraft.nbt.CompoundTag)entry;
                var audio=new AudioDelivery();
                audio.through=channel.getDouble("Through");
                var listeners=channel.getCompound("Listeners");
                for(String key:listeners.getAllKeys())audio.listeners.put(UUID.fromString(key),listeners.getDouble(key));
                audioChannels.put(channel.getUUID("Channel"),audio);
            }
        }
    }
    private long receivedAtGameTick=Long.MIN_VALUE;
    public InstrumentBlockEntity(BlockEntityType<?> type,BlockPos pos,BlockState state) { super(type,pos,state); }
    @Override public void addBehaviours(List<BlockEntityBehaviour> behaviours) {}
    public UUID observationEpoch() { return epoch; }
    @Override public void invalidate() {
        if (level instanceof ServerLevel) nativeUnavailable();
        super.invalidate();
    }
    private void resetObservations() { waveform=new WaveformBuffer(1024);evictedThrough=-1;epoch=UUID.randomUUID();sentThrough.clear(); }
    @Override public void electromagnetism$publishWaveform(com.electromagnetism.simulation.SimulationProtocol.Waveform frame) {
        if (!(level instanceof ServerLevel server) || !server.getServer().isSameThread())
            throw new IllegalStateException("Waveform publication requires the server thread");
        if (frame.samples().size() > 1024) throw new IllegalArgumentException("Waveform batch exceeds subscription limit");
        /* Radio disabled.
        if(getBlockState().getBlock() instanceof RadioBlock radio && !radio.transmitter() && !frame.samples().isEmpty()){
            var audio=audioChannels.computeIfAbsent(frame.channel(),id->new AudioDelivery());
            if(audioChannels.size()>32)audioChannels.pollFirstEntry();
            double end=frame.samples().getLast().time();
            if(end>audio.through){
                setChanged();
                var instance=frame.positive().device().instance();
                if (playbackInstance!=null && !playbackInstance.equals(instance)) stopPlayback(server);
                playbackInstance=instance;
                AudioNetworking.output(server,worldPosition,frame,audio.through,audio.listeners,audioRotation,playbackRecipients);
                audio.through=end;
                audio.listeners.clear();
            }
        }
        */
        nativeAvailable=true;
        if (!epoch.equals(frame.channel())) sentThrough.clear();
        var samples=new ArrayList<>(frame.samples().stream().map(sample -> new WaveformBuffer.Sample(
                sample.time(), sample.value(), WaveformBuffer.Quality.valueOf(sample.quality().name()))).toList());
        if(frame.droppedSamples()>0 && !samples.isEmpty()) {
            var first=samples.getFirst();samples.set(0,new WaveformBuffer.Sample(first.timeSeconds(),OptionalDouble.empty(),WaveformBuffer.Quality.MISSING));
        }
        receive(frame.channel(), samples);
        sendObservations(server.getGameTime());
    }
    public void nativeUnavailable() {
        if(!nativeAvailable)return;
        nativeAvailable=false;resetObservations();
        if(level instanceof ServerLevel server) {
            stopPlayback(server);
            for(var player:server.players()) {
                if(ScopeNetworking.subscribed(player,worldPosition,server.getGameTime()))
                    ScopeNetworking.send(player,new ScopeNetworking.Frame(worldPosition,epoch,List.of()));
            }
        }
    }
    private void stopPlayback(ServerLevel server) {
        if (playbackInstance==null) return;
        // AudioNetworking.stopOutput(server,worldPosition,playbackInstance,playbackRecipients);
        playbackRecipients.clear();
        playbackInstance=null;
    }

    private void sendObservations(long tick) {
        if (level instanceof ServerLevel server) {
            var snapshot=waveform.snapshot();
            var eligible = server.players().stream().filter(p -> ScopeNetworking.subscribed(p,worldPosition,tick)).toList();
            sentThrough.keySet().retainAll(eligible.stream().map(p -> p.getUUID()).toList());
            for (var player : eligible) {
                var lease=ScopeNetworking.lease(player);
                var prior=sentThrough.get(player.getUUID());
                if (prior==null || !prior.lease().equals(lease))
                    sentThrough.put(player.getUUID(),new Cursor(lease,evictedThrough));
            }
            for (var player : observers.select(eligible)) {
                var cursor=sentThrough.get(player.getUUID());
                double after=cursor.through();
                var pending = new ArrayList<>(snapshot.stream().filter(sample -> sample.timeSeconds() > after).toList());
                if (after < evictedThrough && !pending.isEmpty())
                    pending.set(0,new WaveformBuffer.Sample(pending.getFirst().timeSeconds(),OptionalDouble.empty(),WaveformBuffer.Quality.MISSING));
                int limit = ScopeNetworking.Frame.MAX_SAMPLES;
                for (int start = 0; start < pending.size(); start += limit) {
                    var batch = pending.subList(start, Math.min(start + limit, pending.size()));
                    ScopeNetworking.send(player, new ScopeNetworking.Frame(worldPosition, epoch, batch));
                    sentThrough.put(player.getUUID(), new Cursor(cursor.lease(),batch.getLast().timeSeconds()));
                }
            }

        }
    }
    public List<WaveformBuffer.Sample> samples() { return waveform.snapshot(); }
    public boolean observationsStale() {
        return receivedAtGameTick==Long.MIN_VALUE || level==null || level.getGameTime()-receivedAtGameTick>5 || waveform.snapshot().isEmpty();
    }
    public void receive(UUID nextEpoch,List<WaveformBuffer.Sample> samples) {
        if(!epoch.equals(nextEpoch)) { waveform=new WaveformBuffer(1024);evictedThrough=-1;epoch=nextEpoch; }
        var existing=waveform.snapshot();double last=existing.isEmpty()?-1:existing.getLast().timeSeconds();
        int appended = 0;
        for(var s:samples) if(s.timeSeconds()>last) {
            waveform.append(s);appended++;last=s.timeSeconds();
            if(level!=null)receivedAtGameTick=level.getGameTime();
        }
        int evicted = existing.size() + appended - 1024;
        if (evicted > 0) evictedThrough = existing.get(evicted - 1).timeSeconds();
    }
}
