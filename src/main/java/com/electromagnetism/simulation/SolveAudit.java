package com.electromagnetism.simulation;

import java.util.ArrayList;
import java.util.List;
import java.util.Set;
import java.util.UUID;
import static com.electromagnetism.simulation.SimulationProtocol.DeviceId;

/** Server-thread request dispositions across all sessions participating in a world tick. */
public final class SolveAudit {
    public record Event(UUID domain, String outcome, String reason, long solveNanos, long cancellationNanos,
                        long captureToDeliveryNanos, boolean circuitUpdate) {
        public Event(UUID domain, String outcome, String reason, long solveNanos, long cancellationNanos,
                     long captureToDeliveryNanos) {
            this(domain, outcome, reason, solveNanos, cancellationNanos, captureToDeliveryNanos, false);
        }

        public Event(UUID domain, String outcome, String reason, long solveNanos, long cancellationNanos) {
            this(domain, outcome, reason, solveNanos, cancellationNanos, -1);
        }
    }
    final List<Event> events = new ArrayList<>();
    long waitNanos;
    long captureStartedNanos;

    void record(UUID domain, String outcome, String reason, long solveNanos, long cancellationNanos,
                boolean circuitUpdate) {
        events.add(new Event(domain, outcome, reason, solveNanos, cancellationNanos, -1, circuitUpdate));
    }

    void delivered(UUID domain, long captureStart) {
        events.add(new Event(domain, "delivered", "", -1, -1, System.nanoTime() - captureStart));
    }

    void skip(Set<DeviceId> members, String reason) {
        // A blocked group can lack a native session, especially during migration.
        record(null, "isolated", reason + " " + members, -1, -1, false);
    }

    void reset(long startedNanos) {
        captureStartedNanos = startedNanos;
        events.clear();
        waitNanos = 0;
    }
}
