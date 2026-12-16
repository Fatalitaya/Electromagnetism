package com.electromagnetism.integration.cee.device;

import com.electromagnetism.integration.cee.BranchIds;
import com.electromagnetism.content.electronics.RatedPassiveDevice;
import com.electromagnetism.integration.cee.CeeDeviceIdentity;
import com.electromagnetism.integration.cee.NativeDcLink;

import static com.electromagnetism.content.electronics.ComponentRatings.*;

import com.electromagnetism.simulation.*;
import com.electromagnetism.config.ModConfigs;
import com.george_vi.electroenergetics.content.creative_battery.CreativeBatteryDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.*;
import com.george_vi.electroenergetics.simulation.infrastructure.*;
import java.util.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

import static com.electromagnetism.integration.cee.BranchIds.branchId;

import static com.electromagnetism.integration.cee.device.NativeModelParameters.*;

final class NativeStorageAdapter implements NativeDeviceAdapter {
    @Override public boolean capture(NativeCaptureContext context,SimulatedDevice device,DeviceId id) {
        var infrastructure=context.infrastructure();
        var devicesByBranch=context.devicesByBranch();
        var descriptors=context.descriptors();
        var branches=context.branches();
        var ports=context.ports();
        UUID main=branchId(device,"main");
        var p0=new PortId(id,0);var p1=new PortId(id,1);var internal=new PortId(id,2);
        if(device instanceof com.george_vi.electroenergetics.content.converter.ConverterDevice converter) {
            if(!(infrastructure.level.getBlockEntity(device.pos) instanceof NativeConverterBoundary boundary))throw new IllegalArgumentException("Missing converter external boundary");
            if(!boundary.electromagnetism$converter().problem().isEmpty())throw new IllegalArgumentException(boundary.electromagnetism$converter().problem());
            var buffer=new PortId(id,2);var bufferReturn=new PortId(id,3);var output=new PortId(id,4);var gate=new PortId(id,5);
            double capacity=ModConfigs.server().nativeConverterBufferJoules.getF();
            descriptors.add(new DeviceInput(id,"ports",List.of(p0,p1,buffer,bufferReturn,output,gate),Map.of()));
            var link = new NativeDcLink(gate, bufferReturn);
            link.addBuffer(branches, buffer, branchId(device,"fe-buffer"), branchId(device,"buffer-gate"),
                    2*capacity/(48*48), 0.01, 48.0, 2.4);
            if(converter.isSource) {
                if(!Double.isFinite(converter.voltage)||converter.voltage<0)throw new IllegalArgumentException("Invalid converter output voltage");
                branches.add(new Branch(main,output,p1,"regulated_converter",Map.of("outputVolts",converter.voltage,"kneeVolts",24.0,"efficiency",(double)ModConfigs.server().nativeConverterEfficiency.getF()),List.of(gate,bufferReturn)));
                branches.add(new Branch(branchId(device,"output-copper"),output,p0,"resistor",Map.of("resistanceOhms",0.1)));
            } else {
                // The full bridge charges the DC link capacitor from either input polarity. Its
                // quasistatic junctions leave stored energy in the link.
                link.addBridge(branches, p0, p1, main, branchId(device,"rectifier/1"),
                        branchId(device,"rectifier/2"), branchId(device,"rectifier/3"));
            }
            devicesByBranch.put(main,device);
        } else         if(device instanceof com.george_vi.electroenergetics.content.accumulator.AccumulatorDevice accumulator) {
            int count=accumulator.isDoubleCell?2:1;
            var declared=new ArrayList<PortId>();
            double full=ModConfigs.server().nativeCellFullVolts.getF();
            for(int cell=0;cell<count;cell++) {
                var positive=new PortId(id,cell*2);var negative=new PortId(id,cell*2+1);
                var copper=new PortId(id,4+cell*3);var chemical=new PortId(id,5+cell*3);var polarization=new PortId(id,6+cell*3);
                declared.addAll(List.of(positive,negative,copper,chemical,polarization));
                ports.put(new InWorldNode(cell*2,device.pos),positive);ports.put(new InWorldNode(cell*2+1,device.pos),negative);
                UUID loss=branchId(device,"cell/"+cell+"/copper");
                branches.add(new Branch(loss,positive,copper,"thermal_resistor",Map.of("ambientOhms",(double)ModConfigs.server().nativeCellResistanceOhms.getF(),"coefficientPerKelvin",0.0039,"heatCapacityJoulesPerKelvin",100.0,"conductanceWattsPerKelvin",1.0,"ambientKelvin",293.15)));
                branches.add(new Branch(branchId(device,"cell/"+cell+"/gate"),polarization,chemical,"battery_contact",Map.of("resistanceOhms",0.001,"fullVolts",full,"taperVolts",full*0.05),List.of(negative)));
                branches.add(new Branch(branchId(device,"cell/"+cell+"/polarization-r"),copper,polarization,"resistor",Map.of("resistanceOhms",0.05)));
                branches.add(new Branch(branchId(device,"cell/"+cell+"/polarization-c"),copper,polarization,"capacitor",Map.of("capacitanceFarads",0.2)));
                branches.add(new Branch(BranchIds.cellCharge(device, cell),chemical,negative,"capacitor",Map.of("capacitanceFarads",ModConfigs.server().nativeCellCapacityCoulombs.getF()/full)));
                devicesByBranch.put(loss,device);
            }
            descriptors.add(new DeviceInput(id,"ports",declared,Map.of()));return true;
        } else         if(device instanceof CreativeBatteryDevice source) {
            descriptors.add(new DeviceInput(id,"ports",List.of(p0,p1,internal),Map.of()));
            if(source.acFrequency==0) branches.add(new Branch(branchId(device,"source/dc"),internal,p1,"dc_voltage_source",Map.of("voltageVolts",source.voltage)));
            else {
                double phase=Math.toRadians(source.phaseOffset)+Math.PI/2+(source.voltage<0?Math.PI:0);
                // Changing the configured initial phase replaces the source. A frequency-only edit
                // keeps its identity and continues from accepted phase.
                branches.add(new Branch(branchId(device,"source/ac/"+Double.toHexString(phase)),internal,p1,"sine_voltage_source",Map.of("offsetVolts",0.0,"peakVolts",Math.abs(source.voltage),
                        "frequencyHz",source.acFrequency,"phaseRadians",phase)));
            }
            branches.add(new Branch(branchId(device,"main"),p0,internal,"resistor",Map.of("resistanceOhms",0.001)));
        } else         if(device instanceof com.george_vi.electroenergetics.content.transmission_distribution.hv_capacitor.HVCapacitorDevice capacitor) {
            descriptors.add(new DeviceInput(id,"ports",List.of(p0,p1,internal),Map.of()));
            var positive=p0;var negative=p1;
            if(capacitor.facing!=null) {
                var connector=infrastructure.deviceSD.getDevice(device.pos.relative(capacitor.facing),com.george_vi.electroenergetics.content.connector.DoubleConnectorDevice.class);
                if(connector!=null) {
                    var connectorId=((CeeDeviceIdentity)connector).electromagnetism$nativeIdentity();
                    positive=new PortId(connectorId,0);negative=new PortId(connectorId,1);
                }
            }
            branches.add(new Branch(main,positive,internal,"capacitor",Map.of("capacitanceFarads",capacitor.capacitance)));
            storageParasitics(context,device,positive,negative,internal,capacitor.maxVoltage.getAsDouble(),branches);
        } else         if(device instanceof com.george_vi.electroenergetics.content.electronic_components.capacitor.CapacitorDevice capacitor) {
            descriptors.add(new DeviceInput(id,"ports",List.of(p0,p1,internal),Map.of()));
            branches.add(new Branch(main,p0,internal,"capacitor",Map.of("capacitanceFarads",capacitor.capacitance)));
            storageParasitics(context,device,p0,p1,internal,capacitor.maxVoltage.getAsDouble(),branches);
        } else if (device instanceof RatedPassiveDevice passive) {
            if (passive.rating instanceof Resistor resistor) {
                descriptors.add(new DeviceInput(id, "ports", List.of(p0, p1), Map.of()));
                branches.add(new Branch(main, p0, p1, "thermal_fuse", ratedLoss(resistor.ohms(),
                        resistor.continuousWatts(), resistor.thermalSeconds(), 100)));
            } else if (passive.rating instanceof Storage storage) {
                descriptors.add(new DeviceInput(id, "ports", List.of(p0, p1, internal), Map.of()));
                branches.add(switch (storage) {
                    case Capacitor c -> new Branch(main, p0, internal, "capacitor", Map.of("capacitanceFarads", c.farads()));
                    case Inductor l -> new Branch(main, p0, internal, "inductor", Map.of("inductanceHenries", l.henries()));
                });
                var loss = storage.loss();
                storageParasitics(context, device, p0, p1, internal, storage.insulationVolts(),
                        ratedLoss(loss.ohms(), loss.watts(), loss.thermalSeconds(), storage instanceof Capacitor ? 60 : 100),
                        branches);
            }
        } else         if(device instanceof com.george_vi.electroenergetics.content.electronic_components.inductor.InductorDevice inductor) {
            descriptors.add(new DeviceInput(id,"ports",List.of(p0,p1,internal),Map.of()));
            branches.add(new Branch(main,p0,internal,"inductor",Map.of("inductanceHenries",inductor.inductance)));
            storageParasitics(context,device,p0,p1,internal,inductor.maxVoltage.getAsDouble(),branches);
        } else {return false;}
        context.ports().put(new InWorldNode(0,device.pos),p0);context.ports().put(new InWorldNode(1,device.pos),p1);
        context.devicesByBranch().put(main,device);
        return true;
    }

    // At rated RMS loss the equilibrium temperature reaches the protection boundary.
    private static Map<String, Double> ratedLoss(double ohms, double watts, double thermalSeconds, double riseKelvin) {
        double wattsPerKelvin = watts / riseKelvin;
        return thermal(ohms, wattsPerKelvin * thermalSeconds, wattsPerKelvin, 293.15 + riseKelvin);
    }
}
