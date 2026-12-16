package com.electromagnetism.integration.cee.device;

import com.electromagnetism.simulation.*;
import com.electromagnetism.config.ModConfigs;
import com.electromagnetism.content.electronics.ComponentRatings;
import com.electromagnetism.content.electronics.ThreePhaseRectifierDevice;
import com.electromagnetism.registry.ModDeviceTypes;
import com.george_vi.electroenergetics.config.CEEConfigs;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.*;
import com.george_vi.electroenergetics.simulation.infrastructure.*;
import java.util.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

import static com.electromagnetism.integration.cee.BranchIds.branchId;

import static com.electromagnetism.integration.cee.device.NativeModelParameters.*;

final class NativeElectronicAdapter implements NativeDeviceAdapter {
    @Override public boolean capture(NativeCaptureContext context,SimulatedDevice device,DeviceId id) {
        var devicesByBranch=context.devicesByBranch();
        var descriptors=context.descriptors();
        var branches=context.branches();
        var ports=context.ports();
        UUID main=branchId(device,"main");
        var p0=new PortId(id,0);var p1=new PortId(id,1);var internal=new PortId(id,2);
        if (device instanceof ThreePhaseRectifierDevice) {
            var pins = java.util.stream.IntStream.range(0, 5).mapToObj(n -> new PortId(id, n)).toList();
            descriptors.add(new DeviceInput(id, "ports", pins, Map.of()));
            for (int n = 0; n < pins.size(); n++) ports.put(new InWorldNode(n, device.pos), pins.get(n));
            var law = rectifier(ComponentRatings.BRIDGE_LEG, false, ModConfigs.server().componentDamage.get());
            for (int phase = 0; phase < 3; phase++) {
                UUID upper = branchId(device, "upper/" + phase);
                UUID lower = branchId(device, "lower/" + phase);
                branches.add(new Branch(upper, pins.get(phase), pins.get(3), "rated_rectifier", law));
                branches.add(new Branch(lower, pins.get(4), pins.get(phase), "rated_rectifier", law));
                devicesByBranch.put(upper, device);
                devicesByBranch.put(lower, device);
            }
            return true;
        } else if (device.type == ModDeviceTypes.DETECTOR_DIODE.get()) {
            descriptors.add(new DeviceInput(id, "ports", List.of(p0, p1, internal), Map.of()));
            branches.add(new Branch(main, internal, p0, "diode", SemiconductorParameters.detector()));
            UUID lead = branchId(device, "detector/lead");
            var fuse = new Branch(lead, p1, internal, "thermal_fuse",
                    SemiconductorParameters.outputProtection(ComponentRatings.DETECTOR_AMPERES));
            branches.add(NativeProtection.destructive(fuse, ModConfigs.server().componentDamage.get()));
            devicesByBranch.put(lead, device);
        } else if (device instanceof com.george_vi.electroenergetics.content.electronic_components.diode.DiodeDevice) {
            descriptors.add(new DeviceInput(id, "ports", List.of(p0, p1), Map.of()));
            boolean highVoltage = device.type == ModDeviceTypes.HIGH_VOLTAGE_RECTIFIER.get();
            boolean zener = device.type == ModDeviceTypes.ZENER_DIODE.get();
            var rating = highVoltage ? ComponentRatings.HIGH_VOLTAGE_RECTIFIER : ComponentRatings.DIODE;
            boolean damage = device.type.id().getNamespace().equals("electroenergetics")
                    ? CEEConfigs.server().componentDamage.get() : ModConfigs.server().componentDamage.get();
            main = branchId(device, "junction");
            if (highVoltage) {
                branches.add(new Branch(main, p1, p0, "stud_rectifier", Map.of(
                        "breakdownVolts", 1.2 * rating.peakReverseVolts(), "dynamicOhms", 1.0,
                        "damageEnabled", damage ? 1.0 : 0.0, "forwardAmperes", rating.continuousForwardAmperes(),
                        "thresholdVolts", ComponentRatings.STUD_THRESHOLD_VOLTS,
                        "forwardOhms", ComponentRatings.STUD_FORWARD_OHMS)));
            } else {
                branches.add(new Branch(main, p1, p0, "rated_rectifier", rectifier(rating, zener, damage)));
            }
        } else if (device instanceof com.electromagnetism.content.electronics.bjt.TransistorDevice transistor) {
            var lead=new PortId(id,3);
            descriptors.add(new DeviceInput(id,"ports",List.of(p0,p1,internal,lead),Map.of()));
            branches.add(new Branch(main,lead,internal,transistor.pnp?"pnp_bipolar":"npn_bipolar",
                    SemiconductorParameters.bipolar(transistor.beta,transistor.vbeOn),List.of(p0)));
            UUID protection=branchId(device,"output_protection");
            branches.add(new Branch(protection,p1,lead,"thermal_fuse",SemiconductorParameters.outputProtection(transistor.icMax)));
            devicesByBranch.put(protection,device);ports.put(new InWorldNode(2,device.pos),internal);
        } else if (device instanceof com.electromagnetism.content.electronics.mosfet.MosfetDevice mosfet) {
            var lead=new PortId(id,3);
            descriptors.add(new DeviceInput(id,"ports",List.of(p0,p1,internal,lead),Map.of()));
            branches.add(new Branch(main,lead,internal,mosfet.pChannel?"p_mosfet":"n_mosfet",
                    SemiconductorParameters.mosfet(mosfet.vth,mosfet.rdsOn),List.of(p0)));
            UUID protection=branchId(device,"output_protection");
            branches.add(new Branch(protection,p1,lead,"thermal_fuse",SemiconductorParameters.outputProtection(mosfet.idMax)));
            devicesByBranch.put(protection,device);ports.put(new InWorldNode(2,device.pos),internal);
        } else {return false;}
        context.ports().put(new InWorldNode(0,device.pos),p0);context.ports().put(new InWorldNode(1,device.pos),p1);
        context.devicesByBranch().put(main,device);
        return true;
    }

    private static Map<String, Double> rectifier(ComponentRatings.Rectifier rating, boolean zener, boolean damage) {
        double amps = rating.continuousForwardAmperes();
        double watts = zener ? ComponentRatings.ZENER_CONTINUOUS_WATTS : amps * 0.05 * Math.log1p(amps / 1e-9);
        double ohms = zener ? ComponentRatings.ZENER_DYNAMIC_OHMS : 1.0;
        double knee = zener ? ComponentRatings.ZENER_VOLTS - ComponentRatings.ZENER_TEST_AMPERES * ohms
                : 1.2 * rating.peakReverseVolts();
        return Map.of("breakdownVolts", knee, "dynamicOhms", ohms, "ratedWatts", watts,
                "forwardAmperes", amps, "damageEnabled", damage ? 1.0 : 0.0);
    }
}
