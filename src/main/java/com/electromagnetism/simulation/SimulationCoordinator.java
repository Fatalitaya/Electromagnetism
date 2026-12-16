package com.electromagnetism.simulation;

import java.util.*;
import com.electromagnetism.simulation.SolveScheduler.Completion;
import com.electromagnetism.simulation.SolveScheduler.Candidate;
import com.electromagnetism.simulation.SolveScheduler.LiveRequest;
import java.util.concurrent.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/**
 * Each fault domain's creating thread validates results and delivers world effects. The executor
 * handles numerical work.
 */
public final class SimulationCoordinator implements AutoCloseable {
    public record Frame(List<DeviceInput> devices,List<Branch> branches,List<String> blockers,
                        RemovalDisposition removalDisposition,List<WaveformChannel> waveforms,WorldRecipients recipients) {
        public Frame(List<DeviceInput> devices,List<Branch> branches,List<String> blockers,RemovalDisposition removalDisposition,List<WaveformChannel> waveforms) {
            this(devices,branches,blockers,removalDisposition,waveforms,WorldRecipients.EMPTY);
        }
        public Frame(List<DeviceInput> devices,List<Branch> branches,List<String> blockers,RemovalDisposition removalDisposition) {
            this(devices,branches,blockers,removalDisposition,List.of());
        }
        public Frame {
            devices=List.copyOf(devices);branches=List.copyOf(branches);blockers=List.copyOf(blockers);
            waveforms=List.copyOf(waveforms);
            Objects.requireNonNull(removalDisposition);Objects.requireNonNull(recipients);
            if (devices.size()>4096 || branches.size()>MAX_BRANCHES || blockers.size()>4096 || waveforms.size()>32)
                throw new IllegalArgumentException("World capture resource limit exceeded");
            if(devices.stream().anyMatch(d->d.ports().size()>4096 || d.parameters().size()>4096)
                    || branches.stream().anyMatch(b->b.additionalPorts().size()>4096 || b.parameters().size()>4096))
                throw new IllegalArgumentException("World input field count exceeds frame encoding limit");
        }
    }
    private final SimulationFaultLog faults=new SimulationFaultLog();
    private void reportFailure(Throwable cause) {
        var positions=new TreeMap<UUID,String>();
        Frame capture=current!=null?current:installed;
        if(capture!=null)for(var id:SimulationFaultLog.residualBranches(diagnostic.reason())) {
            var owner=capture.recipients().branches().get(id);
            Long packed=owner==null?null:capture.recipients().positions().get(owner);
            if(packed!=null)positions.put(id,"("+(packed>>38)+","+(packed<<52>>52)+","+(packed<<26>>38)+")");
        }
        faults.report("Electrical simulation revision="+revision+(positions.isEmpty()?"":", branch BlockPos="+positions)+", acceptedSeconds="+acceptedTime+", targetSeconds="+measuredWindowEnd,diagnostic,cause);
    }
    private final Thread owner=Thread.currentThread();
    private final SimulationBackend backend;
    private final SolveScheduler scheduler;
    private Revision revision;
    private double acceptedTime;
    private Frame installed,current;
    private final TickTransaction transaction = new TickTransaction();
    private final SolveRecoveryPolicy recovery = new SolveRecoveryPolicy();
    private SolveAudit audit;
    private long liveWindowCaptureNanos;
    void auditTo(SolveAudit audit) { this.audit = audit; }
    private void audit(String outcome, String reason, long nanos, long cancellationNanos) {
        audit(outcome, reason, nanos, cancellationNanos, transaction.request());
    }

    private void audit(String outcome, String reason, long nanos, long cancellationNanos, LiveRequest request) {
        if (audit != null) audit.record(revision.session(), outcome, reason, nanos, cancellationNanos,
                request != null && request.circuitUpdate);
    }

    private void rememberFault(Frame input) {
        recovery.fail(input, diagnostic, transaction.request(), statistics.lastSolveNanos(), worldTick);
    }

    private void reapExpired() {
        if (!transaction.exited()) return;
        var request = transaction.request();
        try {
            transaction.reap(backend);
        } catch (SimulationFailure failure) {
            diagnostic = failure.diagnostic();
            reportFailure(failure);
            return;
        }
        recovery.workerExited(request);
        audit("timeoutExit", recovery.lastFault().reason(), request.started == 0 ? -1 : request.exited - request.started,
                Math.max(0, request.exited - request.deadline), request);
    }

    private Frame measuredFrame;

    UUID solvingSession(UUID branch) {
        return measuredFrame != null && measuredFrame.branches().stream().anyMatch(b -> b.id().equals(branch)) ? revision.session() : null;
    }
    private final TickStatistics statistics = new TickStatistics();
    long lastSolveNanos() { return statistics.lastSolveNanos(); }
    private long lastCapturedTick=Long.MIN_VALUE;
    private boolean refreshAfterConfirmation;
    private final WorldEffectDelivery effects = new WorldEffectDelivery();
    private long worldTick;
    private double measuredWindowEnd=Double.NaN;
    public record TickProgress(UUID session, long tick, long lastCompletedTick, long completedTicks,
                               long attemptedTicks, int consecutiveSkips, Diagnostic diagnostic,
                               long lastSolveStartNanos, long lastSolveNanos, long lastWorkerId,
                               long lastWindowWallNanos, long queueNanos, long nativeNanos,
                               long waitNanos, long deliveryNanos, Progress inputProgress,
                               Diagnostic lastFault, long lastFaultNanos, double skippedLiveSeconds) {}
    TickProgress tickProgress(){
        return statistics.snapshot(revision.session(), worldTick, status(), progress(), recovery.lastFault(), recovery.lastFaultNanos(), recovery.skippedSeconds());
    }
    void startWorldTick(long tick) {
        owner();
        if (liveWindowCaptureNanos == 0 && audit != null) liveWindowCaptureNanos = audit.captureStartedNanos;
        reapExpired();
        if (statistics.hasStarted() && worldTick == tick) return;
        measuredFrame=null;
        statistics.startTick(transaction.isolated());
        worldTick=tick;
    }
    private Diagnostic diagnostic;
    private boolean closed;

    SimulationCoordinator(SimulationBackend backend, Executor executor, Snapshot snapshot, AcceptedWorldBoundary boundary) {
        this(backend, executor, snapshot.revision(), snapshot.acceptedTime(), boundary.installed());
        effects.restore(boundary);
        backend.restoreWorld(snapshot, effects.pendingEvents());
        refreshAfterConfirmation = true;
    }

    SimulationCoordinator(SimulationBackend backend, Executor executor, Revision revision, double time, Frame frame) {
        this.backend = backend;
        scheduler = new SolveScheduler(backend, executor, statistics);
        this.revision = revision;
        acceptedTime = time;
        installed = current = Objects.requireNonNull(frame);
        diagnostic = backend.availability();
    }

    Revision revision(){owner();return revision;}
    void relinquish(){owner();if(!canRepartition())throw new IllegalStateException("Active repartition source");closed=true;}
    private void owner() {
        if (Thread.currentThread()!=owner) throw new IllegalStateException("World boundary called off owner thread");
        if (closed) throw new IllegalStateException("Closed world coordinator");
    }
    public boolean exchangeEnergy(Frame live,UUID branch,double joules,double maximumJoules,boolean commit) {
        owner();
        if (!canExchangeEnergy() || !live.equals(installed)) return false;
        var next=new Revision(revision.session(),revision.topology(),revision.parameters(),commit?Math.incrementExact(revision.sequence()):revision.sequence());
        try {
            boolean result=backend.exchangeEnergy(next,branch,joules,maximumJoules,commit);
            if(result && commit)revision=next;
            return result;
        } catch(SimulationFailure failed) {
            diagnostic=failed.diagnostic();
            reportFailure(failed);
            return false;
        }
    }
    public Diagnostic status(){
        owner();
        return diagnostic;
    }

    public record Progress(double acceptedTime, List<UUID> pendingEvents) {}

    public Progress progress() {
        owner();
        return new Progress(acceptedTime, effects.pendingEvents());
    }

    public Frame acceptedFrame(){owner();return installed;}
    public double acceptedTime(){owner();return acceptedTime;}
    boolean readyForDelivery() {
        owner();return effects.awaitingEffects()!=null || transaction.ready()
                || effects.pending();
    }
    boolean faulted() {
        owner();return recovery.failed() || effects.phase() != WorldEffectDelivery.Phase.IDLE || diagnostic.status()==Status.REJECTED
                || diagnostic.status()==Status.UNSUPPORTED || diagnostic.status()==Status.UNAVAILABLE;
    }
    public boolean hasPendingTask(){owner();return transaction.active();}
    public Optional<Branch> acceptedBranch(UUID branch) {
        owner();return installed==null?Optional.empty():installed.branches().stream().filter(b->b.id().equals(branch)).findFirst();
    }
    public boolean canExchangeEnergy() {
        return !recovery.failed() && canRepartition() && diagnostic.status()==Status.READY;
    }
    boolean canRepartition() {
        owner();
        return transaction.idle() && effects.phase() == WorldEffectDelivery.Phase.IDLE;
    }

    void tick(Frame frozen, long captureTick) {
        owner();current=Objects.requireNonNull(frozen);
        if(lastCapturedTick==captureTick || hasPendingTask() || effects.phase() != WorldEffectDelivery.Phase.IDLE)return;
        lastCapturedTick=captureTick;
        if(!frozen.blockers().isEmpty()) {
            diagnostic=new Diagnostic(Status.UNSUPPORTED,String.join("; ",frozen.blockers()));
            return;
        }
        if (transaction.isolated()) {
            audit("isolated", transaction.exited() ? diagnostic.reason() : "Timed-out worker is exiting", -1, -1);
            return;
        }
        if (recovery.defer(frozen, worldTick)) {
            audit("backoff", recovery.lastFault().reason(), -1, -1);
            return;
        }
        measuredWindowEnd=captureTick*0.05+0.05;
        long startedNanos = statistics.startWindow();
        liveWindowCaptureNanos = audit == null ? startedNanos : audit.captureStartedNanos;
        startLiveSolve(frozen, captureTick, measuredWindowEnd, false);
    }

    private void startLiveSolve(Frame frozen, long tick, double target, boolean continuation) {
        measuredFrame = frozen;
        var request = new LiveRequest(continuation);
        try {
            transaction.start(scheduler.submit(revision, acceptedTime, target, installed, frozen,
                    refreshAfterConfirmation, request, tick), request, frozen);
        } catch (RejectedExecutionException full) {
            diagnostic = new Diagnostic(Status.REJECTED, "Solver queue full");
            recovery.fail(frozen, diagnostic, request, statistics.lastSolveNanos(), worldTick);
            audit("isolated", diagnostic.reason(), -1, -1);
        }
    }

    private Candidate prepared() {
        awaitNumericalWork();
        return transaction.prepared();
    }

    double firstEventTime() {
        var trial=prepared();
        return trial==null || trial.observations().events().isEmpty()
                ? Double.POSITIVE_INFINITY : trial.time();
    }

    boolean shortenCandidate(Frame input,double boundary) {
        var trial=prepared();
        if(trial==null || trial.time()<=boundary)return false;
        var request = transaction.request();
        transaction.shorten(trial, backend);
        startLiveSolve(input, worldTick, boundary, request != null && request.continuation);
        return true;
    }

    boolean canCarryComplete(Frame live, double end) {
        if (transaction.decision() != null || transaction.hasRetained()) return false;
        var trial = prepared();
        return trial != null && revision.equals(trial.stagedBase()) && trial.time() == end
                && trial.diagnostic().status() == Status.READY
                && trial.observations().accepted().requestedEnd() == end
                && trial.observations().events().isEmpty()
                && live.blockers().isEmpty() && trial.installed().equals(live);
    }

    void prepareDeferredPrefix(Frame input, double boundary) {
        shortenCandidate(input, boundary);
        var prefix = prepared();
        // A different integration endpoint must never introduce a retroactive event.
        if (prefix != null
                && (prefix.time() != boundary || !prefix.observations().events().isEmpty())) {
            transaction.decide(TickDecision.discard(prefix));
        }
    }

    boolean hasReusableCandidate() {
        var prefix=prepared();
        return transaction.hasRetained() && prefix!=null
                && prefix.observations().events().isEmpty();
    }

    boolean retainedMatches(Frame live) { return transaction.retainedMatches(live); }

    void releaseRetained() {
        if (!transaction.isolated()) transaction.releaseRetained(backend);
    }

    void restoreRetained() { transaction.restoreRetained(backend); }

    void discardCarried() {
        var trial = prepared();
        if (trial == null) return;
        if (transaction.decision() == null) transaction.decide(TickDecision.discard(trial));
        confirmDecision();
        transaction.finish();
    }

    void confirmDecision() { transaction.confirm(backend); }

    void validateCandidate(Frame live) {
        var trial = prepared();
        if (trial != null && transaction.decision() == null)
            transaction.decide(TickDecision.validate(trial, revision, live));
    }

    void resumeWindow(Frame live,long tick) {
        startWorldTick(tick);
        measuredWindowEnd=tick*0.05+0.05;
        lastCapturedTick=tick;
        statistics.resumeWindow();
        if (audit != null) liveWindowCaptureNanos = audit.captureStartedNanos;
        startLiveSolve(live, tick, measuredWindowEnd, true);
    }

    enum DeliveryStatus { COMPLETE, RECAPTURE, BLOCKED_BEFORE_SINK }

    record DeliveryResult(DeliveryStatus status, Frame updatedWorld) {
        static final DeliveryResult COMPLETE = new DeliveryResult(DeliveryStatus.COMPLETE, null);
        static final DeliveryResult RECAPTURE = new DeliveryResult(DeliveryStatus.RECAPTURE, null);
        static final DeliveryResult BLOCKED = new DeliveryResult(DeliveryStatus.BLOCKED_BEFORE_SINK, null);
    }

    DeliveryResult finishLiveTick(Frame live, DeliverySink sink) {
        owner();
        current = Objects.requireNonNull(live);
        awaitNumericalWork();
        if (transaction.active() && !consumeCompletion(live)) return DeliveryResult.COMPLETE;
        if (effects.awaitingEffects() != null && !tryApplyAwaitingEffects(live, sink)) {
            // Once the sink was invoked even a failed call may have changed the world.
            return live.blockers().isEmpty() ? DeliveryResult.RECAPTURE : DeliveryResult.BLOCKED;
        }
        if (effects.pending()) {
            try {
                acknowledgeBoundary();
                refreshAfterConfirmation = true;
                diagnostic = backend.availability();
                recordCompletedWindow(acceptedTime);
            } catch (SimulationFailure failure) {
                diagnostic = failure.diagnostic();
                reportFailure(failure);
            }
        }
        return new DeliveryResult(DeliveryStatus.COMPLETE, effects.takeUpdatedFrame());
    }

    private void failRemainingWindow(String reason) {
        diagnostic=new Diagnostic(Status.REJECTED,reason);
        rememberFault(measuredFrame == null ? current : measuredFrame);
        reportFailure(null);
    }

    private void resolveAcceptedBoundary() {
        owner();
        if (effects.applying()) throw new IllegalStateException("World delivery is in progress");
        if (transaction.decision() != null) {
            // Resolve an uncertain disposition exactly as issued. Never commit an unclassified trial.
            confirmDecision();
            if (transaction.decision().accept() && !consumeCompletion(current))
                throw new SimulationFailure(diagnostic);
        }
    }

    FaultDomainManager.SavedDomain checkpoint(Set<DeviceId> members) {
        resolveAcceptedBoundary();
        Snapshot snapshot;
        try {
            snapshot = backend.snapshot(revision);
        } catch (SimulationFailure failure) {
            // A lost commit response can leave native state one boundary ahead of Java.
            if (!effects.pending()) throw failure;
            acknowledgeBoundary();
            snapshot = backend.snapshot(revision);
        }
        return new FaultDomainManager.SavedDomain(snapshot, effects.boundary(installed).encode(revision, acceptedTime), members);
    }

    void awaitNumericalWork() {
        owner();
        if (transaction.active() && transaction.request() != null && !transaction.request().measured) {
            var task = transaction.task();
            var request = transaction.request();
            long start=System.nanoTime();
            try {
                boolean finished = scheduler.await(task, request);
                request.measured = true;
                if (audit != null) audit.measured(request);
                if (!finished) {
                    diagnostic = new Diagnostic(Status.REJECTED, "Solver request exceeded " + SolveRecoveryPolicy.TIMEOUT_MILLIS + " ms deadline");
                    rememberFault(transaction.submitted());
                    reportFailure(null);
                    audit("timeout", diagnostic.reason(), -1, -1);
                    transaction.expire();
                    reapExpired();
                } else {
                    var result = task.isCompletedExceptionally() ? null : task.getNow(null);
                    boolean solved = result instanceof Candidate;
                    audit(solved ? "solved" : "failed", result == null ? "Solver worker failed" : result.diagnostic().reason(),
                            request.exited - request.started, -1);
                }
            }
            finally {
                long elapsed = System.nanoTime() - start;
                statistics.recordWait(elapsed);
                if (audit != null) audit.waitNanos += elapsed;
            }
        }
    }

    private void acknowledgeBoundary() {
        long start = System.nanoTime();
        try {
            revision = effects.acknowledge(backend, revision);
        } finally {
            if (audit != null) audit.protectionNanos += System.nanoTime() - start;
        }
    }

    @FunctionalInterface
    public interface DeliverySink {
        DeliveryReceipt apply(Frame historical, Frame live, Observations observations,
                              java.util.function.BiConsumer<List<UUID>,Frame> destroyed);
    }

    private boolean consumeCompletion(Frame live) {
        if (!transaction.ready()) return false;
        var request = transaction.request();
        if (request != null && !request.measured) {
            awaitNumericalWork();
            if (!transaction.active()) return false;
        }

        Completion outcome;
        try {
            outcome = transaction.task().join();
        } catch (CompletionException failed) {
            diagnostic = new Diagnostic(
                    Status.REJECTED,
                    "Native worker failed: " + failed.getCause()
            );
            rememberFault(transaction.submitted());
            transaction.finish();
            reportFailure(failed.getCause());
            if(failed.getCause() instanceof Error error)throw error;
            return false;
        }

        Frame submitted = transaction.submitted();
        if (!(outcome instanceof Candidate completed)) {
            transaction.finish();
            diagnostic = outcome.diagnostic();
            recovery.fail(submitted, diagnostic, request, statistics.lastSolveNanos(), worldTick);
            reportFailure(((SolveScheduler.Failure) outcome).cause());
            return false;
        }
        if (transaction.decision() == null)
            transaction.decide(TickDecision.validate(completed, revision, live));
        var decision = transaction.decision();
        try { confirmDecision(); }
        catch(SimulationFailure failure) {
            // The response may have been lost after the native disposition. Keep the
            // completion so the next delivery pass can replay that exact disposition.
            diagnostic = failure.diagnostic();
            reportFailure(failure);
            return false;
        }
        transaction.finish();
        if (!decision.accept()) {
            audit("discarded", "Candidate no longer matches world bindings or revision", -1, -1, request);
            if (!live.blockers().isEmpty()) failRemainingWindow(String.join("; ",live.blockers()));
            else if (!revision.equals(completed.stagedBase())) failRemainingWindow("Tick revision changed before delivery");
            else failRemainingWindow("Captured inputs changed before boundary delivery");
            return false;
        }
        return installAccepted(completed);
    }

    private boolean installAccepted(Candidate completed) {
        recovery.accepted(acceptedTime, completed.observations().accepted().start());
        revision = completed.revision();
        acceptedTime = completed.time();
        installed = completed.installed();

        diagnostic = completed.diagnostic();
        if (diagnostic.status() == Status.READY) faults.recovered();
        refreshAfterConfirmation = false;
        effects.accept(completed.observations());
        return true;
    }

    private boolean tryApplyAwaitingEffects(
            Frame live,
            DeliverySink sink
    ) {
        Observations result = effects.awaitingEffects();

        if (result == null) return true;
        if (!live.blockers().isEmpty()) {
            diagnostic = new Diagnostic(Status.UNSUPPORTED, String.join("; ", live.blockers()));
            return false;
        }

        if (!result.accepted().revision().equals(revision)
                || result.accepted().end() != acceptedTime) {
            diagnostic = new Diagnostic(Status.REJECTED, "Retained observations do not match the accepted native boundary");
            reportFailure(null);
            throw new SimulationFailure(Status.REJECTED,"Retained observations do not match the accepted native boundary");
        }

        List<EffectReceipt> confirmed;

        long deliveryStart=System.nanoTime();
        try {
            confirmed = effects.apply(installed, live, sink);
        } catch (RuntimeException failure) {
            diagnostic = new Diagnostic(
                    Status.REJECTED,
                    "World effect application failed: " + failure.getMessage()
            );
            reportFailure(failure);
            return false;
        } finally {
            long elapsed = System.nanoTime() - deliveryStart;
            statistics.recordDelivery(elapsed);
            if (audit != null) audit.deliveryNanos += elapsed;
        }

        try {
            installed = effects.settle(installed, confirmed);
        } catch (SimulationFailure failure) {
            diagnostic = failure.diagnostic();
            reportFailure(null);
            return false;
        }
        if (effects.awaitingEffects() != null) {
            diagnostic = new Diagnostic(Status.PARTIAL, "Protection events await world confirmation");
            return false;
        }

        recovery.recovered();
        if (audit != null) audit.delivered(revision.session(), liveWindowCaptureNanos);
        if (result.accepted().diagnostic().status() == Status.READY)
            recordCompletedWindow(result.accepted().end());
        diagnostic = result.accepted().diagnostic();
        return true;
    }

    private void recordCompletedWindow(double end) {
        if (end != measuredWindowEnd) return;
        statistics.completeWindow(worldTick, end, end == measuredWindowEnd);
    }

    /** Deliver mechanical control only when the branch's input and dependencies still match. */
    public static boolean currentMechanicalBranch(Frame live,Frame historical,UUID id) {
        return MechanicalOutputPolicy.isCurrent(live,historical,id);
    }

    public static boolean sameBindings(Frame live, Frame historical) {
        return CapturedTickInputs.sameBindings(live, historical);
    }

    @Override public void close() {
        resolveAcceptedBoundary();
        transaction.drain(backend);
        backend.destroy(revision.session());
        closed = true;
    }
}
