package com.electromagnetism.integration.cee.device;

import com.electromagnetism.integration.cee.NativeEnergyMeter;
import com.electromagnetism.integration.cee.display.NativePanelIndicator;

import com.electromagnetism.simulation.SimulationProtocol.*;
import com.george_vi.electroenergetics.content.electrical_panel.ElectricalPanelDevice;
import com.george_vi.electroenergetics.content.electrical_panel.attachments.*;
import com.george_vi.electroenergetics.content.electrical_panel.special_interaction.*;
import com.george_vi.electroenergetics.foundation.nodes.InWorldNode;
import java.nio.charset.StandardCharsets;
import java.util.*;
import java.util.function.Consumer;
import java.util.function.Function;
import com.electromagnetism.integration.cee.display.RmsDisplayWindow;

/** The panel owns the external ports. Each attachment owns its internal branches. */
public final class NativePanels {
    private final Map<UUID,Consumer<Reading>> consumers=new HashMap<>();
    private final Map<UUID,java.util.function.BooleanSupplier> destruction=new HashMap<>();
    private final Map<DeviceId,List<Runnable>> invalidators=new HashMap<>();
    private final Map<UUID,GaugePanelAttachment> gauges = new HashMap<>();
    public void begin(){gauges.clear();consumers.clear();destruction.clear();invalidators.clear();}
    public void invalidate(){invalidators.values().forEach(list->list.forEach(Runnable::run));}
    public void invalidate(Set<DeviceId> owners){owners.forEach(id->invalidators.getOrDefault(id,List.of()).forEach(Runnable::run));}
    public void accept(Reading reading,Function<Reading,RmsDisplayWindow.Sample> displaySample) {
        var gauge=gauges.get(reading.branch());
        if(gauge!=null) {
            var sample=displaySample.apply(reading);
            if(sample!=null && sample.end()==reading.windowEnd()) {
                gauge.value=gauge.voltmeter?sample.voltage():sample.current();
                gauge.sendData();
            }
        }
        var sink=consumers.get(reading.branch());if(sink!=null)sink.accept(reading);
    }
    public boolean owns(UUID branch){return destruction.containsKey(branch);}
    public boolean destroy(UUID branch){var effect=destruction.get(branch);return effect!=null && effect.getAsBoolean();}
    private static UUID branch(PanelAttachment part,String role){return UUID.nameUUIDFromBytes((((NativePanelPart)part).electromagnetism$partId()+"/"+role).getBytes(StandardCharsets.UTF_8));}
    public static boolean destroyAttachment(ElectricalPanelDevice panel, UUID branch) {
        for (int slot=0;slot<panel.attachments.length;slot++) {
            var part=panel.attachments[slot];
            if (part==null || !branch(part,"main").equals(branch)) continue;
            if (part instanceof MCBPanelAttachment breaker) {
                breaker.isClosed=false;
                ((NativePanelPart)part).electromagnetism$renewElectricalIdentity();
            } else {
                part.onRemoved(null);
                panel.attachments[slot]=null;
            }
            part.sendData();
            return true;
        }
        return false;
    }
    // Reserve three free ends per slot outside the exposed panel node range.
    private static PortId freeEnd(DeviceId id, int slot, int pole, List<PortId> terminals) {
        var end = new PortId(id, Integer.MAX_VALUE - 3 * slot - pole);
        terminals.add(end);
        return end;
    }

    private static Map<String,Double> contact(double rated){
        double cooling=0.001*rated*rated/100;
        return Map.of("ambientOhms",0.001,"coefficientPerKelvin",0.0,"heatCapacityJoulesPerKelvin",cooling,
                "conductanceWattsPerKelvin",cooling,"ambientKelvin",293.15,"tripKelvin",393.15);
    }
    public void capture(ElectricalPanelDevice panel,DeviceId id,List<DeviceInput> devices,Map<InWorldNode,PortId> ports,List<Branch> branches) {
        var terminals=new ArrayList<PortId>();
        var identities=new HashSet<UUID>();
        for(int slot=0;slot<panel.attachments.length;slot++) {
            var part=panel.attachments[slot];if(part==null)continue;
            var identity=(NativePanelPart)part;
            if(!identity.electromagnetism$partProblem().isEmpty())throw new IllegalArgumentException(identity.electromagnetism$partProblem());
            if(!identities.add(identity.electromagnetism$partId()))throw new IllegalArgumentException("Duplicate panel attachment identity at "+panel.pos);
            var p=new ArrayList<PortId>();
            for(var node:part.nodes) {
                if(!node.sourcePos().equals(panel.pos))throw new IllegalArgumentException("Foreign panel attachment port");
                var port=new PortId(id,node.id());p.add(port);
                if(ports.putIfAbsent(node,port)!=null)throw new IllegalArgumentException("Overlapping panel attachment ports at "+panel.pos);
                terminals.add(port);
            }
            UUID main=branch(part,"main");
            destruction.put(main,()->destroyAttachment(panel,main));
            int firstBranch=branches.size();
            if(part instanceof GaugePanelAttachment gauge) {
                requirePorts(p,2);branches.add(new Branch(main,p.get(0),p.get(1),"thermal_fuse",NativeProtection.gauge(gauge.voltmeter)));
                gauges.put(main,gauge);
                invalidators.computeIfAbsent(id,key->new ArrayList<>()).add(()->{gauge.value=Double.NaN;gauge.sendData();});
            } else if(part instanceof IndicatorBulbPanelAttachment) {
                requirePorts(p,2);branches.add(new Branch(main,p.get(0),p.get(1),"thermal_fuse",NativeProtection.indicator()));
                consumers.put(main,r->((NativePanelIndicator)part).electromagnetism$light((float)Math.min(1,r.rmsVoltage()/70)));
                invalidators.computeIfAbsent(id,key->new ArrayList<>()).add(()->((NativePanelIndicator)part).electromagnetism$light(0));
            } else if(part instanceof CutOffSwitchPanelAttachment cutoff) {
                requirePorts(p,2);branches.add(new Branch(main,p.get(0),cutoff.isClosed ? p.get(1) : freeEnd(id, slot, 0, terminals),"thermal_fuse",contact(100)));
            } else if(part instanceof EStopPanelAttachment stop) {
                requirePorts(p,2);branches.add(new Branch(main,p.get(0),stop.isClosed ? p.get(1) : freeEnd(id, slot, 0, terminals),"thermal_fuse",contact(100)));
            } else if(part instanceof MomentarySwitchPanelAttachment button) {
                requirePorts(p,2);branches.add(new Branch(main,p.get(0),button.closedTicks>0 ? p.get(1) : freeEnd(id, slot, 0, terminals),"thermal_fuse",contact(100)));
            } else if(part instanceof MCBPanelAttachment breaker) {
                requirePorts(p,2);if(breaker.setAmperage<=0)throw new IllegalArgumentException("Panel breaker rating must be positive");
                branches.add(new Branch(main,p.get(0),breaker.isClosed ? p.get(1) : freeEnd(id, slot, 0, terminals),"thermal_fuse",contact(breaker.setAmperage)));
            } else if(part instanceof BaseEnergyMeterAttachment meter) {
                var counter=(NativeEnergyMeter)meter;
                if(!counter.electromagnetism$counterProblem().isEmpty())throw new IllegalArgumentException(counter.electromagnetism$counterProblem());
                boolean three=part instanceof TriPolarEnergyMeterAttachment;
                requirePorts(p,three?6:4);
                double resistance = 0.001;
                var legs=new ArrayList<UUID>();
                int count=three?2:1,reference=three?4:3;
                for(int leg=0;leg<count;leg++) {
                    int input=three?(leg==0?3:5):2,output=three?(leg==0?0:2):0;
                    UUID meterId=branch(part,"counter/"+counter.electromagnetism$counterIdentity()+"/"+leg);legs.add(meterId);
                    // Sense the free end when disconnected to avoid comparing floating islands.
                    var end = meter.disconnected ? freeEnd(id, slot, leg, terminals) : p.get(output);
                    var sense = meter.disconnected ? end : p.get(reference);
                    branches.add(new Branch(meterId,p.get(input),sense,"wattmeter_contact",Map.of("resistanceOhms",resistance),List.of(end)));
                }
                branches.add(new Branch(main,p.get(reference),meter.disconnected ? freeEnd(id, slot, 2, terminals) : p.get(1),"resistor",Map.of("resistanceOhms",resistance)));
                var accepted=new HashMap<UUID,Reading>();
                Consumer<Reading> consume=r->{
                    accepted.put(r.branch(),r);if(accepted.size()!=legs.size())return;
                    double watts=0,joules=0;
                    for(var value:accepted.values()) {
                        if(value.windowStart()!=r.windowStart() || value.windowEnd()!=r.windowEnd())return;
                        watts+=value.activePower();joules+=value.totalAbsorbedEnergy()-value.totalReturnedEnergy();
                    }
                    meter.activePower=watts;meter.totalEnergy=joules/3_600_000;meter.sendData();
                };
                for(var leg:legs)consumers.put(leg,consume);
                invalidators.computeIfAbsent(id,key->new ArrayList<>()).add(()->{meter.activePower=Double.NaN;meter.sendData();});
            } else if(!(part instanceof AnalogLeverPanelAttachment || part instanceof SteeringWheelPanelAttachment
                    || part instanceof AltitudeSensorPanelAttachment || part instanceof VelocitySensorPanelAttachment)) {
                throw new IllegalArgumentException("Missing native panel attachment adapter: "+part.type);
            }
            if(!(part instanceof MCBPanelAttachment)) {
                boolean damage=com.george_vi.electroenergetics.config.CEEConfigs.server().componentDamage.get();
                for(int i=firstBranch;i<branches.size();i++)branches.set(i,NativeProtection.destructive(branches.get(i),damage));
            }
        }
        devices.add(new DeviceInput(id,"ports",terminals,Map.of()));
    }
    private static void requirePorts(List<PortId> ports,int count){if(ports.size()!=count)throw new IllegalArgumentException("Unexpected panel attachment terminal count");}
}
