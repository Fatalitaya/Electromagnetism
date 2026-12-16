package com.electromagnetism.simulation;

import java.util.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** The owner thread retains captured inputs and accepted effects awaiting delivery. */
final class WorldInputHistory {
    static final int MAX_BOUNDARIES=256, MAX_BYTES=16*1024*1024;
    static final int CHECKPOINT_BYTES=MAX_BYTES+5*1024*1024;
    record Entry(double end, SimulationCoordinator.Frame frame, byte[] encoded) {
        int bytes(){return 12+encoded.length;}
    }
    final ArrayDeque<Entry> entries=new ArrayDeque<>();
    int bytes;
    double target, missingStart=-1, missingEnd=-1, excludedSeconds;
    enum PauseKind { NONE, UNSUPPORTED, FULL, FAILURE, MISSING_INPUT, DELIVERY }

    record Pause(PauseKind kind, String detail) {
        static final Pause NONE = new Pause(PauseKind.NONE, "");

        // The history wire format stores only the original diagnostic text.
        static Pause restore(String detail) {
            if (detail.isEmpty()) return NONE;
            if (detail.startsWith("Unsupported world input: ")) return new Pause(PauseKind.UNSUPPORTED, detail);
            if (detail.equals("World input history is full")) return new Pause(PauseKind.FULL, detail);
            return new Pause(PauseKind.FAILURE, detail);
        }
    }

    private Pause pause = Pause.NONE;
    boolean paused() { return pause.kind() != PauseKind.NONE; }
    boolean pausedFor(PauseKind kind) { return pause.kind() == kind; }
    String pauseReason() { return pause.detail(); }
    void pause(PauseKind kind, String detail) { pause = new Pause(kind, detail); }
    void clearPause() { pause = Pause.NONE; }
    Observations awaitingEffects;

    SimulationCoordinator.Frame restoreBoundary(Snapshot snapshot, byte[] inputHistory, boolean tickBoundary,
                                                boolean worldRestore, boolean blockingWorld, WorldEffectDelivery delivery) {
        target = snapshot.acceptedTime();
        if (inputHistory == null) return null;
        SimulationCoordinator.Frame installed;
        if (tickBoundary) {
            var boundary = AcceptedWorldBoundary.decode(inputHistory, snapshot.revision(), target);
            installed = boundary.installed();
            awaitingEffects = boundary.awaitingEffects();
            delivery.restore(boundary);
        } else if (worldRestore) {
            installed = restoreAcceptedPrefix(inputHistory);
        } else {
            installed = restore(inputHistory, snapshot.acceptedTime(), true, blockingWorld);
        }
        if (worldRestore && installed == null && snapshot.acceptedTime() > 0)
            throw new IllegalArgumentException("Input history omits an installed boundary");
        if (awaitingEffects != null && (installed == null
                || !awaitingEffects.accepted().revision().equals(snapshot.revision())
                || awaitingEffects.accepted().end() != snapshot.acceptedTime()))
            throw new IllegalArgumentException("Pending effects revision differs from native checkpoint");
        return installed;
    }

    double nextTarget() {
        var head = entries.getFirst();
        // Retain every captured input boundary. Identical passive inputs may advance together,
        // while audio, probes and mechanical recipients keep tick-sized windows.
        double target=head.end();
        if(head.frame().waveforms().isEmpty() && head.frame().branches().stream().noneMatch(b->
                Set.of("audio_source","broadcast_transmitter","radio_transmitter","carrier_mixer","shaft_boundary","ac_shaft","field_shaft","field_ac_shaft").contains(b.model()))) {
            int count=0;
            for(var entry:entries) {
                if(++count>4 || !entry.frame().equals(head.frame()))break;
                target=entry.end();
            }
        }
        return target;
    }

    void resumeMissing(SimulationCoordinator.Frame live, boolean pending) {
        if (!live.blockers().isEmpty()) {
            throw new IllegalStateException(
                    "Resolve unsupported world inputs before resuming"
            );
        }

        if (pending) {
            throw new IllegalStateException(
                    "Complete the in-flight native task before resuming"
            );
        }

        if (awaitingEffects != null) {
            throw new IllegalStateException(
                    "Resolve retained world effects before resuming missing inputs"
            );
        }

        if (missingStart < 0 || missingEnd < missingStart) {
            throw new IllegalStateException(
                    "No recoverable missing-input interval"
            );
        }

        resume();
    }

    boolean append(SimulationCoordinator.Frame frame) {
        if(paused() && missingStart<0)missingStart=target;
        return append(frame,target+0.05);
    }
    boolean append(SimulationCoordinator.Frame frame,double end) {
        double start=target;target=end;
        if (missingStart>=0) { missingEnd=target;return false; }
        if(!frame.blockers().isEmpty()) {
            var reason=new StringBuilder("Unsupported world input: ");
            for(var blocker:frame.blockers()) {
                int available=4096-reason.length();if(available<=0)break;
                reason.append(blocker,0,Math.min(blocker.length(),available));if(reason.length()<4094)reason.append("; ");
            }
            pause(PauseKind.UNSUPPORTED, reason.toString());missingStart=start;missingEnd=target;return false;
        }
        final byte[] encoded;
        final int size;
        try {encoded=encodeFrame(frame);size=12+encoded.length;}
        catch (SimulationFailure oversized) {pause(PauseKind.FAILURE, "World input exceeds encoding limit");missingStart=start;missingEnd=target;return false;}
        if(entries.size()==MAX_BOUNDARIES || size>MAX_BYTES-bytes) {
            pause(PauseKind.FULL, "World input history is full");missingStart=start;missingEnd=target;return false;
        }
        entries.addLast(new Entry(target-excludedSeconds,frame,encoded));bytes+=size;return true;
    }
    void consume(double accepted) {
        while(!entries.isEmpty() && accepted>=entries.getFirst().end())bytes-=entries.removeFirst().bytes();
    }
    /**
     * Exclude unaccepted time while retaining committed state and pending effects at their
     * original boundary.
     */
    void expireTick(double accepted) {
        if(awaitingEffects!=null || (paused() && missingStart<0))
            throw new IllegalStateException("Unresolved accepted effects cannot expire with a tick");
        excludedSeconds=Math.max(excludedSeconds,target-accepted);
        entries.clear();bytes=0;
        missingStart=-1;missingEnd=-1;clearPause();
    }
    /** Mark the failed remainder while keeping later captured boundaries. */
    void expireHead(double accepted) {
        if(entries.isEmpty())return;
        var failed=entries.removeFirst();
        bytes-=failed.bytes();
        double skipped=failed.end()-accepted;
        excludedSeconds+=skipped;
        int remaining=entries.size();
        for(int i=0;i<remaining;i++) {
            var entry=entries.removeFirst();
            entries.addLast(new Entry(entry.end()-skipped,entry.frame(),entry.encoded()));
        }
    }
    void removeDestroyed(Set<DeviceId> devices,Set<UUID> branches) {
        var updated=new ArrayDeque<Entry>();int total=0;
        for(var entry:entries) {
            var frame=withoutDestroyed(entry.frame(),devices,branches);byte[] encoded=encodeFrame(frame);int size=12+encoded.length;
            updated.add(new Entry(entry.end(),frame,encoded));total+=size;
        }
        entries.clear();entries.addAll(updated);bytes=total;
    }
    static SimulationCoordinator.Frame withoutDestroyed(SimulationCoordinator.Frame frame,Set<DeviceId> devices,Set<UUID> branches) {
        return new SimulationCoordinator.Frame(frame.devices().stream().filter(d->!devices.contains(d.id())).toList(),
                frame.branches().stream().filter(b->!branches.contains(b.id()) && !devices.contains(b.positive().device())
                        && !devices.contains(b.negative().device()) && b.additionalPorts().stream().noneMatch(p->devices.contains(p.device()))).toList(),
                frame.blockers(),frame.removalDisposition(),frame.waveforms().stream().filter(c->!devices.contains(c.positive().device())
                        && !devices.contains(c.negative().device())).toList(),frame.recipients());
    }
    void resume() {
        if(missingStart>=0)excludedSeconds+=missingEnd-missingStart;
        missingStart=-1;missingEnd=-1;clearPause();
    }
    SimulationCoordinator.Frame restoreAcceptedPrefix(byte[] payload) {
        var reader=new NativeWireCodec.Reader(payload,CHECKPOINT_BYTES);
        // Skip the capture cursors and pause reason. Only the installed frame and pending effects survive.
        for(int i=0;i<4;i++)reader.number();
        reader.string();
        var installed=reader.count(1)==0?null:decodeFrame(reader.blob());
        awaitingEffects=reader.count(1)==0?null:NativeWireCodec.savedObservations(new NativeWireCodec.Reader(reader.blob()));
        return installed;
    }

    byte[] save(SimulationCoordinator.Frame installed) {
        var w=new NativeWireCodec.Writer(CHECKPOINT_BYTES);
        w.number(target).number(excludedSeconds).number(missingStart).number(missingEnd).string(pauseReason());
        w.integer(installed==null?0:1);if(installed!=null)w.blob(encodeFrame(installed));
        w.integer(awaitingEffects==null?0:1);if(awaitingEffects!=null)w.blob(NativeWireCodec.encodeObservations(awaitingEffects));
        w.integer(entries.size());for(var entry:entries)w.number(entry.end()).blob(entry.encoded());
        return w.bytes();
    }
    SimulationCoordinator.Frame restore(byte[] payload,double accepted) {return restore(payload,accepted,true);}
    SimulationCoordinator.Frame restore(byte[] payload,double accepted,boolean requireInstalled) {
        return restore(payload,accepted,requireInstalled,false);
    }
    SimulationCoordinator.Frame restore(byte[] payload,double accepted,boolean requireInstalled,boolean worldTicks) {
        var r=new NativeWireCodec.Reader(payload,CHECKPOINT_BYTES);
        double restoredTarget=r.number(),excluded=r.number(),start=r.number(),end=r.number();String reason=r.string();
        int hasInstalled=r.count(1);var installed=hasInstalled==0?null:decodeFrame(r.blob());
        var effects=r.count(1)==0?null:NativeWireCodec.savedObservations(new NativeWireCodec.Reader(r.blob()));
        int count=r.count(MAX_BOUNDARIES),total=0;double cursor=accepted;
        var restored=new ArrayDeque<Entry>();
        for(int n=0;n<count;n++) {
            double stop=r.number();byte[] frame=r.blob();total=Math.addExact(total,12+frame.length);
            if(total>MAX_BYTES || stop<=cursor || (!worldTicks && stop-cursor>0.05+1e-9)
                    || (n>0 && Math.abs(stop-cursor-0.05)>1e-9))throw new IllegalArgumentException("Invalid historical input interval");
            restored.add(new Entry(stop,decodeFrame(frame),frame));cursor=stop;
        }
        r.finish();
        if(restoredTarget<0 || excluded<0 || excluded>restoredTarget || cursor>restoredTarget-excluded+1e-9
                || (start==-1)!=(end==-1) || (start!=-1 && (start<0 || end<start || end!=restoredTarget || reason.isEmpty())))
            throw new IllegalArgumentException("Invalid input history cursor");
        boolean initialGap=worldTicks && restored.isEmpty() && start>=0 && cursor<start-excluded;
        if((!initialGap && Math.abs(cursor-((start>=0?start:restoredTarget)-excluded))>1e-9) || (requireInstalled && accepted>0 && installed==null))
            throw new IllegalArgumentException("Input history omits an uncaptured interval or installed boundary");
        if(effects!=null && (effects.accepted().end()!=accepted || installed==null))
            throw new IllegalArgumentException("Invalid pending world effects");
        entries.clear();entries.addAll(restored);bytes=total;target=restoredTarget;excludedSeconds=excluded;
        missingStart=start;missingEnd=end;pause = Pause.restore(reason);awaitingEffects=effects;return installed;
    }
    @jdk.jfr.Name("electromagnetism.InputEncoding")
    @jdk.jfr.Label("Electrical input history encoding")
    static final class Encoding extends jdk.jfr.Event {
        @jdk.jfr.DataAmount int bytes;
    }
    static byte[] encodeFrame(SimulationCoordinator.Frame frame) {
        var timing=new Encoding();
        timing.begin();
        var w=new NativeWireCodec.Writer();w.integer(frame.removalDisposition().ordinal());
        w.integer(frame.devices().size());for(var d:frame.devices()) {
            w.uuid(d.id().instance()).longInteger(d.id().generation()).string(d.model());
            ports(w,d.ports());parameters(w,d.parameters());
        }
        w.integer(~frame.branches().size());for(var b:frame.branches()) {
            w.uuid(b.id()).port(b.positive()).port(b.negative()).string(b.model());
            parameters(w,b.parameters());ports(w,b.additionalPorts());
            if (b.audio()!=null) {
                w.number(b.audio().audioStart());
                for (double sample : b.audio().samples()) w.number(sample);
            }
        }
        w.integer(frame.blockers().size());for(var blocker:frame.blockers())w.string(blocker);
        w.integer(~frame.waveforms().size());for(var c:frame.waveforms())w.uuid(c.channel()).port(c.positive()).port(c.negative()).integer(c.purpose().ordinal());
        frame.recipients().encode(w);
        byte[] encoded=w.bytes();
        timing.bytes=encoded.length;
        timing.commit();
        return encoded;
    }
    static SimulationCoordinator.Frame decodeFrame(byte[] bytes) {
        var r=new NativeWireCodec.Reader(bytes);int removal=r.count(RemovalDisposition.values().length-1);
        var devices=new ArrayList<DeviceInput>();int count=r.count(4096);
        for(int n=0;n<count;n++)devices.add(new DeviceInput(new DeviceId(r.uuid(),r.longInteger()),r.string(),ports(r),parameters(r)));
        var branches=new ArrayList<Branch>();int branchHeader=r.integer();
        boolean audioWindows=branchHeader<0;
        count=audioWindows ? ~branchHeader : branchHeader;
        if (count>MAX_BRANCHES) throw new IllegalArgumentException("Historical branch limit exceeded");
        for(int n=0;n<count;n++) {
            var id=r.uuid(); var positive=r.port(); var negative=r.port(); var model=r.string();
            var parameters=parameters(r); var extra=ports(r);
            IntervalValue audio=null;
            if (audioWindows && audioModel(model)) {
                double start=r.number(); var samples=new double[800];
                for(int j=0;j<samples.length;j++) samples[j]=r.number();
                audio=new IntervalValue(id,positive.device(),samples,start,null);
            }
            branches.add(new Branch(id,positive,negative,model,parameters,extra,audio));
        }
        var blockers=new ArrayList<String>();count=r.count(4096);for(int n=0;n<count;n++)blockers.add(r.string());
        var waves=new ArrayList<WaveformChannel>();int header=r.integer();
        boolean typed=header<0;
        count=typed ? ~header : header;
        if (count>32) throw new IllegalArgumentException("Waveform channel limit exceeded");
        for(int n=0;n<count;n++) {
            var id=r.uuid(); var positive=r.port(); var negative=r.port();
            var purpose=typed ? ChannelPurpose.values()[r.count(1)] : NativeWireCodec.legacyMeter(id)
                    ? ChannelPurpose.TERMINAL_DIFFERENCE : ChannelPurpose.WAVEFORM;
            waves.add(new WaveformChannel(id,positive,negative,purpose));
        }
        var recipients=WorldRecipients.decode(r);r.finish();
        // Validate domain identities and references even for blocked captures.
        if(blockers.isEmpty())new Topology(new Revision(new UUID(0,0),0,0,0),devices,branches,RemovalDisposition.values()[removal]);
        return new SimulationCoordinator.Frame(devices,branches,blockers,RemovalDisposition.values()[removal],waves,recipients);
    }
    private static void ports(NativeWireCodec.Writer w,List<PortId> ports) {
        w.integer(ports.size());for(var port:ports)w.port(port);
    }
    private static List<PortId> ports(NativeWireCodec.Reader r) {
        int count=r.count(4096);var ports=new ArrayList<PortId>();for(int n=0;n<count;n++)ports.add(r.port());return ports;
    }
    private static void parameters(NativeWireCodec.Writer w,Map<String,Double> parameters) {
        w.integer(parameters.size());new TreeMap<>(parameters).forEach((key,value)->w.string(key).number(value));
    }
    private static Map<String,Double> parameters(NativeWireCodec.Reader r) {
        int count=r.count(4096);var parameters=new HashMap<String,Double>();
        for(int n=0;n<count;n++)if(parameters.put(r.string(),r.number())!=null)throw new IllegalArgumentException("Duplicate parameter");
        return parameters;
    }
}
