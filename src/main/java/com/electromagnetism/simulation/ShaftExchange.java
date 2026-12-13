package com.electromagnetism.simulation;

import java.util.Collection;
import java.util.Map;
import java.util.Optional;
import java.util.UUID;

import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Signed torque exerted on the mechanical network over one accepted fixed-speed window. */
public record ShaftExchange(double radiansPerSecond, double torqueNewtonMetres) {
    /** Create multiplies base stress by absolute RPM. Quantize the resulting SU only. */
    public static float baseStress(double torqueMagnitude, double rpm) {
        double speed = Math.abs(rpm);
        if (!(speed > 0 && torqueMagnitude > 0)) return 0;
        double base = torqueMagnitude / com.electromagnetism.config.ModConfigs.server().nativeTorquePerBaseStress.getF();
        double su = base * speed;
        // Large networks can exceed the integer range. Preserve Create's float range there.
        if (su > Integer.MAX_VALUE) return (float) base;
        int units = (int) Math.round(su);
        return (float) (units / speed);
    }

    public double mechanicalPowerWatts() {
        return radiansPerSecond * torqueNewtonMetres;
    }

    public static Optional<ShaftExchange> from(SimulationCoordinator.Frame frame, Collection<UUID> phases,
                                                Map<UUID, Reading> readings) {
        if (phases.isEmpty()) return Optional.empty();
        var first = readings.get(phases.iterator().next());
        if (first == null || first.windowEnd() <= first.windowStart()) return Optional.empty();
        Double speed = null;
        double torque = 0;
        int count = 0;
        for (var branch : frame.branches()) {
            if (!phases.contains(branch.id())) continue;
            var reading = readings.get(branch.id());
            var omega = branch.parameters().get("radiansPerSecond");
            if (omega == null || speed != null && speed.doubleValue() != omega.doubleValue()
                    || reading == null || reading.windowStart() != first.windowStart()
                    || reading.windowEnd() != first.windowEnd() || reading.torqueNewtonMetres().isEmpty())
                return Optional.empty();
            speed = omega;
            torque += reading.torqueNewtonMetres().getAsDouble();
            count++;
        }
        return count == phases.size() && speed != null && Double.isFinite(torque)
                ? Optional.of(new ShaftExchange(speed, torque)) : Optional.empty();
    }
}
