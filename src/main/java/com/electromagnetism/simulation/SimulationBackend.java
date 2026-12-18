package com.electromagnetism.simulation;

import java.util.UUID;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/**
 * Serialize transactions within a session. Copy inputs before asynchronous execution and await
 * cooperative cancellation before releasing handles.
 */
public interface SimulationBackend {
    record PreparationReport(int islands, int newtonPlans, int linearPlans, int reused, long elapsedMicros) {}
    record PlanStatistics(long hits, long misses, long evictions, long chargedBytes, long planBuilds) {}

    Diagnostic availability();
    PreparationReport prepare(Revision revision);
    PlanStatistics planStatistics();
    UUID create();
    void repartition(Repartition request);
    boolean exchangeEnergy(Revision revision, UUID branch, double joules, double maximumJoules, boolean commit);
    java.util.Optional<Observations> prepareTick(TickRequest tick, long deadlineNanos);
    void retainTick(Revision base, Revision candidate, boolean restore);
    void resolveTick(Revision base, Accepted candidate, boolean accept);
    void commitProtection(Revision revision, java.util.List<UUID> events, java.util.List<UUID> removed);
    Snapshot snapshot(Revision revision);
    void restoreWorld(Snapshot snapshot, java.util.List<UUID> pendingEvents);
    void destroy(UUID session);
}
