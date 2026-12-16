package com.electromagnetism.content.instruments;

import com.electromagnetism.core.signal.WaveformBuffer;
import com.simibubi.create.foundation.blockEntity.SmartBlockEntity;
import com.simibubi.create.foundation.blockEntity.behaviour.BlockEntityBehaviour;
import net.minecraft.core.*;
import net.minecraft.server.level.ServerLevel;
import net.minecraft.world.level.block.entity.BlockEntityType;
import net.minecraft.world.level.block.state.BlockState;
import java.util.*;

/** Keep recent waveform samples for radio observations and deliver receiver audio. */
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
    private final AudioNetworking.Rotation audioRotation = new AudioNetworking.Rotation();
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
    @Override public void invalidate() {
        if (level instanceof ServerLevel) nativeUnavailable();
        super.invalidate();
    }
    private void resetObservations() { waveform=new WaveformBuffer(1024);epoch=UUID.randomUUID(); }
    @Override public void electromagnetism$publishWaveform(com.electromagnetism.simulation.SimulationProtocol.Waveform frame) {
        if (!(level instanceof ServerLevel server) || !server.getServer().isSameThread())
            throw new IllegalStateException("Waveform publication requires the server thread");
        if (frame.samples().size() > 1024) throw new IllegalArgumentException("Waveform batch exceeds subscription limit");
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
        nativeAvailable=true;
        var samples=new ArrayList<>(frame.samples().stream().map(sample -> new WaveformBuffer.Sample(
                sample.time(), sample.value(), WaveformBuffer.Quality.valueOf(sample.quality().name()))).toList());
        if(frame.droppedSamples()>0 && !samples.isEmpty()) {
            var first=samples.getFirst();samples.set(0,new WaveformBuffer.Sample(first.timeSeconds(),OptionalDouble.empty(),WaveformBuffer.Quality.MISSING));
        }
        receive(frame.channel(), samples);
    }
    public void nativeUnavailable() {
        if(!nativeAvailable)return;
        nativeAvailable=false;resetObservations();
        if(level instanceof ServerLevel server) {
            stopPlayback(server);
        }
    }
    private void stopPlayback(ServerLevel server) {
        if (playbackInstance==null) return;
        AudioNetworking.stopOutput(server,worldPosition,playbackInstance,playbackRecipients);
        playbackRecipients.clear();
        playbackInstance=null;
    }

    public List<WaveformBuffer.Sample> samples() { return waveform.snapshot(); }
    public boolean observationsStale() {
        return receivedAtGameTick==Long.MIN_VALUE || level==null || level.getGameTime()-receivedAtGameTick>5 || waveform.snapshot().isEmpty();
    }
    private void receive(UUID nextEpoch,List<WaveformBuffer.Sample> samples) {
        if(!epoch.equals(nextEpoch)) { waveform=new WaveformBuffer(1024);epoch=nextEpoch; }
        var existing=waveform.snapshot();double last=existing.isEmpty()?-1:existing.getLast().timeSeconds();
        for(var s:samples) if(s.timeSeconds()>last) {
            waveform.append(s);last=s.timeSeconds();
            if(level!=null)receivedAtGameTick=level.getGameTime();
        }
    }
}
