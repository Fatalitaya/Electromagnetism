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
    /** Cumulative worker time can overlap across domains. Capture-to-delivery is measured separately. */
    public record Timings(int attempts, long queueNanos, long solveNanos, long nativeNanos,
                          int continuations, long continuationNanos, long protectionNanos, long deliveryNanos) {
        static final Timings EMPTY = new Timings(0, 0, 0, 0, 0, 0, 0, 0);
    }

    private int attempts, continuations;
    private long queueNanos, solveNanos, nativeNanos, continuationNanos;
    long protectionNanos, deliveryNanos;

    void measured(SolveScheduler.LiveRequest request) {
        // Count a timed-out attempt once at isolation, even if its worker exits in a later tick.
        long exited = request.exited;
        long started = request.started;
        long nativeEnd = request.nativeEnded;
        long nativeStart = request.nativeStarted;
        long end = exited == 0 ? System.nanoTime() : exited;
        long start = started == 0 ? end : started;
        attempts++;
        queueNanos += start - request.submitted;
        solveNanos += Math.max(0, end - start);
        if (nativeStart != 0) nativeNanos += (nativeEnd == 0 ? end : nativeEnd) - nativeStart;
        if (request.continuation) {
            continuations++;
            continuationNanos += end - request.submitted;
        }
    }

    Timings timings() {
        return new Timings(attempts, queueNanos, solveNanos, nativeNanos,
                continuations, continuationNanos, protectionNanos, deliveryNanos);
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
        attempts = continuations = 0;
        queueNanos = solveNanos = nativeNanos = continuationNanos = protectionNanos = deliveryNanos = 0;
    }
}
