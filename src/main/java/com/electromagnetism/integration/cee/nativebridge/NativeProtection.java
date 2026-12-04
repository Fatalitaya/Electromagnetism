package com.electromagnetism.integration.cee.nativebridge;

import com.electromagnetism.simulation.SimulationProtocol.Branch;
import com.george_vi.electroenergetics.config.CEEConfigs;
import java.util.HashMap;
import java.util.Map;

/** Pass damage permission to Rust before evaluating protection thresholds. */
public final class NativeProtection {
    private NativeProtection() {}

    public static Branch destructive(Branch branch, boolean enabled) {
        if (enabled) return branch;
        if (branch.model().equals("tapped_wire")) {
            // A zero threshold disables burnout. All conductor segments still share one thermal
            // body.
            var values = new HashMap<>(branch.parameters());
            values.put("tripKelvin", 0.0);
            return new Branch(branch.id(), branch.positive(), branch.negative(), branch.model(), values, branch.additionalPorts());
        }
        if (!branch.model().equals("thermal_fuse")) return branch;
        var parameters = new HashMap<>(branch.parameters());
        parameters.remove("tripKelvin");
        return new Branch(branch.id(), branch.positive(), branch.negative(), "thermal_resistor",
                parameters, branch.additionalPorts());
    }

    public static Map<String, Double> thermal(double ohms, double capacity, double cooling, double tripKelvin) {
        return Map.of("ambientOhms", ohms, "coefficientPerKelvin", 0.0,
                "heatCapacityJoulesPerKelvin", capacity, "conductanceWattsPerKelvin", cooling,
                "ambientKelvin", 293.15, "tripKelvin", tripKelvin);
    }

    static Map<String, Double> instrument(double ohms, double ratedLossWatts) {
        var config=com.electromagnetism.config.ModConfigs.server();
        double cooling=ratedLossWatts/config.instrumentRatedRiseKelvin.getF();
        double capacity=cooling*config.instrumentThermalSeconds.getF();
        return thermal(ohms, capacity, cooling, config.instrumentTripKelvin.getF());
    }

    public static Map<String, Double> gauge(boolean voltmeter) {
        double ohms = voltmeter ? 1e6 : 0.01;
        double rating = voltmeter ? CEEConfigs.server().voltageValues.maxVoltmeterVoltage.get()
                : CEEConfigs.server().voltageValues.maxAmmeterCurrent.get();
        double lossWatts = voltmeter ? rating * rating / ohms : rating * rating * ohms;
        return instrument(ohms, lossWatts);
    }

    public static Map<String, Double> indicator() {
        double ohms = CEEConfigs.server().resistanceValues.indicatorBulbResistance.get();
        return thermal(ohms, 0.1, 70 * 70 / ohms / 100, 493.15);
    }
}
