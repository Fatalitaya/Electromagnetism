package com.electromagnetism.simulation;

import java.util.*;
import com.electromagnetism.simulation.WorldInputHistory.PauseKind;
import com.electromagnetism.simulation.SolveScheduler.Completion;
import com.electromagnetism.simulation.SolveScheduler.LiveRequest;
import java.util.concurrent.*;
import java.util.function.Function;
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
                throw new IllegalArgumentException("World input field count exceeds history encoding limit");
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
        faults.report("Electrical simulation revision="+revision+(positions.isEmpty()?"":", branch BlockPos="+positions)+", acceptedSeconds="+acceptedTime+", targetSeconds="+history.target,diagnostic,cause);
    }
    private final Thread owner=Thread.currentThread();
    private final SimulationBackend backend;
    private final SolveScheduler scheduler;
    // Both wire budget fields set to their signed maxima request full native advancement of the
    // interval.
    static final int UNLIMITED_STEPS=Integer.MAX_VALUE;
    static final long UNLIMITED_NANOS=Long.MAX_VALUE;
    private final boolean blockingWorld;
    private Revision revision;
    private double acceptedTime,gameTime;
    private final WorldInputHistory history=new WorldInputHistory();
    private Frame installed,current;
    private final TickTransaction transaction = new TickTransaction();
    private final SolveRecoveryPolicy recovery = new SolveRecoveryPolicy();
    private boolean continuingWindow;
    private double skippedLiveSeconds;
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
    private boolean checkpointing;
    private boolean tickFailed;
    private long worldTick;
    private double measuredWindowEnd=Double.NaN;
    private boolean liveTick;
    public record TickProgress(UUID session, long tick, long lastCompletedTick, long completedTicks,
                               long attemptedTicks, int consecutiveSkips, Diagnostic diagnostic,
                               long lastSolveStartNanos, long lastSolveNanos, long lastWorkerId,
                               long lastWindowWallNanos, long queueNanos, long nativeNanos,
                               long waitNanos, long deliveryNanos, Progress inputProgress,
                               Diagnostic lastFault, long lastFaultNanos, double skippedLiveSeconds) {}
    TickProgress tickProgress(){
        return statistics.snapshot(revision.session(), worldTick, status(), progress(), recovery.lastFault(), recovery.lastFaultNanos(), skippedLiveSeconds);
    }
    void startWorldTick(long tick) {
        owner();
        liveTick=true;
        if (liveWindowCaptureNanos == 0 && audit != null) liveWindowCaptureNanos = audit.captureStartedNanos;
        reapExpired();
        if (statistics.hasStarted() && worldTick == tick) return;
        if(effects.phase(history) == WorldEffectDelivery.Phase.IDLE) {
            tickFailed=false;
            history.clearPause();
        }
        measuredFrame=null;
        statistics.startTick(transaction.isolated());
        worldTick=tick;
    }
    private Diagnostic diagnostic;
    private boolean closed;

    public SimulationCoordinator(SimulationBackend backend,Executor executor,int maxSteps,long budgetNanos) {
        this(backend,executor,maxSteps,budgetNanos,null);
    }
    public SimulationCoordinator(SimulationBackend backend,Executor executor,int maxSteps,long budgetNanos,Snapshot restored) {
        this(backend,executor,maxSteps,budgetNanos,restored,null);
    }
    public SimulationCoordinator(SimulationBackend backend,Executor executor,int maxSteps,long budgetNanos,Snapshot restored,byte[] inputHistory) {
        this(backend,executor,maxSteps,budgetNanos,restored,inputHistory,false,false);
    }
    SimulationCoordinator(SimulationBackend backend,Executor executor,int maxSteps,long budgetNanos,Snapshot restored,byte[] inputHistory,boolean tickBoundary,boolean worldRestore) {
        this.backend=Objects.requireNonNull(backend);
        if (maxSteps<=0 || budgetNanos<=0) throw new IllegalArgumentException("Work must be bounded");
        scheduler = new SolveScheduler(backend, executor, statistics, maxSteps, budgetNanos);
        blockingWorld=maxSteps==UNLIMITED_STEPS && budgetNanos==UNLIMITED_NANOS;
        diagnostic=backend.availability();
        if (diagnostic.status()==Status.READY) {
            if (restored==null) revision=new Revision(backend.create(),0,0,0);
            else {
                acceptedTime = restored.acceptedTime();
                installed = history.restoreBoundary(restored, inputHistory, tickBoundary, worldRestore, blockingWorld, effects);
                tickFailed = !blockingWorld && !history.entries.isEmpty();
                backend.restore(restored.revision().session(),restored);
                revision=restored.revision();
                refreshAfterConfirmation=worldRestore;
                gameTime=history.target;
            }
        }
    }
    SimulationCoordinator(SimulationBackend backend,Executor executor,int maxSteps,long budgetNanos,Revision adopted,double time,Frame frame) {
        this(backend,executor,maxSteps,budgetNanos,adopted,time,frame,0.0);
    }
    SimulationCoordinator(SimulationBackend backend,Executor executor,int maxSteps,long budgetNanos,Revision adopted,double time,Frame frame,double excluded) {
        this.backend=backend;
        scheduler = new SolveScheduler(backend, executor, statistics, maxSteps, budgetNanos);
        blockingWorld=maxSteps==UNLIMITED_STEPS && budgetNanos==UNLIMITED_NANOS;
        revision=adopted;acceptedTime=time;gameTime=time+excluded;history.target=gameTime;history.excludedSeconds=excluded;
        installed=frame;current=frame;diagnostic=backend.availability();
    }
    Revision revision(){owner();return revision;}
    void relinquish(){owner();if(hasPendingTask() || history.awaitingEffects!=null)throw new IllegalStateException("Active repartition source");closed=true;}
    private void owner() {
        if (Thread.currentThread()!=owner) throw new IllegalStateException("World boundary called off owner thread");
        if (closed) throw new IllegalStateException("Closed world coordinator");
    }
    public boolean exchangeEnergy(Frame live,UUID branch,double joules,double maximumJoules,boolean commit) {
        owner();
        if(recovery.failed() || hasPendingTask() || effects.applying() || installed==null || !live.equals(installed) || history.paused()
                || !history.entries.isEmpty() || history.awaitingEffects!=null || effects.pending()
                || Math.abs(uncompletedSeconds())>1e-12 || diagnostic.status()!=Status.READY)return false;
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
        if(diagnostic.status()==Status.REJECTED || diagnostic.status()==Status.UNAVAILABLE || diagnostic.status()==Status.UNSUPPORTED)return diagnostic;
        if(history.paused())return new Diagnostic(history.pausedFor(PauseKind.UNSUPPORTED)?Status.UNSUPPORTED:Status.PARTIAL,"Paused: "+history.pauseReason());
        if(diagnostic.status()==Status.READY && uncompletedSeconds()>1e-12)
            return new Diagnostic(Status.PARTIAL,"Historical world inputs await acceptance");
        return diagnostic;
    }
    public record Progress(double acceptedTime,double targetTime,double backlogSeconds,double excludedSeconds,int queuedBoundaries,int encodedBytes,
                           String pauseReason,double missingStart,double missingEnd,List<UUID> pendingEvents) {}
    public Progress progress() {
        owner();return new Progress(acceptedTime,gameTime-history.excludedSeconds,uncompletedSeconds(),history.excludedSeconds,history.entries.size(),history.bytes,
                history.pauseReason(),history.missingStart,history.missingEnd,history.awaitingEffects==null?effects.pendingEvents():
                        history.awaitingEffects.events().stream().map(ProtectionEvent::id).toList());
    }
    public Frame lastRecordedFrame(){owner();return history.entries.isEmpty()?installed:history.entries.getLast().frame();}
    public Frame acceptedFrame(){owner();return installed;}
    public double acceptedTime(){owner();return acceptedTime;}
    /** Track game time whose physical interval has yet to be accepted. */
    public double uncompletedSeconds(){owner();return Math.max(0,gameTime-history.excludedSeconds-acceptedTime);}
    boolean readyForDelivery() {
        owner();return history.awaitingEffects!=null || transaction.ready()
                || effects.pending();
    }
    boolean faulted() {
        owner();return recovery.failed() || tickFailed || history.paused() || diagnostic.status()==Status.REJECTED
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
        owner();return revision!=null && transaction.idle() && !effects.applying() && installed!=null
                && !history.paused() && history.entries.isEmpty() && history.awaitingEffects==null
                && !effects.pending() && uncompletedSeconds()<=1e-12;
    }

    /**
     * New world inputs may replace unaccepted work. Pending accepted effects must be delivered
     * first.
     */
    void beginTick() {
        owner();
        if(hasPendingTask() || effects.phase(history) != WorldEffectDelivery.Phase.IDLE
                || (history.paused() && history.missingStart<0))return;
        if(liveTick)return;
        if(!blockingWorld) {
            history.expireTick(acceptedTime);
            diagnostic=backend.availability();
        } else if(diagnostic.status()==Status.REJECTED || diagnostic.status()==Status.UNSUPPORTED
                || diagnostic.status()==Status.UNAVAILABLE) {
            history.expireHead(acceptedTime);
            diagnostic=backend.availability();
        }
        if(blockingWorld && history.entries.isEmpty() && history.missingStart>=0
                && history.pausedFor(PauseKind.UNSUPPORTED))history.resume();
        tickFailed=false;
    }

    /** Resume retained inputs using their original game tick. */
    public void pump(Frame live) {owner();current=Objects.requireNonNull(live);if(revision!=null)submitHead();}

    public void tick(Frame frozen) {
        tick(frozen,worldTick);
    }

    void tick(Frame frozen,long captureTick) {
        tick(frozen, captureTick, false);
    }

    void tick(Frame frozen, long captureTick, boolean continuation) {
        owner();current=Objects.requireNonNull(frozen);
        beginTick();
        if (revision==null) return;
        // Resolve in-flight transactions and unconfirmed accepted effects before entering a new
        // tick.
        if(!blockingWorld && (hasPendingTask() || !history.entries.isEmpty()
                || history.awaitingEffects!=null || history.paused()))return;
        if(liveTick) {
            if(lastCapturedTick==captureTick || hasPendingTask() || effects.phase(history) != WorldEffectDelivery.Phase.IDLE)return;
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
            startLiveSolve(frozen, captureTick, measuredWindowEnd, continuation);
            return;
        }
        history.append(frozen);
        gameTime=history.target;
        submitHead();
    }

    private void startLiveSolve(Frame frozen, long tick, double target, boolean continuation) {
        tickFailed=false;
        measuredFrame = frozen;
        continuingWindow = continuation;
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

    private Completion prepared() {
        awaitNumericalWork();
        return transaction.prepared();
    }

    double firstEventTime() {
        var trial=prepared();
        return trial==null || trial.observations()==null || trial.observations().events().isEmpty()
                ? Double.POSITIVE_INFINITY : trial.time();
    }

    boolean shortenCandidate(Frame input,double boundary) {
        var trial=prepared();
        if(trial==null || trial.stagedBase()==null || trial.time()<=boundary)return false;
        transaction.shorten(trial, backend);
        startLiveSolve(input, worldTick, boundary, continuingWindow);
        return true;
    }

    boolean canCarryComplete(Frame live, double end) {
        if (transaction.decision() != null || transaction.hasRetained() || !backend.retainsTicks()) return false;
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
        if (prefix != null && prefix.stagedBase() != null
                && (prefix.time() != boundary || !prefix.observations().events().isEmpty())) {
            transaction.decide(TickDecision.discard(prefix));
        }
    }

    boolean hasReusableCandidate() {
        var prefix=prepared();
        return transaction.hasRetained() && prefix!=null && prefix.stagedBase()!=null
                && prefix.observations().events().isEmpty();
    }

    boolean retainedMatches(Frame live) { return transaction.retainedMatches(live); }

    void releaseRetained() {
        if (!transaction.isolated()) transaction.releaseRetained(backend);
    }

    void restoreRetained() { transaction.restoreRetained(backend); }

    void confirmDecision() { transaction.confirm(backend); }

    void validateCandidate(Frame live) {
        var trial = prepared();
        if (trial != null && trial.stagedBase() != null && transaction.decision() == null)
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

    DeliveryResult finishLiveTick(Frame live,Function<Observations,List<UUID>> sink) {
        return finishLiveTick(live,sink,true);
    }

    DeliveryResult finishLiveTick(Frame live,Function<Observations,List<UUID>> sink,boolean continueWindow) {
        Frame updatedWorld=null;
        do {
            boolean solving=transaction.active();
            double start = SolveRecoveryPolicy.liveStart(worldTick, acceptedTime);
            effects.postEffectFrame=null;
            awaitNumericalWork();
            endTick(live,sink,false,continueWindow);
            if(effects.postEffectFrame!=null)updatedWorld=effects.postEffectFrame;
            if(effects.pending()) {
                try {
                    acknowledgeBoundary();
                    refreshAfterConfirmation=true;
                    if (acceptedTime==measuredWindowEnd) {
                        diagnostic=backend.availability();
                        recordCompletedWindow(acceptedTime);
                    }
                }
                catch(SimulationFailure failure){diagnostic=failure.diagnostic();break;}
                if(continueWindow && solving && acceptedTime>=start && acceptedTime<measuredWindowEnd) {
                    var members=FaultDomainGraph.identities(live);
                    if(effects.postEffectFrame==null && !(sink instanceof DeliverySink)) effects.postEffectFrame=live;
                    if(effects.postEffectFrame!=null && FaultDomainGraph.groups(effects.postEffectFrame,List.of()).stream()
                            .noneMatch(group->!Collections.disjoint(group,members) && !members.containsAll(group))) {
                        live=FaultDomainGraph.slice(effects.postEffectFrame,members);
                        if(live.blockers().isEmpty())startLiveSolve(live, worldTick, measuredWindowEnd, true);
                        else failRemainingWindow(String.join("; ",live.blockers()));
                    } else failRemainingWindow("Protection changed electrical ownership before tick end");
                }
            }
        } while(hasPendingTask() && !tickFailed);
        effects.postEffectFrame=null;
        gameTime=history.target=acceptedTime;
        // The sink may have mutated the world before failing. No old frame is valid then.
        if (effects.phase(history) == WorldEffectDelivery.Phase.AWAITING_WORLD) {
            if (updatedWorld == null && !live.blockers().isEmpty()) return DeliveryResult.BLOCKED;
            return DeliveryResult.RECAPTURE;
        }
        return updatedWorld == null ? DeliveryResult.COMPLETE : new DeliveryResult(DeliveryStatus.COMPLETE, updatedWorld);
    }

    private void failRemainingWindow(String reason) {
        tickFailed=true;
        diagnostic=new Diagnostic(Status.REJECTED,reason);
        if (liveTick) rememberFault(measuredFrame == null ? current : measuredFrame);
        reportFailure(null);
    }

    Snapshot acceptedSnapshot() {
        owner();
        if(transaction.decision()!=null) {
            // A transport error can leave native state one decision ahead. Settle it before
            // serializing the native boundary and its pending world effects together.
            var decision=transaction.decision();
            if(!decision.accept()) {
                confirmDecision();
            } else {
                endTick(current,null,true);
                if(transaction.decision()!=null)throw new SimulationFailure(diagnostic.status(),diagnostic.reason());
            }
        }
        try {
            return backend.snapshot(revision);
        } catch (SimulationFailure failure) {
            // A lost commit response can leave native state one boundary ahead of Java.
            if (!effects.pending()) throw failure;
            acknowledgeBoundary();
            return backend.snapshot(revision);
        }
    }

    byte[] acceptedBoundary() {
        return effects.boundary(installed, history.awaitingEffects)
                .encode(revision, acceptedTime);
    }

    void awaitNumericalWork() {
        owner();
        if (transaction.active()) {
            var task = transaction.task();
            var request = transaction.request();
            long start=System.nanoTime();
            try {
                boolean finished = scheduler.await(task, request);
                if (request == null || request.measured) return;
                request.measured = true;
                if (audit != null) audit.measured(request);
                if (!backend.stagesTicks()) return;
                if (!finished) {
                    diagnostic = new Diagnostic(Status.REJECTED, "Solver request exceeded " + SolveRecoveryPolicy.TIMEOUT_MILLIS + " ms deadline");
                    tickFailed = true;
                    rememberFault(transaction.submitted());
                    reportFailure(null);
                    audit("timeout", diagnostic.reason(), -1, -1);
                    transaction.expire();
                    reapExpired();
                } else {
                    var result = task.isCompletedExceptionally() ? null : task.getNow(null);
                    boolean solved = result != null && result.observations() != null;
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

    /** Complete accepted interval delivery and acknowledge protection events on the owner thread. */
    public void finishTick(Frame live, Function<Observations,List<UUID>> sink) {
        owner();
        current=Objects.requireNonNull(live);
        submitHead();
        while (true) {
            double before=acceptedTime;
            checkpointing=true; // Inspect this result before allowing endTick to start another candidate.
            awaitNumericalWork();
            try {endTick(live,sink);} finally {checkpointing=false;}
            if(history.awaitingEffects!=null || (history.paused()
                    && (!blockingWorld || history.missingStart<0)))return;
            boolean acknowledged=effects.pending();
            if(acknowledged) {
                try {
                    acknowledgeBoundary();
                    if(history.entries.isEmpty())diagnostic=backend.availability();
                } catch(SimulationFailure failed) {diagnostic=failed.diagnostic();reportFailure(failed);return;}
            }
            if(history.entries.isEmpty())return;
            if(diagnostic.status()!=Status.READY && diagnostic.status()!=Status.PARTIAL)return;
            if(acceptedTime<=before && !acknowledged)return;
            submitHead();
            if(!hasPendingTask())return;
        }
    }

    private void submitHead() {
        if(liveTick || checkpointing || hasPendingTask())return;
        if(tickFailed)return;
        // Drain verified prefixes after an input gap. An unconfirmable effect boundary prevents
        // further advancement.
        if(history.paused() && (!blockingWorld
                ? !history.pausedFor(PauseKind.FULL) : history.missingStart<0))return;
        if (history.awaitingEffects!=null || history.entries.isEmpty()) return;
        var head=history.entries.getFirst();
        if (!head.frame().blockers().isEmpty()) {
            diagnostic=new Diagnostic(Status.UNSUPPORTED,String.join("; ",head.frame().blockers()));reportFailure(null);return;
        }
        double requestedEnd = history.nextTarget();
        try {
            if(effects.pending()){
                acknowledgeBoundary();
                refreshAfterConfirmation=true;
            }
            transaction.start(scheduler.submit(revision, acceptedTime, requestedEnd, installed, head.frame(),
                    refreshAfterConfirmation, null, worldTick), null, null);
        } catch(SimulationFailure failed){diagnostic=failed.diagnostic();reportFailure(failed);}
        catch (RejectedExecutionException full) {diagnostic=new Diagnostic(Status.PARTIAL,"Native worker queue full; captured input retained");}
    }

    private void acknowledgeBoundary() {
        long start = System.nanoTime();
        try {
            revision = effects.acknowledge(backend, revision);
            tickFailed = false;
        } finally {
            if (audit != null) audit.protectionNanos += System.nanoTime() - start;
        }
    }

    public interface DeliverySink extends Function<Observations,List<UUID>> {
        DeliveryReceipt apply(Frame historical,Frame live,Observations observations,java.util.function.BiConsumer<List<UUID>,Frame> destroyed);
        @Override default List<UUID> apply(Observations observations) {throw new IllegalStateException("Delivery requires explicit historical and live boundaries");}
    }

    /** Validate numerical completion and deliver world effects on the owner thread. */
    public void endTick(Frame live, Function<Observations,List<UUID>> sink) {
        endTick(live,Objects.requireNonNull(sink),false);
    }

    private void endTick(Frame live,Function<Observations,List<UUID>> sink,boolean saving) {
        endTick(live,sink,saving,true);
    }

    private void endTick(Frame live,Function<Observations,List<UUID>> sink,boolean saving,boolean retryWindow) {
        owner();
        current = Objects.requireNonNull(live);

        if (transaction.active() && !consumeCompletion(live, retryWindow)) return;
        // Checkpoints serialize accepted observations without invoking a world sink.
        if (saving) return;
        if (history.awaitingEffects != null && !tryApplyAwaitingEffects(live, sink)) return;
        submitHead();
    }

    private boolean consumeCompletion(Frame live, boolean retryWindow) {
        if (!transaction.ready()) return false;
        var request = transaction.request();
        if (request != null && !request.measured && backend.stagesTicks()) {
            awaitNumericalWork();
            if (!transaction.active()) return false;
        }

        Completion completed;
        try {
            completed = transaction.task().join();
        } catch (CompletionException failed) {
            history.pause(PauseKind.FAILURE, "Native worker failed before a verifiable completion");
            diagnostic = new Diagnostic(
                    Status.REJECTED,
                    "Native worker failed: " + failed.getCause()
            );
            if (liveTick) rememberFault(transaction.submitted());
            transaction.finish();
            reportFailure(failed.getCause());
            if(failed.getCause() instanceof Error error)throw error;
            tickFailed = true;
            return false;
        }

        Frame submitted = transaction.submitted();
        if (completed.stagedBase() == null) transaction.finish();
        if (submitted != null && backend.stagesTicks() && completed.observations() == null) {
            diagnostic = completed.diagnostic();
            recovery.fail(submitted, diagnostic, request, statistics.lastSolveNanos(), worldTick);
            tickFailed = true;
            reportFailure(completed.failure());
            return false;
        }
        if (!live.blockers().isEmpty() && completed.observations()==null) {
            failRemainingWindow(String.join("; ",live.blockers()));
            return false;
        }
        if (completed.stagedBase()!=null) {
            if (transaction.decision() == null)
                transaction.decide(TickDecision.validate(completed, revision, live));
            var decision = transaction.decision();
            try { confirmDecision(); }
            catch(SimulationFailure failure) {
                // The response may have been lost after the native disposition. Keep the
                // completion so the next delivery pass can replay that exact disposition.
                diagnostic = failure.diagnostic();
                tickFailed = true;
                reportFailure(failure);
                return false;
            }
            transaction.finish();
            if (!decision.accept()) {
                audit("discarded", "Candidate no longer matches world bindings or revision", -1, -1, request);
                if (!live.blockers().isEmpty()) failRemainingWindow(String.join("; ",live.blockers()));
                else if (!revision.equals(completed.stagedBase())) failRemainingWindow("Tick revision changed before delivery");
                else if(retryWindow)startLiveSolve(live, worldTick, measuredWindowEnd, continuingWindow);
                else failRemainingWindow("Captured inputs changed before boundary delivery");
                return false;
            }
        }
        return installAccepted(completed);
    }

    private boolean installAccepted(Completion completed) {
        double previousTime = acceptedTime;
        if (liveTick && completed.observations() != null && previousTime > 0) {
            double gap = completed.observations().accepted().start() - previousTime;
            if (gap > 1e-12) skippedLiveSeconds += gap;
        }
        revision = completed.revision();
        acceptedTime = completed.time();
        installed = completed.installed();

        history.consume(acceptedTime);
        diagnostic = completed.diagnostic();
        if(diagnostic.status()==Status.REJECTED || diagnostic.status()==Status.UNSUPPORTED || diagnostic.status()==Status.UNAVAILABLE)
            reportFailure(completed.failure());
        else if(diagnostic.status()==Status.READY)faults.recovered();
        tickFailed=completed.observations()==null || diagnostic.status()==Status.REJECTED
                || (acceptedTime<=previousTime && diagnostic.status()!=Status.READY
                    && (!blockingWorld || diagnostic.status()!=Status.PARTIAL));

        if (completed.observations() == null) {
            if (acceptedTime > previousTime) {
                history.pause(PauseKind.FAILURE, "Accepted native interval has no verifiable world effects");
            }
            return false;
        }

        if(!blockingWorld || completed.diagnostic().status()!=Status.PARTIAL
                || acceptedTime>previousTime || !completed.observations().events().isEmpty()) {
            refreshAfterConfirmation=false;
            history.awaitingEffects = completed.observations();
        }
        return true;
    }

    private boolean tryApplyAwaitingEffects(
            Frame live,
            Function<Observations,List<UUID>> sink
    ) {
        Observations result = history.awaitingEffects;

        if (result == null) return true;
        if (!live.blockers().isEmpty()) {
            history.pause(PauseKind.DELIVERY, "Waiting for valid world bindings");
            diagnostic = new Diagnostic(Status.UNSUPPORTED, String.join("; ", live.blockers()));
            return false;
        }

        if (!result.accepted().revision().equals(revision)
                || result.accepted().end() != acceptedTime) {
            history.pause(PauseKind.FAILURE, "Retained observations do not match the accepted native boundary");
            diagnostic = new Diagnostic(Status.REJECTED, history.pauseReason());
            reportFailure(null);
            throw new SimulationFailure(Status.REJECTED,history.pauseReason());
        }

        List<EffectReceipt> confirmed;

        long deliveryStart=System.nanoTime();
        try {
            confirmed = effects.apply(installed, live, result, this::confirmDestroyedBoundary, sink);
        } catch (RuntimeException failure) {
            history.pause(PauseKind.DELIVERY, "World effect application failed; retrying at the next delivery boundary");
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
            installed = effects.settle(history, installed, confirmed);
        } catch (SimulationFailure failure) {
            diagnostic = failure.diagnostic();
            reportFailure(null);
            return false;
        }
        if (history.awaitingEffects != null) {
            diagnostic = new Diagnostic(Status.PARTIAL, history.pauseReason());
            return false;
        }

        if (liveTick) {
            recovery.recovered();
            if (audit != null) audit.delivered(revision.session(), liveWindowCaptureNanos);
        }
        if(liveTick && result.accepted().diagnostic().status()==Status.READY)
            recordCompletedWindow(result.accepted().end());

        /*
         * A missing input interval still requires reconciliation after retained effects have been
         * delivered.
         */
        if (history.missingStart < 0) {
            history.clearPause();
            diagnostic = result.accepted().diagnostic();
        } else if(!blockingWorld) {
            history.pause(PauseKind.MISSING_INPUT, "World input interval requires explicit resume");
            diagnostic = new Diagnostic(Status.PARTIAL, history.pauseReason());
        }

        return true;
    }


    private void recordCompletedWindow(double end) {
        if (liveTick && end != measuredWindowEnd) return;
        statistics.completeWindow(worldTick, end, end == measuredWindowEnd);
    }

    /** Deliver mechanical control only when the branch's input and dependencies still match. */
    public static boolean currentMechanicalBranch(Frame live,Frame historical,UUID id) {
        return MechanicalOutputPolicy.isCurrent(live,historical,id);
    }

    public static boolean sameBindings(Frame live, Frame historical) {
        return CapturedTickInputs.sameBindings(live, historical);
    }

    /**
     * Explicitly close the interval that could not be captured or processed, retaining other
     * recorded inputs.
     */
    public void resumeMissingInputs(Frame live) {
        owner();
        current = Objects.requireNonNull(live);

        history.resumeMissing(live, hasPendingTask());
        tickFailed=false;

        diagnostic = backend.availability();

        submitHead();
    }

    public void resumeMissingInputs() {
        owner();

        if (current == null) {
            throw new IllegalStateException(
                    "No current world input frame"
            );
        }

        resumeMissingInputs(current);
    }


    /** Save alongside checkpoint() at the same owner-thread boundary. */
    public byte[] inputHistoryCheckpoint() {owner();if(hasPendingTask())throw new IllegalStateException("Checkpoint native work first");return history.save(installed);}

    /**
     * The main-thread effect recipient identifies any additional branches destroyed by the world
     * action.
     */
    public void confirmDestroyedBranches(List<UUID> branches) {
        owner();
        effects.destroyed(branches);
    }

    /** After the entire batch is applied, the recipient returns the resulting world topology. */
    public void confirmDestroyedBoundary(List<UUID> branches,Frame live) {
        owner();
        effects.destroyed(branches, live, installed, liveTick);
    }

    public Snapshot checkpoint(Frame live,Function<Observations,List<UUID>> sink) {
        owner();if (revision==null) throw new SimulationFailure(diagnostic.status(),diagnostic.reason());
        // Wait for the caller's executor to finish in-flight transactions before saving.
        if (hasPendingTask()) {
            checkpointing=true;
            try {
                do {
                    awaitNumericalWork();
                    endTick(live,sink);
                    if (tickFailed && hasPendingTask())
                        throw new SimulationFailure(diagnostic.status(),diagnostic.reason());
                } while (hasPendingTask());
            } finally {checkpointing=false;}
        }
        if (effects.pending()) {
            acknowledgeBoundary();
        }
        return backend.snapshot(revision);
    }

    @Override public void close() {
        owner();closed=true;
        if (revision!=null) backend.destroy(revision.session());
    }
}
