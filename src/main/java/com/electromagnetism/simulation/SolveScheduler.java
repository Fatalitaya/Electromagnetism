package com.electromagnetism.simulation;

import java.util.*;
import java.util.concurrent.*;
import com.electromagnetism.simulation.SimulationCoordinator.Frame;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Serializes one domain's numerical requests. Workers only receive captured inputs. */
final class SolveScheduler {
    sealed interface Completion permits Candidate, Failure {
        Diagnostic diagnostic();
    }
    record Failure(Diagnostic diagnostic, Throwable cause) implements Completion {}
    record Candidate(Revision stagedBase, Frame installed, Observations observations) implements Completion {
        Revision revision() { return observations.accepted().revision(); }
        double time() { return observations.accepted().end(); }
        public Diagnostic diagnostic() { return observations.accepted().diagnostic(); }
    }

    private final CapturedTickInputs inputs = new CapturedTickInputs();
    private final SimulationBackend backend;
    private final Executor executor;
    private final TickStatistics statistics;
    // Updated by successive workers, ordered by the previous task's completion.
    private long candidateWatermark;

    SolveScheduler(SimulationBackend backend, Executor executor, TickStatistics statistics) {
        this.backend = backend;
        this.executor = Objects.requireNonNull(executor);
        this.statistics = statistics;
    }

    static final class LiveRequest {
        final long submitted = System.nanoTime();
        final long deadline = submitted + SolveRecoveryPolicy.TIMEOUT_NANOS;
        final boolean continuation;
        volatile long started, exited;
        volatile boolean circuitUpdate;
        volatile long nativeStarted, nativeEnded;
        boolean measured;

        LiveRequest(boolean continuation) {
            this.continuation = continuation;
        }
    }

    CompletableFuture<Completion> submit(Revision base, double time, double target, Frame previous,
                                         Frame frozen, boolean refresh, LiveRequest work, long tick) {
        return CompletableFuture.supplyAsync(() -> {
            long start = System.nanoTime();
            try {
                work.started = start;
                statistics.recordQueue(start - work.submitted);
                if (start - work.deadline >= 0)
                    throw new SimulationFailure(Status.REJECTED, "Deadline expired in solver queue");
                return execute(base, time, target, previous, frozen, refresh, work, tick, work.deadline);
            } finally {
                statistics.finishSolve(start);
                work.exited = System.nanoTime();
            }
        }, executor);
    }

    boolean await(CompletableFuture<Completion> task, LiveRequest work) {
        try {
            task.get(Math.max(0, work.deadline - System.nanoTime()), TimeUnit.NANOSECONDS);
        } catch (TimeoutException | ExecutionException ignored) {
            // A finished future can still have missed its deadline.
        } catch (InterruptedException interrupted) {
            Thread.currentThread().interrupt();
            throw new IllegalStateException("Interrupted while awaiting solver", interrupted);
        }
        return task.isDone() && work.exited - work.deadline < 0;
    }

    private Completion execute(Revision base,double time,double target,Frame previous,Frame frozen,boolean refresh,LiveRequest work,long worldTick,long deadlineNanos) {
        double committedTime = time;
        try {
            time = SolveRecoveryPolicy.liveStart(worldTick, time);
            if (time > target) throw new SimulationFailure(Status.REJECTED, "World tick precedes physical state");
            var edits = inputs.edits(base, previous, frozen, refresh, time, target);
            work.circuitUpdate = edits.stream().anyMatch(edit -> !(edit instanceof IntervalInputs));
            Revision last = edits.isEmpty() ? base : edits.getLast().revision();
            candidateWatermark = Math.incrementExact(Math.max(candidateWatermark, last.sequence()));
            var next = new Revision(last.session(), last.topology(), last.parameters(), candidateWatermark);
            var request = new TickRequest(base, next, worldTick, Math.max(0, time - worldTick * 0.05), target - time, edits);
            return solveWorldTick(request, committedTime, frozen, deadlineNanos, work);
        } catch (SimulationFailure failed) {
            return new Failure(failed.diagnostic(),failed);
        } catch (IllegalArgumentException | ArithmeticException failed) {
            return new Failure(new Diagnostic(Status.REJECTED,failed.getMessage()),failed);
        }
    }

    private Completion solveWorldTick(TickRequest request,double accepted,Frame frozen,long deadlineNanos,LiveRequest work) {
        Optional<Observations> result;
        work.nativeStarted = System.nanoTime();
        try {
            do {result=backend.prepareTick(request, deadlineNanos);} while(result.isEmpty());
        } finally {
            work.nativeEnded = System.nanoTime();
            statistics.recordNative(work.nativeEnded - work.nativeStarted);
        }
        var observations=result.get();
        var boundary=observations.accepted();
        if (boundary.diagnostic().status() != Status.READY
                && !(boundary.diagnostic().status() == Status.PARTIAL && !observations.events().isEmpty())) {
            TickDecision.discard(request.base(), boundary).confirm(backend);
            throw new SimulationFailure(boundary.diagnostic());
        }
        double start=request.worldTick()*0.05+request.offset();
        if(!boundary.revision().equals(request.revision()) || boundary.start()!=start || boundary.end()<accepted
                || boundary.requestedEnd()!=start+request.seconds())
        {
            TickDecision.discard(request.base(), boundary).confirm(backend);
            throw new SimulationFailure(Status.REJECTED,"Native tick completion differs from captured request");
        }
        return new Candidate(request.base(), frozen, observations);
    }
}
