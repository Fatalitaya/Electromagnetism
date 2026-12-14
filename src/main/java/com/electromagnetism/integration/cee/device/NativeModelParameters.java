package com.electromagnetism.integration.cee.device;

import com.electromagnetism.simulation.*;
import com.electromagnetism.config.ModConfigs;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.*;
import com.george_vi.electroenergetics.simulation.infrastructure.*;
import java.util.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

import static com.electromagnetism.integration.cee.BranchIds.branchId;

final class NativeModelParameters {
    private NativeModelParameters() {}
    static void storageParasitics(NativeCaptureContext context,SimulatedDevice device,PortId positive,PortId negative,PortId internal,double ratedVolts,List<Branch> branches) {
        storageParasitics(context, device, positive, negative, internal, ratedVolts, thermal(0.1,100,1,673.15), branches);
    }

    static void storageParasitics(NativeCaptureContext context, SimulatedDevice device, PortId positive,
                                  PortId negative, PortId internal, double ratedVolts, Map<String,Double> winding,
                                  List<Branch> branches) {
        if(!Double.isFinite(ratedVolts) || ratedVolts<=0)throw new IllegalArgumentException("Positive finite insulation voltage rating required");
        UUID loss=branchId(device,"series_loss"),insulation=branchId(device,"insulation");
        branches.add(new Branch(loss,internal,negative,"thermal_fuse",winding));
        boolean damage = device.type.id().getNamespace().equals("electroenergetics")
                ? com.george_vi.electroenergetics.config.CEEConfigs.server().componentDamage.get()
                : ModConfigs.server().componentDamage.get();
        branches.add(new Branch(insulation, positive, internal, "insulation",
                Map.of("withstandVolts", ratedVolts, "dynamicOhms", 1.0, "damageEnabled", damage ? 1.0 : 0.0)));
        context.devicesByBranch().put(loss,device);context.devicesByBranch().put(insulation,device);
    }
    // A moving contact retains its copper and heat when its free end leaves the fixed terminal.
    static Map<String,Double> switchContact() {
        double rating=ModConfigs.server().nativeSwitchRatedAmperes.getF();
        double cooling=rating*rating*0.001/100;
        return thermal(0.001,cooling,cooling,393.15);
    }
    static Map<String,Double> thermal(double resistance,double capacity,double conductance,double trip) {
        return NativeProtection.thermal(resistance,capacity,conductance,trip);
    }
}
