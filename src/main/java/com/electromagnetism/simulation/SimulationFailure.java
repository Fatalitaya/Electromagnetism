package com.electromagnetism.simulation;

import static com.electromagnetism.simulation.SimulationProtocol.*;

/**
 * Propagate native and contract errors as unavailable readings so instruments cannot display a
 * failure as zero.
 */
public final class SimulationFailure extends IllegalStateException {
    private final Diagnostic diagnostic;
    private final boolean uncertain;
    public SimulationFailure(Status status, String reason) {
        this(new Diagnostic(status,reason));
    }
    public SimulationFailure(Diagnostic diagnostic) {
        this(diagnostic, false);
    }
    private SimulationFailure(Diagnostic diagnostic, boolean uncertain) {
        super(diagnostic.reason());
        this.uncertain = uncertain;
        this.diagnostic=diagnostic;
    }
    static SimulationFailure uncertain(Throwable cause) {
        var failure = new SimulationFailure(new Diagnostic(Status.UNAVAILABLE,
                "Unconfirmed native repartition: " + cause.getMessage()), true);
        failure.initCause(cause);
        return failure;
    }
    boolean uncertain() { return uncertain; }
    public Diagnostic diagnostic() { return diagnostic; }
}
