package com.electromagnetism.integration.cee.device;

import com.electromagnetism.simulation.SimulationProtocol.Reading;

import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.UUID;

/** Combine a complete set of meter contacts from the same accepted window. */
public record EnergyMeterSample(double watts, double joules) {
    public static Optional<EnergyMeterSample> from(List<UUID> contacts, Map<UUID, Reading> readings,
                                                   double startSeconds, double endSeconds) {
        if (contacts.isEmpty() || endSeconds <= startSeconds) return Optional.empty();
        double watts = 0;
        double joules = 0;
        for (UUID contact : contacts) {
            Reading reading = readings.get(contact);
            if (reading == null || reading.windowStart() != startSeconds || reading.windowEnd() != endSeconds)
                return Optional.empty();
            watts += reading.activePower();
            joules += reading.totalAbsorbedEnergy() - reading.totalReturnedEnergy();
        }
        return Optional.of(new EnergyMeterSample(watts, joules));
    }
}
