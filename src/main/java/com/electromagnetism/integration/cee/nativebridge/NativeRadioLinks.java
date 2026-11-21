package com.electromagnetism.integration.cee.nativebridge;

import com.electromagnetism.content.instruments.*;
import com.electromagnetism.simulation.SimulationProtocol.*;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import java.nio.charset.StandardCharsets;
import java.util.*;

public final class NativeRadioLinks {
    private static Map<String,Double> location(SimulatedDevice device) {
        return new HashMap<>(Map.of("xBlocks",(double)device.pos.getX(),"yBlocks",(double)device.pos.getY(),"zBlocks",(double)device.pos.getZ()));
    }
    private static UUID branch(UUID owner,String role){return UUID.nameUUIDFromBytes((owner+"/radio/"+role).getBytes(StandardCharsets.UTF_8));}
    private static DeviceId identity(SimulatedDevice device){return ((CeeDeviceIdentity)device).electromagnetism$nativeIdentity();}
    private static PortId port(SimulatedDevice device,int terminal){return new PortId(identity(device),terminal);}
    public static void declare(SimulatedDevice device,List<DeviceInput> devices,Map<com.george_vi.electroenergetics.foundation.nodes.InWorldNode,PortId> ports){
        int external=device instanceof RadioDevice radio&&!radio.transmitter?4:2;
        var list=new ArrayList<PortId>();for(int i=0;i<10;i++)list.add(port(device,i));devices.add(new DeviceInput(identity(device),"ports",list,Map.of()));
        for(int i=0;i<external;i++)ports.put(new com.george_vi.electroenergetics.foundation.nodes.InWorldNode(i,device.pos),port(device,i));
    }
    public void capture(InfrastructureSavedData sd,List<Branch> branches,List<WaveformChannel> waveforms,double time){
        var antennas=sd.deviceSD.getDevices().stream().filter(d->d instanceof AntennaDevice).map(d->(AntennaDevice)d).sorted(Comparator.comparing(d->identity(d).instance())).toList();
        for(var antenna:antennas) {
            if(!Double.isFinite(antenna.radiationResistance)||antenna.radiationResistance<=0||!Double.isFinite(antenna.couplingCapacitance)||antenna.couplingCapacitance<=0)throw new IllegalArgumentException("Invalid antenna R/C parameters");
            branches.add(new Branch(CeeNativeWorld.branchId(antenna,"coupling"),port(antenna,0),port(antenna,4),"capacitor",Map.of("capacitanceFarads",antenna.couplingCapacitance)));
            // A floating external terminal still needs a defined DC bias.
            branches.add(new Branch(CeeNativeWorld.branchId(antenna,"bleed"),port(antenna,0),port(antenna,4),"resistor",Map.of("resistanceOhms",1e9)));
            var parameters=location(antenna);
            parameters.put("resistanceOhms",antenna.radiationResistance);
            branches.add(new Branch(CeeNativeWorld.branchId(antenna,"main"),port(antenna,4),port(antenna,1),"broadcast_antenna",parameters));
        }
        for(var device:sd.deviceSD.getDevices())if(device instanceof RadioDevice radio) {
            if(!Double.isFinite(radio.carrierHz)||radio.carrierHz<100||radio.carrierHz>20000)throw new IllegalArgumentException("Radio carrier outside 100–20000 Hz");
            UUID owner=identity(device).instance();
            if(radio.transmitter) {
                var microphone=sd.deviceSD.getDevices().stream().filter(d->d instanceof MicrophoneDevice&&d.pos.distSqr(radio.pos)<=16).map(d->(MicrophoneDevice)d).min(Comparator.comparingDouble((MicrophoneDevice d)->d.pos.distSqr(radio.pos)).thenComparing(d->identity(d).instance())).orElse(null);
                var parameters=location(device);
                if(microphone!=null)parameters.putAll(AudioNetworking.input(sd.level,microphone,time));
                else {parameters.put("startSeconds",time);parameters.put("sampleSeconds",1.0/16000);parameters.put("peakVolts",1.0);parameters.put("resistanceOhms",600.0);for(int n=0;n<800;n++)parameters.put("sample"+n,0.0);}
                parameters.put("frequencyHz",radio.carrierHz);
                branches.add(new Branch(CeeNativeWorld.branchId(device,"main"),port(device,0),port(device,1),"broadcast_transmitter",parameters));
            } else {
                branches.add(new Branch(CeeNativeWorld.branchId(device,"standby"),port(device,0),port(device,1),"resistor",Map.of("resistanceOhms",10000.0)));
                var parameters=location(device);
                parameters.put("frequencyHz",radio.carrierHz);
                branches.add(new Branch(CeeNativeWorld.branchId(device,"main"),port(device,6),port(device,3),"broadcast_receiver",parameters));
                branches.add(new Branch(branch(owner,"audio/r"),port(device,6),port(device,7),"resistor",Map.of("resistanceOhms",600.0)));
                branches.add(new Branch(branch(owner,"audio/c"),port(device,7),port(device,3),"capacitor",Map.of("capacitanceFarads",1/(2*Math.PI*2000*600))));
                branches.add(new Branch(branch(owner,"audio/dc-block"),port(device,7),port(device,2),"capacitor",Map.of("capacitanceFarads",1e-5)));
                branches.add(new Branch(branch(owner,"audio/load"),port(device,2),port(device,3),"resistor",Map.of("resistanceOhms",10000.0)));
                waveforms.add(new WaveformChannel(CeeNativeWorld.branchId(device,"scope"),port(device,2),port(device,3)));
            }
        }
    }
}
