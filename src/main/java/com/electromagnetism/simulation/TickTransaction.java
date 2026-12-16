package com.electromagnetism.simulation;

import java.util.Objects;
import java.util.concurrent.CompletableFuture;
import com.electromagnetism.simulation.SimulationCoordinator.Frame;
import com.electromagnetism.simulation.SolveScheduler.Completion;
import com.electromagnetism.simulation.SolveScheduler.Candidate;
import com.electromagnetism.simulation.SolveScheduler.LiveRequest;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Owner-thread state. A retained full window may coexist with a shorter prefix. */
final class TickTransaction {
    private sealed interface State permits Idle, Active, Expired {}
    private enum Idle implements State { INSTANCE }
    private record Active(CompletableFuture<Completion> task, LiveRequest request,
                          Frame submitted, TickDecision decision) implements State {}
    private record Expired(CompletableFuture<Completion> task, LiveRequest request) implements State {}

    private State state = Idle.INSTANCE;
    private Candidate retained;

    boolean active() { return state instanceof Active; }
    boolean isolated() { return state instanceof Expired; }
    boolean idle() { return state == Idle.INSTANCE && retained == null; }
    boolean ready() { return state instanceof Active work && work.task.isDone(); }
    boolean exited() { return state instanceof Expired late && late.task.isDone(); }
    CompletableFuture<Completion> task() { return ((Active) state).task; }
    Frame submitted() { return ((Active) state).submitted; }
    LiveRequest request() {
        return switch (state) {
            case Active work -> work.request;
            case Expired late -> late.request;
            case Idle ignored -> null;
        };
    }

    void start(CompletableFuture<Completion> task, LiveRequest request, Frame submitted) {
        if (state != Idle.INSTANCE) throw new IllegalStateException("Outstanding numerical request");
        state = new Active(Objects.requireNonNull(task), request, submitted, null);
    }

    /** Closing must not race a late worker or release a handle with an unresolved decision. */
    void drain(SimulationBackend backend) {
        if (state instanceof Expired late) {
            late.task.handle((result, failure) -> null).join();
            reap(backend);
        }
        if (active()) {
            task().handle((result, failure) -> null).join();
            var trial = prepared();
            if (trial != null) {
                if (decision() == null) decide(TickDecision.discard(trial));
                confirm(backend);
            }
            finish();
        }
        releaseRetained(backend);
    }

    void expire() {
        var active = (Active) state;
        state = new Expired(active.task, Objects.requireNonNull(active.request));
    }

    void reap(SimulationBackend backend) {
        var task = ((Expired) state).task;
        if (!task.isCompletedExceptionally()) {
            var late = task.join();
            if (late instanceof Candidate trial) TickDecision.discard(trial).confirm(backend);
        }
        releaseRetained(backend);
        state = Idle.INSTANCE;
    }

    Candidate prepared() {
        return ready() && !task().isCompletedExceptionally() && task().join() instanceof Candidate trial ? trial : null;
    }

    TickDecision decision() {
        return state instanceof Active work ? work.decision : null;
    }

    void decide(TickDecision decision) {
        var work = (Active) state;
        if (work.decision != null) throw new IllegalStateException("Candidate already classified");
        state = new Active(work.task, work.request, work.submitted, decision);
    }

    void confirm(SimulationBackend backend) {
        if (decision() != null) decision().confirm(backend);
    }

    void finish() {
        if (!ready()) throw new IllegalStateException("Cannot release unfinished work");
        state = Idle.INSTANCE;
    }

    void shorten(Candidate trial, SimulationBackend backend) {
        if (decision() != null && decision().accept())
            throw new SimulationFailure(Status.REJECTED, "Cannot shorten a confirmed boundary");
        if (retained == null) {
            backend.retainTick(trial.stagedBase(), trial.observations().accepted().revision(), false);
            retained = trial;
        } else {
            if (decision() == null) decide(TickDecision.discard(trial));
            confirm(backend);
        }
        finish();
    }

    boolean hasRetained() { return retained != null; }

    boolean retainedMatches(Frame live) {
        return retained != null && retained.installed().equals(live) && live.blockers().isEmpty();
    }

    void releaseRetained(SimulationBackend backend) {
        if (retained == null) return;
        TickDecision.discard(retained).confirm(backend);
        retained = null;
    }

    void restoreRetained(SimulationBackend backend) {
        if (decision() == null) decide(TickDecision.discard(prepared()));
        confirm(backend);
        backend.retainTick(retained.stagedBase(), retained.revision(), true);
        finish();
        start(CompletableFuture.completedFuture(retained), null, retained.installed());
        retained = null;
    }
}
