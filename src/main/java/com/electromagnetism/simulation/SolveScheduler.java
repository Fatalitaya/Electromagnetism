package com.electromagnetism.simulation;

import java.util.*;
import java.util.concurrent.*;
import com.electromagnetism.simulation.SimulationCoordinator.Frame;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Serializes one domain's numerical requests. Workers only receive captured inputs. */
final class SolveScheduler {
    record Completion(Revision revision,double time,Frame installed,Observations observations,Diagnostic diagnostic,Throwable failure,Revision stagedBase) {
        Completion(Revision revision,double time,Frame installed,Observations observations,Diagnostic diagnostic,Throwable failure) {
            this(revision,time,installed,observations,diagnostic,failure,null);
        }
    }

    private final CapturedTickInputs inputs = new CapturedTickInputs();
    private final SimulationBackend backend;
    private final Executor executor;
    private final TickStatistics statistics;
    private final int maxSteps;
    private final long budgetNanos;
    private final boolean blockingWorld;
    // Updated by successive workers, ordered by the previous task's completion.
    private long candidateWatermark;

    SolveScheduler(SimulationBackend backend, Executor executor, TickStatistics statistics, int maxSteps, long budgetNanos) {
        this.backend = backend;
        this.executor = Objects.requireNonNull(executor);
        this.statistics = statistics;
        this.maxSteps = maxSteps;
        this.budgetNanos = budgetNanos;
        this.blockingWorld = maxSteps == SimulationCoordinator.UNLIMITED_STEPS && budgetNanos == SimulationCoordinator.UNLIMITED_NANOS;
    }

    private static final long TIMEOUT_NANOS = TimeUnit.MILLISECONDS.toNanos(40);
    static final class LiveRequest {
        final long submitted = System.nanoTime();
        final long deadline = submitted + TIMEOUT_NANOS;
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
        boolean bounded = work != null && backend.stagesTicks();
        return CompletableFuture.supplyAsync(() -> {
            long start = System.nanoTime();
            try {
                if (work != null) {
                    work.started = start;
                    statistics.recordQueue(start - work.submitted);
                    if (bounded && start - work.deadline >= 0)
                        throw new SimulationFailure(Status.REJECTED, "Deadline expired in solver queue");
                }
                return execute(base, time, target, previous, frozen, refresh, work, tick,
                        bounded ? work.deadline : Long.MAX_VALUE);
            } finally {
                statistics.finishSolve(start);
                if (work != null) work.exited = System.nanoTime();
            }
        }, executor);
    }

    boolean await(CompletableFuture<Completion> task, LiveRequest work) {
        if (work == null || !backend.stagesTicks()) {
            try { task.join(); }
            catch (CompletionException failed) { /* The owner inspects the failure at delivery. */ }
            return true;
        }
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
        boolean liveTick = work != null;
        Revision committed=base;
        Frame installedFrame=previous;
        double committedTime=time;
        try {
            if (previous==null && committed.sequence()>0 && !liveTick) {
                var probe=new Revision(committed.session(),committed.topology(),committed.parameters(),Math.addExact(committed.sequence(),1));
                backend.advanceTo(new Advance(probe,time,time,maxSteps,budgetNanos));committed=probe;
                var events=backend.readObservations(committed);
                if (!events.events().isEmpty()) return new Completion(committed,time,frozen,events,
                        new Diagnostic(Status.PARTIAL,"Restored protection boundary awaits world confirmation"),null);
            }
            if(liveTick) {
                time=Math.max(worldTick*0.05,time);
                if(time>target)throw new SimulationFailure(Status.REJECTED,"World tick precedes physical state");
            }
            var edits = inputs.edits(committed, previous, frozen, refresh, time, target, liveTick, blockingWorld);
            // A changing shaft speed or audio sample is ordinary per-tick work.
            // Classify the edits sent to the solver, including boundary rebuilds after protection.
            if (liveTick) {
                for (var edit : edits) {
                    if (!(edit instanceof IntervalInputs)) {
                        work.circuitUpdate = true;
                        break;
                    }
                }
            }
            Revision last=edits.isEmpty()?committed:edits.getLast().revision();
            var next=new Revision(last.session(),last.topology(),last.parameters(),Math.incrementExact(liveTick ? Math.max(candidateWatermark,last.sequence()) : last.sequence()));
            Observations observations;
            if(liveTick) {
                candidateWatermark=next.sequence();
                var request=new TickRequest(committed,next,worldTick,Math.max(0,time-worldTick*0.05),target-time,edits);
                return solveWorldTick(request,committedTime,frozen,deadlineNanos,work);
            } else {
                for(var edit:edits) {
                    switch(edit) {
                        case WaveformSubscription subscription -> backend.subscribeWaveforms(subscription);
                        case Topology topology -> backend.applyBoundary(topology);
                        case Parameters parameters -> backend.setParameters(parameters);
                        case IntervalInputs interval -> {
                            installedFrame=frozen;
                            backend.setInterval(interval);
                        }
                    }
                    committed=edit.revision();
                    if(edit==edits.getLast())installedFrame=frozen;
                }
                var accepted=backend.advanceTo(new Advance(next,time,target,maxSteps,budgetNanos));
                committed=accepted.revision();
                committedTime=accepted.end();
                observations=backend.readObservations(committed);
            }
            var accepted=observations.accepted();
            return new Completion(accepted.revision(),accepted.end(),frozen,observations,accepted.diagnostic(),null);
        } catch (SimulationFailure failed) {
            return new Completion(committed,committedTime,installedFrame,null,failed.diagnostic(),failed);
        } catch (IllegalArgumentException | ArithmeticException failed) {
            return new Completion(committed,committedTime,installedFrame,null,new Diagnostic(Status.REJECTED,failed.getMessage()),failed);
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
        if (backend.stagesTicks() && boundary.diagnostic().status() != Status.READY
                && !(boundary.diagnostic().status() == Status.PARTIAL && !observations.events().isEmpty())) {
            TickDecision.discard(request.base(), boundary).confirm(backend);
            throw new SimulationFailure(boundary.diagnostic());
        }
        double start=request.worldTick()*0.05+request.offset();
        if(!boundary.revision().equals(request.revision()) || boundary.start()!=start || boundary.end()<accepted
                || boundary.requestedEnd()!=start+request.seconds())
        {
            if(backend.stagesTicks())TickDecision.discard(request.base(), boundary).confirm(backend);
            throw new SimulationFailure(Status.REJECTED,"Native tick completion differs from captured request");
        }
        return new Completion(boundary.revision(),boundary.end(),frozen,observations,boundary.diagnostic(),null,backend.stagesTicks()?request.base():null);
    }
}
