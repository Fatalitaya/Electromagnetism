package com.electromagnetism.simulation;

import java.util.*;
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
    private record Completion(Revision revision,double time,Frame installed,Observations observations,Diagnostic diagnostic,Throwable failure,Revision stagedBase) {
        Completion(Revision revision,double time,Frame installed,Observations observations,Diagnostic diagnostic,Throwable failure) {
            this(revision,time,installed,observations,diagnostic,failure,null);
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
    private final Executor executor;
    // Both wire budget fields set to their signed maxima request full native advancement of the
    // interval.
    static final int UNLIMITED_STEPS=Integer.MAX_VALUE;
    static final long UNLIMITED_NANOS=Long.MAX_VALUE;
    private final int maxSteps;
    private final long budgetNanos;
    private final boolean blockingWorld;
    private Revision revision;
    private double acceptedTime,gameTime;
    private final WorldInputHistory history=new WorldInputHistory();
    private Frame installed,current;
    private CompletableFuture<Completion> pending;
    // A deadline starts at dispatch, so queueing and native work share one allowance.
    private static final long TIMEOUT_NANOS = TimeUnit.MILLISECONDS.toNanos(40);
    private static final class LiveRequest {
        final long submitted = System.nanoTime();
        final long deadline = submitted + TIMEOUT_NANOS;
        volatile long started, exited;
        boolean measured;
        boolean circuitUpdate;
    }
    private LiveRequest request;
    private CompletableFuture<Completion> expiredTask;
    private Frame failedInput;
    private long retryTick;
    private int failureCount;
    private Diagnostic lastFault;
    private long lastFaultNanos;
    private SolveAudit audit;
    private long liveWindowCaptureNanos;
    void auditTo(SolveAudit audit) { this.audit = audit; }
    private void audit(String outcome, String reason, long nanos, long cancellationNanos) {
        if (audit != null) audit.record(revision.session(), outcome, reason, nanos, cancellationNanos,
                request != null && request.circuitUpdate);
    }
    private void rememberFault(Frame input) {
        failedInput = input;
        lastFault = diagnostic;
        lastFaultNanos = request == null ? statistics.lastSolveNanos() : (request.exited == 0
                ? System.nanoTime() : request.exited) - request.submitted;
        retryTick = worldTick + (1L << Math.min(++failureCount, 6));
    }
    private void reapExpired() {
        if (expiredTask == null || !expiredTask.isDone()) return;
        Completion late = expiredTask.isCompletedExceptionally() ? null : expiredTask.getNow(null);
        try {
            if (late != null && late.stagedBase() != null)
                backend.resolveTick(late.stagedBase(), late.observations().accepted(), false);
            discardRetained();
        } catch (SimulationFailure failure) {
            // Keep the session isolated until the worker's disposition has been confirmed.
            diagnostic = failure.diagnostic();
            reportFailure(failure);
            return;
        }
        expiredTask = null;
        lastFaultNanos = request.exited - request.submitted;
        audit("timeoutExit", lastFault.reason(), request.started == 0 ? -1 : request.exited - request.started,
                Math.max(0, request.exited - request.deadline));
        request = null;
    }
    private Completion retained;
    private record Decision(Revision base, Accepted candidate, boolean accept) {}
    private Decision pendingDecision;
    private long candidateWatermark;
    private Frame submittedLiveFrame;
    private Frame measuredFrame;

    UUID solvingSession(UUID branch) {
        return measuredFrame != null && measuredFrame.branches().stream().anyMatch(b -> b.id().equals(branch)) ? revision.session() : null;
    }
    private final TickStatistics statistics = new TickStatistics();
    long lastSolveNanos() { return statistics.lastSolveNanos(); }
    private long lastCapturedTick=Long.MIN_VALUE;
    private boolean refreshAfterConfirmation;
    private List<EffectReceipt> acknowledgements=List.of();
    private List<UUID> destroyedBranches=List.of();
    private Set<DeviceId> destroyedDevices=Set.of();
    private Frame postEffectFrame;
    private boolean applying;
    private boolean checkpointing;
    private boolean tickFailed;
    private long worldTick;
    private double measuredWindowEnd=Double.NaN;
    private boolean liveTick;
    public record TickProgress(UUID session,long tick,long lastCompletedTick,long completedTicks,long attemptedTicks,
                               int consecutiveSkips,Diagnostic diagnostic,long lastSolveStartNanos,long lastSolveNanos,long lastWorkerId,long lastWindowWallNanos,long queueNanos,long nativeNanos,long waitNanos,long deliveryNanos,Progress inputProgress,Diagnostic lastFault,long lastFaultNanos) {}
    TickProgress tickProgress(){
        return statistics.snapshot(revision.session(), worldTick, status(), progress(), lastFault, lastFaultNanos);
    }
    void startWorldTick(long tick) {
        owner();
        liveTick=true;
        reapExpired();
        if (statistics.hasStarted() && worldTick == tick) return;
        if(history.awaitingEffects==null && acknowledgements.isEmpty()) {
            tickFailed=false;
            history.pause="";
        }
        measuredFrame=null;
        statistics.startTick(expiredTask != null);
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
        this.backend=Objects.requireNonNull(backend);this.executor=Objects.requireNonNull(executor);
        if (maxSteps<=0 || budgetNanos<=0) throw new IllegalArgumentException("Work must be bounded");
        this.maxSteps=maxSteps;this.budgetNanos=budgetNanos;
        blockingWorld=maxSteps==UNLIMITED_STEPS && budgetNanos==UNLIMITED_NANOS;
        diagnostic=backend.availability();
        if (diagnostic.status()==Status.READY) {
            if (restored==null) revision=new Revision(backend.create(),0,0,0);
            else {
                acceptedTime=restored.acceptedTime();history.target=acceptedTime;
                if(inputHistory!=null) {
                    if(tickBoundary) {
                        var boundary = AcceptedWorldBoundary.decode(inputHistory, restored.revision(), acceptedTime);
                        installed = boundary.installed();
                        history.awaitingEffects = boundary.awaitingEffects();
                        acknowledgements = boundary.acknowledgements();
                        destroyedBranches = boundary.destroyedBranches();
                    } else if(worldRestore) {
                        installed=history.restoreAcceptedPrefix(inputHistory);
                    } else {
                        installed=history.restore(inputHistory,acceptedTime,true,blockingWorld);
                        tickFailed=!blockingWorld && !history.entries.isEmpty();
                    }
                    if(worldRestore && installed==null && acceptedTime>0)
                        throw new IllegalArgumentException("Input history omits an installed boundary");
                    if(history.awaitingEffects!=null) {
                        if(!history.awaitingEffects.accepted().revision().equals(restored.revision()) || installed==null
                                || history.awaitingEffects.accepted().end()!=acceptedTime)
                            throw new IllegalArgumentException(
                                    "Pending effects revision differs from native checkpoint");
                    }
                }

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
        this.backend=backend;this.executor=executor;this.maxSteps=maxSteps;this.budgetNanos=budgetNanos;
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
        if(failedInput!=null || hasPendingTask() || applying || installed==null || !live.equals(installed) || !history.pause.isEmpty()
                || !history.entries.isEmpty() || history.awaitingEffects!=null || !acknowledgements.isEmpty()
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
        if(!history.pause.isEmpty())return new Diagnostic(history.pause.startsWith("Unsupported world input: ")?Status.UNSUPPORTED:Status.PARTIAL,"Paused: "+history.pause);
        if(diagnostic.status()==Status.READY && uncompletedSeconds()>1e-12)
            return new Diagnostic(Status.PARTIAL,"Historical world inputs await acceptance");
        return diagnostic;
    }
    public record Progress(double acceptedTime,double targetTime,double backlogSeconds,double excludedSeconds,int queuedBoundaries,int encodedBytes,
                           String pauseReason,double missingStart,double missingEnd,List<UUID> pendingEvents) {}
    public Progress progress() {
        owner();return new Progress(acceptedTime,gameTime-history.excludedSeconds,uncompletedSeconds(),history.excludedSeconds,history.entries.size(),history.bytes,
                history.pause,history.missingStart,history.missingEnd,history.awaitingEffects==null?acknowledgements.stream().map(EffectReceipt::event).toList():
                        history.awaitingEffects.events().stream().map(ProtectionEvent::id).toList());
    }
    public Frame lastRecordedFrame(){owner();return history.entries.isEmpty()?installed:history.entries.getLast().frame();}
    public Frame acceptedFrame(){owner();return installed;}
    public double acceptedTime(){owner();return acceptedTime;}
    /** Track game time whose physical interval has yet to be accepted. */
    public double uncompletedSeconds(){owner();return Math.max(0,gameTime-history.excludedSeconds-acceptedTime);}
    boolean readyForDelivery() {
        owner();return history.awaitingEffects!=null || (pending!=null && pending.isDone())
                || !acknowledgements.isEmpty();
    }
    boolean faulted() {
        owner();return failedInput!=null || tickFailed || !history.pause.isEmpty() || diagnostic.status()==Status.REJECTED
                || diagnostic.status()==Status.UNSUPPORTED || diagnostic.status()==Status.UNAVAILABLE;
    }
    public boolean hasPendingTask(){owner();return pending!=null;}
    public Optional<Branch> acceptedBranch(UUID branch) {
        owner();return installed==null?Optional.empty():installed.branches().stream().filter(b->b.id().equals(branch)).findFirst();
    }
    public boolean canExchangeEnergy() {
        return failedInput==null && canRepartition() && diagnostic.status()==Status.READY;
    }
    boolean canRepartition() {
        owner();return revision!=null && expiredTask==null && !hasPendingTask() && !applying && installed!=null
                && history.pause.isEmpty() && history.entries.isEmpty() && history.awaitingEffects==null
                && acknowledgements.isEmpty() && uncompletedSeconds()<=1e-12;
    }

    /**
     * New world inputs may replace unaccepted work. Pending accepted effects must be delivered
     * first.
     */
    void beginTick() {
        owner();
        if(hasPendingTask() || applying || history.awaitingEffects!=null || !acknowledgements.isEmpty()
                || (!history.pause.isEmpty() && history.missingStart<0))return;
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
                && history.pause.startsWith("Unsupported world input: "))history.resume();
        tickFailed=false;
    }

    /** Resume retained inputs using their original game tick. */
    public void pump(Frame live) {owner();current=Objects.requireNonNull(live);if(revision!=null)submitHead();}

    public void tick(Frame frozen) {
        tick(frozen,worldTick);
    }

    void tick(Frame frozen,long captureTick) {
        owner();current=Objects.requireNonNull(frozen);
        beginTick();
        if (revision==null) return;
        // Resolve in-flight transactions and unconfirmed accepted effects before entering a new
        // tick.
        if(!blockingWorld && (hasPendingTask() || !history.entries.isEmpty()
                || history.awaitingEffects!=null || !history.pause.isEmpty()))return;
        if(liveTick) {
            if(lastCapturedTick==captureTick || hasPendingTask() || history.awaitingEffects!=null || !acknowledgements.isEmpty())return;
            lastCapturedTick=captureTick;
            if(!frozen.blockers().isEmpty()) {
                diagnostic=new Diagnostic(Status.UNSUPPORTED,String.join("; ",frozen.blockers()));
                return;
            }
            if (expiredTask != null) {
                audit("isolated", expiredTask.isDone() ? diagnostic.reason() : "Timed-out worker is exiting", -1, -1);
                return;
            }
            if (failedInput != null && worldTick < retryTick) {
                // A new shaft speed or load request can recover a failed domain
                // even when its topology and static parameters are identical.
                if (frozen.equals(failedInput)) {
                    audit("backoff", lastFault.reason(), -1, -1);
                    return;
                }
                failureCount = 0;
            }
            measuredWindowEnd=captureTick*0.05+0.05;
            long startedNanos = statistics.startWindow();
            liveWindowCaptureNanos = audit == null ? startedNanos : audit.captureStartedNanos;
            startLiveSolve(frozen,captureTick);
            return;
        }
        history.append(frozen);
        gameTime=history.target;
        submitHead();
    }

    private void startLiveSolve(Frame frozen,long tick) {
        startLiveSolve(frozen,tick,measuredWindowEnd);
    }

    private void startLiveSolve(Frame frozen,long tick,double target) {
        tickFailed=false;
        submittedLiveFrame=frozen;
        measuredFrame=frozen;
        Revision base=revision;
        double time=acceptedTime;
        Frame previous=installed;
        boolean refresh=refreshAfterConfirmation;
        var work = new LiveRequest();
        request = work;
        try {
            pending = CompletableFuture.supplyAsync(() -> {
                long start = System.nanoTime();
                try {
                    if (backend.stagesTicks() && start - work.deadline >= 0)
                        throw new SimulationFailure(Status.REJECTED, "Deadline expired in solver queue");
                    work.started = start;
                    statistics.recordQueue(start - work.submitted);
                    return execute(base,time,target,previous,frozen,refresh,work,tick, backend.stagesTicks() ? work.deadline : Long.MAX_VALUE);
                } finally {
                    statistics.finishSolve(start);
                    work.exited = System.nanoTime();
                }
            }, executor);
        } catch (RejectedExecutionException full) {
            diagnostic = new Diagnostic(Status.REJECTED, "Solver queue full");
            rememberFault(frozen);
            audit("isolated", diagnostic.reason(), -1, -1);
            request = null;
            submittedLiveFrame = null;
            pending = null;
        }
    }

    private Completion prepared() {
        awaitNumericalWork();
        return pending==null || pending.isCompletedExceptionally() ? null : pending.getNow(null);
    }

    double firstEventTime() {
        var trial=prepared();
        return trial==null || trial.observations()==null || trial.observations().events().isEmpty()
                ? Double.POSITIVE_INFINITY : trial.time();
    }

    boolean shortenCandidate(Frame input,double boundary) {
        var trial=prepared();
        if(trial==null || trial.stagedBase()==null || trial.time()<=boundary)return false;
        var candidate=trial.observations().accepted();
        if(pendingDecision!=null && pendingDecision.accept())throw new SimulationFailure(Status.REJECTED,"Cannot shorten a confirmed boundary");
        if(retained==null && backend.retainsTicks()) {
            backend.retainTick(trial.stagedBase(),candidate.revision(),false);
            retained=trial;
        } else {
            pendingDecision=new Decision(trial.stagedBase(),candidate,false);
            backend.resolveTick(pendingDecision.base(),candidate,false);
            pendingDecision=null;
        }
        startLiveSolve(input,worldTick,boundary);
        return true;
    }

    boolean hasReusableCandidate() {
        var prefix=prepared();
        return retained!=null && prefix!=null && prefix.stagedBase()!=null
                && prefix.observations().events().isEmpty();
    }

    boolean retainedMatches(Frame live) {
        return retained!=null && retained.installed().equals(live) && live.blockers().isEmpty();
    }

    void releaseRetained() {
        if (expiredTask == null) discardRetained();
    }

    private void discardRetained() {
        if(retained==null)return;
        backend.resolveTick(retained.stagedBase(),retained.observations().accepted(),false);
        retained=null;
    }

    void restoreRetained() {
        var prefix=prepared();
        backend.resolveTick(prefix.stagedBase(),prefix.observations().accepted(),false);
        backend.retainTick(retained.stagedBase(),retained.revision(),true);
        request=null; // This candidate already finished within its original deadline.
        pending=CompletableFuture.completedFuture(retained);
        submittedLiveFrame=retained.installed();
        retained=null;
    }

    void confirmDecision() {
        if(pendingDecision!=null)backend.resolveTick(pendingDecision.base(),pendingDecision.candidate(),pendingDecision.accept());
    }

    void validateCandidate(Frame live) {
        var trial=prepared();
        if(trial!=null && trial.stagedBase()!=null && pendingDecision==null)
            pendingDecision=new Decision(trial.stagedBase(),trial.observations().accepted(),
                    revision.equals(trial.stagedBase()) && trial.installed().equals(live) && live.blockers().isEmpty());
    }

    void resumeWindow(Frame live,long tick) {
        startWorldTick(tick);
        measuredWindowEnd=tick*0.05+0.05;
        lastCapturedTick=tick;
        statistics.resumeWindow();
        startLiveSolve(live,tick);
    }

    Frame finishLiveTick(Frame live,Function<Observations,List<UUID>> sink) {
        return finishLiveTick(live,sink,true);
    }

    Frame finishLiveTick(Frame live,Function<Observations,List<UUID>> sink,boolean continueWindow) {
        Frame updatedWorld=null;
        do {
            boolean solving=pending!=null;
            double start=Math.max(worldTick*0.05,acceptedTime);
            postEffectFrame=null;
            awaitNumericalWork();
            endTick(live,sink,false,continueWindow);
            if(postEffectFrame!=null)updatedWorld=postEffectFrame;
            if(!acknowledgements.isEmpty()) {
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
                    if(postEffectFrame==null && !(sink instanceof DeliverySink)) postEffectFrame=live;
                    if(postEffectFrame!=null && FaultDomainGraph.groups(postEffectFrame,List.of()).stream()
                            .noneMatch(group->!Collections.disjoint(group,members) && !members.containsAll(group))) {
                        live=FaultDomainGraph.slice(postEffectFrame,members);
                        if(live.blockers().isEmpty())startLiveSolve(live,worldTick);
                        else failRemainingWindow(String.join("; ",live.blockers()));
                    } else failRemainingWindow("Protection changed electrical ownership before tick end");
                }
            }
        } while(hasPendingTask() && !tickFailed);
        postEffectFrame=null;
        gameTime=history.target=acceptedTime;
        return updatedWorld;
    }

    private void failRemainingWindow(String reason) {
        tickFailed=true;
        diagnostic=new Diagnostic(Status.REJECTED,reason);
        if (liveTick) rememberFault(measuredFrame == null ? current : measuredFrame);
        reportFailure(null);
    }

    Snapshot acceptedSnapshot() {
        owner();
        if(pendingDecision!=null) {
            // A transport error can leave native state one decision ahead. Settle it before
            // serializing the native boundary and its pending world effects together.
            var decision=pendingDecision;
            if(!decision.accept()) {
                backend.resolveTick(decision.base(),decision.candidate(),false);
            } else {
                endTick(current,null,true);
                if(pendingDecision!=null)throw new SimulationFailure(diagnostic.status(),diagnostic.reason());
            }
        }
        try {
            return backend.snapshot(revision);
        } catch (SimulationFailure failure) {
            // A lost commit response can leave native state one boundary ahead of Java.
            if (acknowledgements.isEmpty()) throw failure;
            acknowledgeBoundary();
            return backend.snapshot(revision);
        }
    }

    byte[] acceptedBoundary() {
        return new AcceptedWorldBoundary(installed, history.awaitingEffects, acknowledgements, destroyedBranches)
                .encode(revision, acceptedTime);
    }

    void awaitNumericalWork() {
        owner();
        var task=pending;
        if(task!=null) {
            long start=System.nanoTime();
            try {
                if (request == null || !backend.stagesTicks()) {
                    task.join();
                } else {
                    try {
                        task.get(Math.max(0, request.deadline - start), TimeUnit.NANOSECONDS);
                    } catch (TimeoutException | ExecutionException ignored) {
                        // Check the worker timestamp even if the future was already complete.
                    } catch (InterruptedException interrupted) {
                        Thread.currentThread().interrupt();
                        throw new IllegalStateException("Interrupted while awaiting solver", interrupted);
                    }
                    if (!task.isDone() || request.exited - request.deadline >= 0) {
                        diagnostic = new Diagnostic(Status.REJECTED, "Solver request exceeded 40 ms deadline");
                        tickFailed = true;
                        rememberFault(submittedLiveFrame);
                        reportFailure(null);
                        audit("timeout", diagnostic.reason(), -1, -1);
                        expiredTask = pending;
                        submittedLiveFrame = null;
                        pending = null;
                        reapExpired();
                    } else if (!request.measured) {
                        request.measured = true;
                        var result = task.isCompletedExceptionally() ? null : task.getNow(null);
                        boolean solved = result != null && result.observations() != null;
                        audit(solved ? "solved" : "failed", result == null ? "Solver worker failed" : result.diagnostic().reason(),
                                request.exited - request.started, -1);
                    }
                }
            } catch (CompletionException failed) { /* endTick collects the diagnostic. */ }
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
            if(history.awaitingEffects!=null || (!history.pause.isEmpty()
                    && (!blockingWorld || history.missingStart<0)))return;
            boolean acknowledged=!acknowledgements.isEmpty();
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
        if(!history.pause.isEmpty() && (!blockingWorld
                ? !history.pause.equals("World input history is full") : history.missingStart<0))return;
        if (history.awaitingEffects!=null || history.entries.isEmpty()) return;
        var head=history.entries.getFirst();
        if (!head.frame().blockers().isEmpty()) {
            diagnostic=new Diagnostic(Status.UNSUPPORTED,String.join("; ",head.frame().blockers()));reportFailure(null);return;
        }
        // Retain every captured input boundary. Identical passive inputs may advance together,
        // while audio, probes and mechanical recipients keep tick-sized windows.
        double target=head.end();
        if(head.frame().waveforms().isEmpty() && head.frame().branches().stream().noneMatch(b->
                Set.of("audio_source","broadcast_transmitter","radio_transmitter","carrier_mixer","shaft_boundary","ac_shaft","field_shaft","field_ac_shaft").contains(b.model()))) {
            int count=0;
            for(var entry:history.entries) {
                if(++count>4 || !entry.frame().equals(head.frame()))break;
                target=entry.end();
            }
        }
        final double requestedEnd=target;
        double time=acceptedTime;Frame previous=installed;
        try {
            if(!acknowledgements.isEmpty()){
                acknowledgeBoundary();
                refreshAfterConfirmation=true;
            }
            Revision base=revision;
            boolean refresh=refreshAfterConfirmation;
            long tickNumber=worldTick;
            pending = CompletableFuture.supplyAsync(() -> {
                long start = System.nanoTime();
                try {
                    return execute(base,time,requestedEnd,previous,head.frame(),refresh,null,tickNumber,Long.MAX_VALUE);
                } finally {
                    statistics.finishSolve(start);
                }
            }, executor);
        } catch(SimulationFailure failed){diagnostic=failed.diagnostic();reportFailure(failed);}
        catch (RejectedExecutionException full) {diagnostic=new Diagnostic(Status.PARTIAL,"Native worker queue full; captured input retained");}
    }

    private Revision acknowledgementRevision() {
        return new Revision(revision.session(),Math.incrementExact(revision.topology()),revision.parameters(),Math.incrementExact(revision.sequence()));
    }

    private void acknowledgeBoundary() {
        var next=acknowledgementRevision();
        var ids=acknowledgements.stream().map(EffectReceipt::event).toList();
        if (acknowledgements.stream().allMatch(receipt -> receipt.outcome()==EffectOutcome.LEGACY_SETTLED))
            backend.acknowledgeDestruction(next,ids,destroyedBranches);
        else backend.commitProtection(next,ids,destroyedBranches);
        finishAcknowledgement(next);
    }

    private void finishAcknowledgement(Revision next) {
        if(!next.equals(acknowledgementRevision()))throw new SimulationFailure(Status.REJECTED,"Protection acknowledgement revision conflict");
        revision=next;
        acknowledgements=List.of();
        destroyedBranches=List.of();
        destroyedDevices=Set.of();
        tickFailed=false;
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
            var edits=inputEdits(committed,previous,frozen,refresh,time,target);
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
                return solveWorldTick(request,committedTime,frozen,deadlineNanos);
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

    private Completion solveWorldTick(TickRequest request,double accepted,Frame frozen,long deadlineNanos) {
        Optional<Observations> result;
        long started=System.nanoTime();
        try {
            do {result=backend.prepareTick(request, deadlineNanos);} while(result.isEmpty());
        } finally { statistics.recordNative(System.nanoTime() - started); }
        var observations=result.get();
        var boundary=observations.accepted();
        if (backend.stagesTicks() && boundary.diagnostic().status() != Status.READY
                && !(boundary.diagnostic().status() == Status.PARTIAL && !observations.events().isEmpty())) {
            backend.resolveTick(request.base(),boundary,false);
            throw new SimulationFailure(boundary.diagnostic());
        }
        double start=request.worldTick()*0.05+request.offset();
        if(!boundary.revision().equals(request.revision()) || boundary.start()!=start || boundary.end()<accepted
                || boundary.requestedEnd()!=start+request.seconds())
        {
            if(backend.stagesTicks())backend.resolveTick(request.base(),boundary,false);
            throw new SimulationFailure(Status.REJECTED,"Native tick completion differs from captured request");
        }
        return new Completion(boundary.revision(),boundary.end(),frozen,observations,boundary.diagnostic(),null,backend.stagesTicks()?request.base():null);
    }

    private List<TickEdit> inputEdits(Revision cursor,Frame previous,Frame frozen,boolean refresh,double time,double target) {
        var edits=new ArrayList<TickEdit>();
        boolean bindingsMatch=sameBindings(frozen,previous);
        boolean topologyChanged=refresh || !bindingsMatch;
        boolean modelsChanged=topologyChanged || !sameParameters(frozen,previous);
        if (modelsChanged || !frozen.waveforms().equals(previous.waveforms())) {
            boolean audio=hasAudio(frozen);
            boolean previousAudio=previous!=null && hasAudio(previous);
            boolean rebind=previous==null || refresh || audio!=previousAudio || !previous.waveforms().equals(frozen.waveforms());
            // Unsubscribe before removing probe terminals. New bindings get new identities.
            // Restoring the same binding preserves sampler history.
            if(rebind && (previous==null || !previous.waveforms().isEmpty())) {
                var unsubscribe=new Revision(cursor.session(),cursor.topology(),cursor.parameters(),Math.addExact(cursor.sequence(),1));
                edits.add(new WaveformSubscription(unsubscribe,List.of(),4096,256,256));cursor=unsubscribe;
            }
            if(modelsChanged) {
                var next=new Revision(cursor.session(),topologyChanged?Math.addExact(cursor.topology(),1):cursor.topology(),Math.addExact(cursor.parameters(),1),Math.addExact(cursor.sequence(),1));
                if(topologyChanged)edits.add(new Topology(next,frozen.devices(),frozen.branches(),frozen.removalDisposition()));
                else edits.add(new Parameters(next,frozen.devices().stream().filter(d->!d.model().equals("ports")).toList(),frozen.branches().stream().map(b->new BranchParameters(b.id(),b.model(),b.parameters(),b.audio())).toList()));
                cursor=next;
            }
            if(rebind && !frozen.waveforms().isEmpty()) {
                var subscription=new Revision(cursor.session(),cursor.topology(),cursor.parameters(),Math.addExact(cursor.sequence(),1));
                var channels=frozen.waveforms().stream().map(c->{
                    if(c.voltmeter())return c;
                    String key=subscription.session()+"/"+subscription.sequence()+"/"+c.channel()+"/"+c.positive()+"/"+c.negative();
                    return new WaveformChannel(UUID.nameUUIDFromBytes(key.getBytes(java.nio.charset.StandardCharsets.UTF_8)),c.positive(),c.negative());
                }).toList();
                // Each request covers at most one 50 ms input boundary, or 800 samples per channel
                // at 16 kHz.
                edits.add(new WaveformSubscription(subscription,channels,audio?16000:4096,audio?2000:256,audio?1024:256));cursor=subscription;
            }
        }
        if(time<target && (liveTick || previous!=frozen && time <= target-0.05+1e-12)) {
            var inputs=intervalValues(frozen,blockingWorld?time:null);
            if(!inputs.isEmpty()) {
                var inputRevision=new Revision(cursor.session(),cursor.topology(),cursor.parameters(),Math.incrementExact(cursor.sequence()));
                edits.add(new IntervalInputs(inputRevision,time,target,inputs));
            }
        }
        return edits;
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

        if (pending!=null) {
            if (!pending.isDone()) return;
            if (request != null && !request.measured && backend.stagesTicks()) {
                awaitNumericalWork();
                if (pending == null) return;
            }

            Completion completed;
            try {
                completed = pending.join();
            } catch (CompletionException failed) {
                history.pause = "Native worker failed before a verifiable completion";
                diagnostic = new Diagnostic(
                        Status.REJECTED,
                        "Native worker failed: " + failed.getCause()
                );
                pending = null;
                if (liveTick) rememberFault(submittedLiveFrame);
                submittedLiveFrame=null;
                reportFailure(failed.getCause());
                if(failed.getCause() instanceof Error error)throw error;
                tickFailed = true;
                return;
            }

            double previousTime = acceptedTime;
            Frame submitted=submittedLiveFrame;
            submittedLiveFrame=null;
            pending = null;
            if (submitted != null && backend.stagesTicks() && completed.observations() == null) {
                diagnostic = completed.diagnostic();
                rememberFault(submitted);
                tickFailed = true;
                reportFailure(completed.failure());
                return;
            }
            if (!live.blockers().isEmpty() && completed.observations()==null) {
                failRemainingWindow(String.join("; ",live.blockers()));
                return;
            }
            if (completed.stagedBase()!=null) {
                if (pendingDecision==null) {
                    boolean accept=revision.equals(completed.stagedBase()) && completed.installed().equals(live)
                            && live.blockers().isEmpty();
                    pendingDecision=new Decision(completed.stagedBase(),completed.observations().accepted(),accept);
                }
                var decision=pendingDecision;
                try {backend.resolveTick(decision.base(),decision.candidate(),decision.accept());}
                catch(SimulationFailure failure) {
                    // The response may have been lost after the native disposition. Keep the
                    // completion so the next delivery pass can replay that exact disposition.
                    pending=CompletableFuture.completedFuture(completed);
                    diagnostic=failure.diagnostic();
                    tickFailed=true;
                    reportFailure(failure);
                    return;
                }
                pendingDecision=null;
                if (!decision.accept()) {
                    audit("discarded", "Candidate no longer matches world bindings or revision", -1, -1);
                    if (!live.blockers().isEmpty()) failRemainingWindow(String.join("; ",live.blockers()));
                    else if (!revision.equals(completed.stagedBase())) failRemainingWindow("Tick revision changed before delivery");
                    else if(retryWindow)startLiveSolve(live,worldTick);
                    else failRemainingWindow("Captured inputs changed before boundary delivery");
                    return;
                }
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
                    history.pause =
                            "Accepted native interval has no verifiable world effects";
                }
                return;
            }

            if(!blockingWorld || completed.diagnostic().status()!=Status.PARTIAL
                    || acceptedTime>previousTime || !completed.observations().events().isEmpty()) {
                refreshAfterConfirmation=false;
                history.awaitingEffects = completed.observations();
            }
        }

        /*
         * Effects may still await a suitable world boundary after the numerical task completes.
         * Process retained observations independently.
         */
        if(saving)return;
        if (history.awaitingEffects != null) {
            if (!tryApplyAwaitingEffects(live, sink)) return;
        }

        /* Pause dispatch until a gap in input history is explicitly reconciled. */
        submitHead();
    }


    private boolean tryApplyAwaitingEffects(
            Frame live,
            Function<Observations,List<UUID>> sink
    ) {
        Observations result = history.awaitingEffects;

        if (result == null) return true;

        if (!result.accepted().revision().equals(revision)
                || result.accepted().end() != acceptedTime) {
            history.pause =
                    "Retained observations do not match the accepted native boundary";
            diagnostic = new Diagnostic(Status.REJECTED, history.pause);
            reportFailure(null);
            throw new SimulationFailure(Status.REJECTED,history.pause);
        }

        List<EffectReceipt> confirmed;

        long deliveryStart=System.nanoTime();
        applying = true;

        try {
            if (sink instanceof DeliverySink delivery) {
                var receipt=delivery.apply(installed,live,result,this::confirmDestroyedBoundary);
                if (!revision.equals(receipt.revision()) || receipt.acceptedTime()!=acceptedTime)
                    throw new IllegalStateException("World receipt belongs to a different accepted boundary");
                confirmed=receipt.effects();
            } else {
                confirmed=sink.apply(result).stream().map(id -> new EffectReceipt(id,EffectOutcome.LEGACY_SETTLED)).toList();
            }
        } catch (RuntimeException failure) {
            history.pause =
                    "World effect application failed; retrying at the next delivery boundary";
            diagnostic = new Diagnostic(
                    Status.REJECTED,
                    "World effect application failed: " + failure.getMessage()
            );
            reportFailure(failure);
            return false;
        } finally {
            statistics.recordDelivery(System.nanoTime() - deliveryStart);
            applying = false;
        }

        List<UUID> expected = result.events()
                .stream()
                .map(ProtectionEvent::id)
                .toList();

        if (!confirmed.isEmpty() && !confirmed.stream().map(EffectReceipt::event).toList().equals(expected)) {
            history.pause = "World confirmed an incomplete event boundary";
            diagnostic = new Diagnostic(Status.REJECTED, history.pause);
            reportFailure(null);
            throw new SimulationFailure(Status.REJECTED,history.pause);
        }

        if (!expected.isEmpty() && confirmed.isEmpty()) {
            history.pause = "Protection events await world confirmation";
            diagnostic = new Diagnostic(Status.PARTIAL, history.pause);
            return false;
        }

        if (!confirmed.isEmpty() && (!destroyedBranches.isEmpty() || !destroyedDevices.isEmpty())) {
            var destroyed = new HashSet<>(destroyedBranches);

            history.removeDestroyed(destroyedDevices, destroyed);


            installed = WorldInputHistory.withoutDestroyed(
                    installed,
                    destroyedDevices,
                    destroyed
            );
        }

        if (liveTick) {
            failedInput = null;
            failureCount = 0;
            if (audit != null) audit.delivered(revision.session(), liveWindowCaptureNanos);
        }
        acknowledgements = confirmed;
        history.awaitingEffects = null;
        if(liveTick && result.accepted().diagnostic().status()==Status.READY)
            recordCompletedWindow(result.accepted().end());

        /*
         * A missing input interval still requires reconciliation after retained effects have been
         * delivered.
         */
        if (history.missingStart < 0) {
            history.pause = "";
            diagnostic = result.accepted().diagnostic();
        } else if(!blockingWorld) {
            history.pause = "World input interval requires explicit resume";
            diagnostic = new Diagnostic(Status.PARTIAL, history.pause);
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

    private static boolean hasAudio(Frame frame) {
        return frame.branches().stream().anyMatch(b -> switch (b.model()) {
            case "voltage_controlled_gain", "broadcast_receiver", "broadcast_transmitter", "audio_source", "radio_transmitter", "carrier_mixer" -> true;
            default -> false;
        });
    }

    private static final Set<String> SHAFT_MODELS =
            Set.of("shaft_boundary", "ac_shaft", "field_shaft", "field_ac_shaft");

    private static Map<String,Double> staticParameters(String model,Map<String,Double> values) {
        if (model.equals("ideal_transformer")) return Map.of();
        if (model.equals("coupled_windings")) {
            var parameters = new HashMap<>(values);
            parameters.remove("secondaryOhms");
            return parameters;
        }
        if (!SHAFT_MODELS.contains(model)) return values;
        var parameters=new HashMap<>(values);
        parameters.remove("radiansPerSecond");
        return parameters;
    }
    private static boolean sameParameters(Frame a,Frame b) {
        if (a == b || orderedParametersMatch(a, b)) return true;
        return a.devices().stream().map(d->List.of(d.id(),staticParameters(d.model(),d.parameters()))).collect(java.util.stream.Collectors.toSet())
            .equals(b.devices().stream().map(d->List.of(d.id(),staticParameters(d.model(),d.parameters()))).collect(java.util.stream.Collectors.toSet()))
            && a.branches().stream().map(d->List.of(d.id(),staticParameters(d.model(),d.parameters()))).collect(java.util.stream.Collectors.toSet())
            .equals(b.branches().stream().map(d->List.of(d.id(),staticParameters(d.model(),d.parameters()))).collect(java.util.stream.Collectors.toSet()));
    }
    // Stable captures keep their order. For a reordered capture or a dynamic input
    // change, the set comparison above still handles model-specific exclusions.
    private static boolean orderedParametersMatch(Frame a, Frame b) {
        if (a.devices().size() != b.devices().size() || a.branches().size() != b.branches().size()) return false;
        for (int i = 0; i < a.devices().size(); i++) {
            var x = a.devices().get(i);
            var y = b.devices().get(i);
            if (!x.id().equals(y.id()) || !x.model().equals(y.model()) || !x.parameters().equals(y.parameters()))
                return false;
        }
        for (int i = 0; i < a.branches().size(); i++) {
            var x = a.branches().get(i);
            var y = b.branches().get(i);
            if (!x.id().equals(y.id()) || !x.model().equals(y.model()) || !x.parameters().equals(y.parameters()))
                return false;
        }
        return true;
    }

    private static List<IntervalValue> intervalValues(Frame frame,Double intervalStart) {
        var result=new ArrayList<IntervalValue>();
        var branches=new ArrayList<>(frame.branches());
        for(var device:frame.devices())if(!device.model().equals("ports"))branches.add(NativeWireCodec.deviceBranch(device));
        for(var b:branches) {
            if(b.audio()!=null) {
                var audio=b.audio();
                result.add(intervalStart==null || intervalStart==audio.audioStart() ? audio
                        : new IntervalValue(b.id(),audio.owner(),audio.samples(),intervalStart,null));
            } else if (b.model().equals("ideal_transformer")) {
                result.add(new IntervalValue(b.id(), b.positive().device(), ScalarInput.TURNS_GAIN,
                        b.parameters().get("secondaryTurnsPerPrimaryTurn")));
            } else if (b.model().equals("coupled_windings")) {
                result.add(new IntervalValue(b.id(), b.positive().device(), ScalarInput.SECONDARY_OHMS,
                        b.parameters().get("secondaryOhms")));
            } else if(SHAFT_MODELS.contains(b.model()))
                result.add(new IntervalValue(b.id(),b.positive().device(),null,0,b.parameters().get("radiansPerSecond")));
        }
        return result;
    }

    /** Compare world instances and electrical wiring. Dynamic input values are handled separately. */
    public static boolean sameBindings(Frame live,Frame historical) {
        if(historical==null || live==null)return false;
        if(live==historical)return true;
        if (live.devices().size() != historical.devices().size()
                || live.branches().size() != historical.branches().size()) return false;
        if (orderedBindingsMatch(live, historical)) return true;
        return live.devices().stream().map(d->List.of(d.id(),bindingModel(d.model()),d.ports())).collect(java.util.stream.Collectors.toSet())
                .equals(historical.devices().stream().map(d->List.of(d.id(),bindingModel(d.model()),d.ports())).collect(java.util.stream.Collectors.toSet()))
                && live.branches().stream().map(b->List.of(b.id(),b.positive(),b.negative(),bindingModel(b.model()),b.additionalPorts())).collect(java.util.stream.Collectors.toSet())
                .equals(historical.branches().stream().map(b->List.of(b.id(),b.positive(),b.negative(),bindingModel(b.model()),b.additionalPorts())).collect(java.util.stream.Collectors.toSet()));
    }

    private static boolean orderedBindingsMatch(Frame live, Frame historical) {
        for (int i = 0; i < live.devices().size(); i++) {
            var x = live.devices().get(i);
            var y = historical.devices().get(i);
            if (!x.id().equals(y.id()) || !bindingModel(x.model()).equals(bindingModel(y.model()))
                    || !x.ports().equals(y.ports())) return false;
        }
        for (int i = 0; i < live.branches().size(); i++) {
            var x = live.branches().get(i);
            var y = historical.branches().get(i);
            if (!x.id().equals(y.id()) || !bindingModel(x.model()).equals(bindingModel(y.model()))
                    || !x.positive().equals(y.positive()) || !x.negative().equals(y.negative())
                    || !x.additionalPorts().equals(y.additionalPorts())) return false;
        }
        return true;
    }

    private static String bindingModel(String model) {
        // Both names bind to ThermalResistor. A trip threshold change preserves the binding.
        return model.equals("thermal_fuse") ? "thermal_resistor" : model;
    }


    /**
     * Explicitly close the interval that could not be captured or processed, retaining other
     * recorded inputs.
     */
    public void resumeMissingInputs(Frame live) {
        owner();
        current = Objects.requireNonNull(live);

        if (!live.blockers().isEmpty()) {
            throw new IllegalStateException(
                    "Resolve unsupported world inputs before resuming"
            );
        }

        if (hasPendingTask()) {
            throw new IllegalStateException(
                    "Complete the in-flight native task before resuming"
            );
        }

        if (history.awaitingEffects != null) {
            throw new IllegalStateException(
                    "Resolve retained world effects before resuming missing inputs"
            );
        }

        if (history.missingStart < 0 || history.missingEnd < history.missingStart) {
            throw new IllegalStateException(
                    "No recoverable missing-input interval"
            );
        }

        history.resume();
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
        owner();if(!applying)throw new IllegalStateException("Destruction must belong to the active event boundary");
        destroyedBranches=List.copyOf(branches);
    }

    /** After the entire batch is applied, the recipient returns the resulting world topology. */
    public void confirmDestroyedBoundary(List<UUID> branches,Frame live) {
        confirmDestroyedBranches(branches);
        if(liveTick)postEffectFrame=live;
        var remaining=live.devices().stream().map(DeviceInput::id).collect(java.util.stream.Collectors.toSet());
        destroyedDevices=installed.devices().stream().map(DeviceInput::id).filter(id->!remaining.contains(id)).collect(java.util.stream.Collectors.toSet());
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
        if (!acknowledgements.isEmpty()) {
            acknowledgeBoundary();
        }
        return backend.snapshot(revision);
    }

    @Override public void close() {
        owner();closed=true;
        if (revision!=null) backend.destroy(revision.session());
        pending=null;
    }
}
