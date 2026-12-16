package com.electromagnetism.simulation;

import java.util.concurrent.TimeUnit;
import com.electromagnetism.simulation.SimulationCoordinator.Frame;
import com.electromagnetism.simulation.SolveScheduler.LiveRequest;
import com.electromagnetism.simulation.SimulationProtocol.Diagnostic;

/** Queue delay counts against the same deadline as native computation. */
final class SolveRecoveryPolicy {
    static final long TIMEOUT_MILLIS = 40;
    static final long TIMEOUT_NANOS = TimeUnit.MILLISECONDS.toNanos(TIMEOUT_MILLIS);
    private static final int MAX_BACKOFF_EXPONENT = 6;
    private Frame failedInput;
    private double skippedSeconds;

    double skippedSeconds() { return skippedSeconds; }

    void accepted(double previousSeconds, double startSeconds) {
        double gapSeconds = startSeconds - previousSeconds;
        if (previousSeconds > 0 && gapSeconds > 1e-12) skippedSeconds += gapSeconds;
    }
    private long retryTick;
    private int failures;
    private Diagnostic lastFault;
    private long lastFaultNanos;

    static double liveStart(long tick, double acceptedSeconds) {
        // Missing live inputs cannot be reconstructed from the next captured frame.
        return Math.max(tick * 0.05, acceptedSeconds);
    }

    void fail(Frame frame, Diagnostic fault, LiveRequest request, long lastSolveNanos, long tick) {
        failedInput = frame;
        lastFault = fault;
        lastFaultNanos = request == null ? lastSolveNanos
                : (request.exited == 0 ? System.nanoTime() : request.exited) - request.submitted;
        failures = Math.min(failures + 1, MAX_BACKOFF_EXPONENT);
        retryTick = tick + (1L << failures);
    }

    boolean defer(Frame frame, long tick) {
        if (failedInput == null || tick >= retryTick) return false;
        if (frame.equals(failedInput)) return true;
        // A new shaft speed or load can recover a failed domain immediately.
        failures = 0;
        return false;
    }

    void recovered() {
        failedInput = null;
        failures = 0;
    }

    void workerExited(LiveRequest request) { lastFaultNanos = request.exited - request.submitted; }
    boolean failed() { return failedInput != null; }
    Diagnostic lastFault() { return lastFault; }
    long lastFaultNanos() { return lastFaultNanos; }
}
