package com.electromagnetism.integration.cee.device;

import com.electromagnetism.integration.cee.BranchIds;
import com.electromagnetism.integration.cee.NativeEnergyMeter;

import com.electromagnetism.simulation.*;
import com.electromagnetism.content.instruments.RadioDevice;
import com.electromagnetism.content.instruments.AntennaDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.*;
import com.george_vi.electroenergetics.simulation.infrastructure.*;
import java.util.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

import static com.electromagnetism.integration.cee.BranchIds.branchId;
import static com.electromagnetism.integration.cee.BranchIds.meterBranchId;

import static com.electromagnetism.integration.cee.device.NativeModelParameters.*;

final class NativeInstrumentAdapter implements NativeDeviceAdapter {
    static boolean isDormantRadio(SimulatedDevice device) {
        return device instanceof RadioDevice || device instanceof AntennaDevice
                || device instanceof com.electromagnetism.content.instruments.MicrophoneDevice;
    }

    @Override public boolean capture(NativeCaptureContext context,SimulatedDevice device,DeviceId id) {
        var infrastructure=context.infrastructure();
        var devicesByBranch=context.devicesByBranch();
        // var captureTime=context.captureTime();
        var descriptors=context.descriptors();
        var branches=context.branches();
        var ports=context.ports();
        UUID main=branchId(device,"main");
        var p0=new PortId(id,0);var p1=new PortId(id,1);var internal=new PortId(id,2);
        /* Radio disabled.
        if (device instanceof RadioDevice || device instanceof AntennaDevice) {
            if (device instanceof RadioDevice radio) NativeRadioLinks.station(radio, branches, waveforms);
            if (device instanceof AntennaDevice antenna && (!(antenna.radiationResistance > 0)
                    || !Double.isFinite(antenna.radiationResistance) || !(antenna.couplingCapacitance > 0)
                    || !Double.isFinite(antenna.couplingCapacitance)))
                throw new IllegalArgumentException("Invalid antenna resistance or coupling capacitance");
            NativeRadioLinks.declare(device,descriptors,ports);devicesByBranch.put(main,device);return true;
        } else if (device instanceof com.electromagnetism.content.instruments.MicrophoneDevice microphone) {
            descriptors.add(new DeviceInput(id,"ports",List.of(p0,p1),Map.of()));
            branches.add(new Branch(main,p0,p1,"audio_source",Map.of("sampleSeconds",1.0/16000,"peakVolts",1.0,"resistanceOhms",600.0),List.of(),com.electromagnetism.content.instruments.AudioNetworking.input(infrastructure.level,microphone,main,captureTime)));devicesByBranch.put(main,device);
        }
        */
        // Preserve external wire endpoints on saved devices as independent open circuits.
        if (isDormantRadio(device)) {
            int count = device instanceof RadioDevice ? 6 : 2;
            var terminals = new ArrayList<PortId>(count);
            for (int pin = 0; pin < count; pin++) {
                var port = new PortId(id, pin);
                terminals.add(port);
                ports.put(new InWorldNode(pin, device.pos), port);
            }
            descriptors.add(new DeviceInput(id, "ports", terminals, Map.of()));
            return true;
        }
        if(device instanceof com.electromagnetism.content.instruments.SignalGeneratorDevice) {
            if(!(infrastructure.level.getBlockEntity(device.pos) instanceof com.electromagnetism.content.instruments.SignalGeneratorBlockEntity generator))throw new IllegalStateException("Missing signal generator settings at "+device.pos);
            var settings=generator.settings();
            GeneratorCircuit.emit(settings, id, role -> branchId(device, role), descriptors, branches);
        } else         if(device instanceof com.george_vi.electroenergetics.content.energy_meter.EnergyMeterDevice
                || device instanceof com.george_vi.electroenergetics.content.energy_meter.TriPolarEnergyMeterDevice) {
            var meter=(NativeEnergyMeter)device;
            if(!meter.electromagnetism$counterProblem().isEmpty())throw new IllegalArgumentException(meter.electromagnetism$counterProblem());
            boolean three=device instanceof com.george_vi.electroenergetics.content.energy_meter.TriPolarEnergyMeterDevice;
            boolean closed=three?((com.george_vi.electroenergetics.content.energy_meter.TriPolarEnergyMeterDevice)device).isClosed:((com.george_vi.electroenergetics.content.energy_meter.EnergyMeterDevice)device).isClosed;
            // Keep each counter and its accumulated work attached to a private free end when open.
            int exposed = three ? 6 : 4;
            var terminals=java.util.stream.IntStream.range(0,exposed + (three ? 3 : 2)).mapToObj(n->new PortId(id,n)).toList();
            descriptors.add(new DeviceInput(id,"ports",terminals,Map.of()));
            for(int n=0;n<exposed;n++)ports.put(new InWorldNode(n,device.pos),terminals.get(n));
            double contact = 0.001;
            main=meterBranchId(device,0);
            branches.add(new Branch(main,p0,p1,"wattmeter_contact",Map.of("resistanceOhms",contact),List.of(terminals.get(closed ? exposed / 2 : exposed))));
            branches.add(new Branch(branchId(device,"return_contact"),p1,terminals.get(closed ? exposed / 2 + 1 : exposed + 1),"resistor",Map.of("resistanceOhms",contact)));
            branches.add(new Branch(branchId(device,"voltage_sense/0"),p0,p1,"resistor",Map.of("resistanceOhms",9999.0)));
            if(three) {
                var second=meterBranchId(device,1);devicesByBranch.put(second,device);
                branches.add(new Branch(second,terminals.get(2),p1,"wattmeter_contact",Map.of("resistanceOhms",contact),List.of(terminals.get(closed ? 5 : exposed + 2))));
                branches.add(new Branch(branchId(device,"voltage_sense/1"),terminals.get(2),p1,"resistor",Map.of("resistanceOhms",9999.0)));
            }
        } else         if(device instanceof com.george_vi.electroenergetics.content.synchroscope.SynchroscopeDevice) {
            var terminals=java.util.stream.IntStream.range(0,6).mapToObj(n->new PortId(id,n)).toList();
            descriptors.add(new DeviceInput(id,"ports",terminals,Map.of()));
            double rating=com.george_vi.electroenergetics.config.CEEConfigs.server().voltageValues.maxVoltmeterVoltage.get();
            double loss=rating*rating/1e6;
            for(int pin=0;pin<6;pin++) {
                ports.put(new InWorldNode(pin,device.pos),terminals.get(pin));
                UUID probe=BranchIds.synchroscopeProbe(device, pin);devicesByBranch.put(probe,device);
                int next=pin/3*3+(pin+1)%3;
                branches.add(new Branch(probe,terminals.get(pin),terminals.get(next),"thermal_fuse",NativeProtection.instrument(1e6,loss)));
            }
        } else         if(device instanceof com.george_vi.electroenergetics.content.frequency_meter.FrequencyMeterDevice) {
            descriptors.add(new DeviceInput(id,"ports",List.of(p0,p1),Map.of()));
            double rating=com.george_vi.electroenergetics.config.CEEConfigs.server().voltageValues.maxVoltmeterVoltage.get();
            double ratedLoss=rating*rating/1e6;
            branches.add(new Branch(main,p0,p1,"thermal_fuse",NativeProtection.instrument(1e6,ratedLoss)));
        } else         if(device instanceof com.george_vi.electroenergetics.content.gauge.GaugeDevice gauge) {
            descriptors.add(new DeviceInput(id,"ports",List.of(p0,p1),Map.of()));
            branches.add(new Branch(main,p0,p1,"thermal_fuse",NativeProtection.gauge(gauge.voltmeter)));
        } else {return false;}
        context.ports().put(new InWorldNode(0,device.pos),p0);context.ports().put(new InWorldNode(1,device.pos),p1);
        context.devicesByBranch().put(main,device);
        return true;
    }
}
