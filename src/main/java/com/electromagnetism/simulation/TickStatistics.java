package com.electromagnetism.simulation;

import java.util.UUID;
import com.electromagnetism.simulation.SimulationProtocol.Diagnostic;

/** Per-domain tick measurements. The worker publishes solve, queue and native timings. */
final class TickStatistics {
    private volatile long lastSolveStartNanos, lastSolveNanos, lastWorkerId;
    private volatile long queueNanos, nativeNanos;
    private long waitNanos, deliveryNanos, windowStartedNanos, lastWindowWallNanos;
    private long attemptedTicks, completedTicks;
    private long lastCompletedTick = -1;
    private int consecutiveSkips;

    boolean hasStarted() { return attemptedTicks > 0; }
    long lastSolveNanos() { return lastSolveNanos; }

    void startTick(boolean expiredWorkerPending) {
        waitNanos = 0;
        deliveryNanos = 0;
        if (!expiredWorkerPending) {
            queueNanos = 0;
            nativeNanos = 0;
        }
        attemptedTicks++;
        consecutiveSkips++;
    }

    long startWindow() {
        windowStartedNanos = System.nanoTime();
        return windowStartedNanos;
    }

    void resumeWindow() {
        if (windowStartedNanos == 0) startWindow();
    }

    void finishSolve(long startNanos) {
        lastSolveStartNanos = startNanos;
        lastWorkerId = Thread.currentThread().threadId();
        lastSolveNanos = System.nanoTime() - startNanos;
    }

    void recordQueue(long elapsedNanos) { queueNanos += elapsedNanos; }
    void recordNative(long elapsedNanos) { nativeNanos += elapsedNanos; }
    void recordWait(long elapsedNanos) { waitNanos += elapsedNanos; }
    void recordDelivery(long elapsedNanos) { deliveryNanos += elapsedNanos; }

    void completeWindow(long worldTick, double endSeconds, boolean measured) {
        long deliveredTick = Math.round(endSeconds / 0.05) - 1;
        if (lastCompletedTick == deliveredTick) return;
        if (measured) lastWindowWallNanos = System.nanoTime() - windowStartedNanos;
        lastCompletedTick = deliveredTick;
        completedTicks++;
        consecutiveSkips = (int) Math.clamp(worldTick - deliveredTick, 0, Integer.MAX_VALUE);
    }

    SimulationCoordinator.TickProgress snapshot(UUID session, long worldTick, Diagnostic status,
            SimulationCoordinator.Progress inputs, Diagnostic lastFault, long lastFaultNanos, double skippedLiveSeconds) {
        return new SimulationCoordinator.TickProgress(session, worldTick, lastCompletedTick, completedTicks,
                attemptedTicks, consecutiveSkips, status, lastSolveStartNanos, lastSolveNanos, lastWorkerId,
                lastWindowWallNanos, queueNanos, nativeNanos, waitNanos, deliveryNanos, inputs, lastFault, lastFaultNanos, skippedLiveSeconds);
    }
}
