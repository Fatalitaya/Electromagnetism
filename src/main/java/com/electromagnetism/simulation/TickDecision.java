package com.electromagnetism.simulation;

import com.electromagnetism.simulation.SimulationCoordinator.Frame;
import com.electromagnetism.simulation.SolveScheduler.Completion;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** One decision survives a lost response, a group retry or a checkpoint. */
final class TickDecision {
    private final Revision base;
    private final Accepted candidate;
    private final boolean accept;
    private boolean confirmed;

    private TickDecision(Revision base, Accepted candidate, boolean accept) {
        this.base = base;
        this.candidate = candidate;
        this.accept = accept;
    }

    static TickDecision validate(Completion trial, Revision current, Frame live) {
        return new TickDecision(trial.stagedBase(), trial.observations().accepted(), current.equals(trial.stagedBase())
                && live.blockers().isEmpty() && trial.installed().equals(live));
    }

    static TickDecision discard(Completion trial) {
        return discard(trial.stagedBase(), trial.observations().accepted());
    }

    static TickDecision discard(Revision base, Accepted candidate) {
        return new TickDecision(base, candidate, false);
    }

    boolean accept() { return accept; }

    void confirm(SimulationBackend backend) {
        if (confirmed) return;
        backend.resolveTick(base, candidate, accept);
        confirmed = true;
    }
}
