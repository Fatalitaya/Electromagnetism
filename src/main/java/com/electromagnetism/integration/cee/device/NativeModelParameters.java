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
        // At rated voltage the 1 GΩ insulation dissipates V²/10⁹ W. Size cooling for a 100 K rise.
        double conductance=ratedVolts*ratedVolts/1e11;
        branches.add(new Branch(insulation,positive,internal,"thermal_fuse",thermal(1e9,conductance,conductance,393.15)));
        context.devicesByBranch().put(loss,device);context.devicesByBranch().put(insulation,device);
    }
    /**
     * The closed 1 mΩ contact has a 100 K equilibrium rise at rated current. Opening it
     * preserves the 1 s thermal time constant and allows leakage heating through 1 TΩ.
     */
    static Map<String,Double> switchContact(boolean closed) {
        double rating=ModConfigs.server().nativeSwitchRatedAmperes.getF();
        double cooling=rating*rating*0.001/100;
        return thermal(closed?0.001:1e12,cooling,cooling,393.15);
    }
    static Map<String,Double> thermal(double resistance,double capacity,double conductance,double trip) {
        return NativeProtection.thermal(resistance,capacity,conductance,trip);
    }
}
