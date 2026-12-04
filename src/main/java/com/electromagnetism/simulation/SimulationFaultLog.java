package com.electromagnetism.simulation;

import org.slf4j.LoggerFactory;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Log the first failure and changes of cause. Repeated identical failures share one diagnostic. */
public final class SimulationFaultLog {
    private static final java.util.regex.Pattern BRANCH=java.util.regex.Pattern.compile("branch=([a-f0-9-]{36})");
    private String reported;

    static java.util.Set<java.util.UUID> residualBranches(String reason) {
        var ids=new java.util.TreeSet<java.util.UUID>();
        var matcher=BRANCH.matcher(reason);
        while(matcher.find())ids.add(java.util.UUID.fromString(matcher.group(1)));
        return ids;
    }

    public static String identity(Diagnostic diagnostic) {
        String reason=diagnostic.reason();
        int details=reason.indexOf(" | residual ");
        return diagnostic.status()+" "+(details<0 ? reason : reason.substring(0,details)+residualBranches(reason));
    }

    public synchronized void report(String context, Diagnostic diagnostic, Throwable cause) {
        String identity=identity(diagnostic);
        if (identity.equals(reported)) return;
        reported = identity;
        LoggerFactory.getLogger("Electromagnetism/Simulation").error(
                context + ": " + diagnostic.status() + ": " + diagnostic.reason(),
                cause == null ? new SimulationFailure(diagnostic.status(), diagnostic.reason()) : cause);
    }

    public synchronized void recovered() { reported = null; }
}
