package com.electromagnetism.simulation;

import java.util.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Current layout of a captured frame at the accepted physical boundary. */
final class WorldFrameCodec {
    @jdk.jfr.Name("electromagnetism.InputEncoding")
    @jdk.jfr.Label("Electrical frame encoding")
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
        w.integer(frame.branches().size());for(var b:frame.branches()) {
            w.uuid(b.id()).port(b.positive()).port(b.negative()).string(b.model());
            parameters(w,b.parameters());ports(w,b.additionalPorts());
            if (b.audio()!=null) {
                w.number(b.audio().audioStart());
                for (double sample : b.audio().samples()) w.number(sample);
            }
        }
        w.integer(frame.blockers().size());for(var blocker:frame.blockers())w.string(blocker);
        w.integer(frame.waveforms().size());for(var c:frame.waveforms())w.uuid(c.channel()).port(c.positive()).port(c.negative()).integer(c.purpose().ordinal());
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
        var branches=new ArrayList<Branch>();count=r.count(MAX_BRANCHES);
        for(int n=0;n<count;n++) {
            var id=r.uuid(); var positive=r.port(); var negative=r.port(); var model=r.string();
            var parameters=parameters(r); var extra=ports(r);
            IntervalValue audio=null;
            if (audioModel(model)) {
                double start=r.number(); var samples=new double[800];
                for(int j=0;j<samples.length;j++) samples[j]=r.number();
                audio=new IntervalValue(id,positive.device(),samples,start,null);
            }
            branches.add(new Branch(id,positive,negative,model,parameters,extra,audio));
        }
        var blockers=new ArrayList<String>();count=r.count(4096);for(int n=0;n<count;n++)blockers.add(r.string());
        var waves=new ArrayList<WaveformChannel>();count=r.count(32);
        for(int n=0;n<count;n++) {
            var id=r.uuid(); var positive=r.port(); var negative=r.port();
            var purpose=ChannelPurpose.values()[r.count(ChannelPurpose.values().length-1)];
            waves.add(new WaveformChannel(id,positive,negative,purpose));
        }
        var recipients=WorldRecipients.decode(r);r.finish();
        // Validate domain identities and references even for blocked captures.
        NativeWireCodec.compile(new Topology(new Revision(new UUID(0,0),0,0,0),devices,branches,RemovalDisposition.values()[removal]));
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
