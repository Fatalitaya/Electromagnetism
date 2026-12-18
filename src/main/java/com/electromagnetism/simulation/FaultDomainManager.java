package com.electromagnetism.simulation;

import java.util.*;
import com.electromagnetism.simulation.FaultDomainMigration.Domain;
import static com.electromagnetism.simulation.FaultDomainGraph.*;
import com.electromagnetism.simulation.SimulationCoordinator.DeliverySink;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/**
 * Each dimension manages its own fault domains. Independent sessions can solve concurrently within
 * a world tick.
 */
public final class FaultDomainManager implements AutoCloseable {
    public record SavedDomain(Snapshot snapshot, byte[] boundary, Set<DeviceId> members) {
        public SavedDomain {
            Objects.requireNonNull(snapshot);
            boundary = boundary.clone();
            members = Set.copyOf(members);
        }
        @Override public byte[] boundary() { return boundary.clone(); }
    }
    public record Saved(List<SavedDomain> domains) {
        public Saved {domains=List.copyOf(domains);}
    }
    private static final int PARALLELISM = Math.clamp(Integer.getInteger("electromagnetism.solverWorkers",
            Runtime.getRuntime().availableProcessors() - 1), 1, 64);
    private static final ThreadPoolExecutor POOL = new ThreadPoolExecutor(PARALLELISM, PARALLELISM,
            // Allow a full native session registry to submit before the first worker exits.
            30, TimeUnit.SECONDS, new ArrayBlockingQueue<>(512),
            Thread.ofPlatform().daemon().name("electromagnetism-solver-", 0).factory(),
            new ThreadPoolExecutor.AbortPolicy());
    static { POOL.allowCoreThreadTimeOut(true); }

    private static final String HELPER_SETTING = System.getenv("EM_TRAJECTORY_WORKER");
    private static final boolean HELPERS = PARALLELISM > 1 && (HELPER_SETTING == null || "1".equals(HELPER_SETTING));
    private static final java.util.concurrent.Semaphore PERMITS = new java.util.concurrent.Semaphore(PARALLELISM);
    private static final ThreadLocal<Boolean> DOMAIN_THREAD = new ThreadLocal<>();
    private static final java.util.concurrent.Executor WORKERS = task -> POOL.execute(() -> {
        if (!HELPERS) { task.run(); return; }
        PERMITS.acquireUninterruptibly();
        DOMAIN_THREAD.set(true);
        try { task.run(); }
        finally { DOMAIN_THREAD.remove(); PERMITS.release(); }
    });

    static boolean tryAcquireHelper(boolean resumedTick) {
        // Queued domains take priority. By default only a resumed tick can borrow an idle worker.
        return HELPERS && (resumedTick || "1".equals(HELPER_SETTING))
                && Boolean.TRUE.equals(DOMAIN_THREAD.get()) && POOL.getQueue().isEmpty()
                && !PERMITS.hasQueuedThreads() && PERMITS.tryAcquire();
    }

    static void releaseHelper() { PERMITS.release(); }

    private final SimulationBackend backend;
    private final List<Domain> domains=new ArrayList<>();
    private boolean closed;
    private final FaultDomainMigration migration;
    private long worldTick, requestedWorldTick;
    private final SolveAudit audit = new SolveAudit();
    private final DomainPlanner planner = new DomainPlanner(domains);
    private StagedRound retryRound;
    private boolean needsFreshCapture;
    // Retry failed sinks after independent domains have run, using the closing capture.
    private final Set<Domain> failedDeliveries = new LinkedHashSet<>();

    public boolean deliveryBlocked() {
        return needsFreshCapture || retryRound != null || migration.pending();
    }

    private boolean needsRecapture(Domain domain, SimulationCoordinator.Frame world,
                                   SimulationCoordinator.DeliveryResult result) {
        // An owner-specific blocker was detected before invoking the sink. The fresh frame
        // remains usable for other domains. The blocked owner still holds its accepted result.
        boolean localBlocker = result.status() == SimulationCoordinator.DeliveryStatus.BLOCKED_BEFORE_SINK
                && world.blockers().isEmpty()
                && !Collections.disjoint(domain.members(), world.recipients().blockers().keySet());
        if (result.status() != SimulationCoordinator.DeliveryStatus.COMPLETE && !localBlocker) {
            failedDeliveries.remove(domain);
            failedDeliveries.add(domain);
            needsFreshCapture = true;
            return true;
        }
        if (result.status() == SimulationCoordinator.DeliveryStatus.COMPLETE) failedDeliveries.remove(domain);
        return false;
    }

    private void requireResolvedMigration() {
        if (!migration.resolvePending()) throw new SimulationFailure(migration.failure());
    }
    private final Set<DeviceId> quarantined=new HashSet<>();
    private boolean unknownQuarantine;
    private Diagnostic restoreFailure;
    private Diagnostic inputFailure;
    private final Set<DeviceId> barrierMembers=new HashSet<>();

    public FaultDomainManager(SimulationBackend backend,Saved restored) {
        this.backend=backend;
        migration=new FaultDomainMigration(backend,WORKERS,domains,barrierMembers);
        if(restored!=null)for(var saved:restored.domains())restore(saved);
    }

    public void restore(SavedDomain saved) {
        var snapshot = saved.snapshot();
        var boundary = AcceptedWorldBoundary.decode(saved.boundary(), snapshot.revision(), snapshot.acceptedTime());
        if (!saved.members().containsAll(identities(boundary.installed())))
            throw new IllegalArgumentException("World boundary contains devices outside saved membership");
        var coordinator = new SimulationCoordinator(backend, WORKERS, snapshot, boundary);
        var domain = new Domain(coordinator, saved.members());
        domains.add(domain);
        // Reconcile restored world effects before external energy or deferred world changes.
        if (coordinator.readyForDelivery()) needsFreshCapture = true;
    }

    /** Capture revisions on the owner thread. Workers only touch their own native session. */
    public void prepareRestoredDomains() {
        if (domains.isEmpty()) return;
        var revisions = domains.stream().map(domain -> domain.coordinator().revision()).toList();
        var tasks = new ArrayList<CompletableFuture<SimulationBackend.PreparationReport>>();
        var log = com.mojang.logging.LogUtils.getLogger();
        long start = System.nanoTime();
        for (Revision revision : revisions) {
            try {
                tasks.add(CompletableFuture.supplyAsync(() -> backend.prepare(revision), WORKERS)
                        .exceptionally(error -> {
                            log.warn("Using on-demand plans for electrical session {}", revision.session(), error);
                            return null;
                        }));
            } catch (RejectedExecutionException rejected) {
                log.warn("No worker available to prepare electrical session {}", revision.session());
            }
        }
        int prepared = 0, islands = 0, newton = 0, linear = 0, reused = 0;
        long workerMicros = 0;
        for (var task : tasks) {
            var report = task.join();
            if (report == null) continue;
            prepared++;
            islands += report.islands();
            newton += report.newtonPlans();
            linear += report.linearPlans();
            reused += report.reused();
            workerMicros += report.elapsedMicros();
        }
        log.info("Electrical preparation domains={} fallback={} islands={} newton={} linear={} localReuse={} workerUs={} wallUs={}",
                prepared, revisions.size() - prepared, islands, newton, linear, reused,
                workerMicros, (System.nanoTime() - start) / 1000);
    }

    public void quarantine(Set<DeviceId> members,String reason) {
        restoreFailure=new Diagnostic(Status.REJECTED,reason);
        if(members==null)unknownQuarantine=true;
        else quarantined.addAll(members);
    }

    public Map<UUID,Set<UUID>> pendingEvents() {
        var pending=new HashMap<UUID,Set<UUID>>();
        for(var domain:domains) {
            var coordinator=domain.coordinator();
            var events=coordinator.progress().pendingEvents();
            if(!events.isEmpty())pending.put(coordinator.revision().session(),Set.copyOf(events));
        }
        return pending;
    }
    public void beginWorldTick(long tick) {
        beginWorldTick(tick, System.nanoTime());
    }

    public void beginWorldTick(long tick, long captureStartedNanos) {
        if (requestedWorldTick != tick || audit.captureStartedNanos == 0) audit.reset(captureStartedNanos);
        requestedWorldTick=tick;
        if (!migration.resolvePending() || retryRound != null) return;
        worldTick=tick;
        for(var domain:domains) {
            domain.coordinator().auditTo(audit);
            domain.coordinator().startWorldTick(tick);
        }
    }
    public void tick(SimulationCoordinator.Frame frame,DeliverySink sink) {
        if(backend.availability().status()!=Status.READY)return;
        if (!migration.resolvePending()) return;
        if (retryRound != null || needsFreshCapture) {
            resumeDelivery(frame,sink);
            return;
        }
        if(requestedWorldTick!=worldTick)beginWorldTick(requestedWorldTick);
        if (!frame.blockers().isEmpty()) {
            inputFailure = new Diagnostic(Status.UNSUPPORTED, String.join("; ", frame.blockers()));
            domains.forEach(domain -> barrierMembers.addAll(domain.members()));
            return;
        }
        var plan = planner.plan(frame, quarantined, unknownQuarantine, restoreFailure, audit);
        inputFailure = plan.failure();
        var eligible = plan.eligible();
        var frozen = plan.frozen();
        migration.configure(plan.targets());
        if (migration.pending()) return;
        barrierMembers.addAll(frozen);
        var active=eligible.keySet().stream().filter(group->Collections.disjoint(group,barrierMembers)).toList();
        var byMembers=new HashMap<Set<DeviceId>,Domain>();
        domains.forEach(domain->byMembers.put(domain.members(),domain));
        for (var group : eligible.keySet()) {
            if (!Collections.disjoint(group, barrierMembers))
                audit.skip(group, migration.failure()==null ? "Blocked domain migration" : migration.failure().reason());
        }
        var deliveryOrder=active.stream().map(byMembers::get).filter(Objects::nonNull).toList();
        var dispatchOrder=new ArrayList<>(deliveryOrder);
        dispatchOrder.sort(Comparator.comparingLong((Domain d)->d.coordinator().lastSolveNanos()).reversed());
        for(var domain:dispatchOrder) {
            domain.coordinator().auditTo(audit);
            domain.coordinator().startWorldTick(worldTick);
            domain.coordinator().tick(eligible.get(domain.members()),worldTick);
        }
        if (deliveryOrder.isEmpty()) return;
        retryRound = new StagedRound(frame, deliveryOrder, frozen,
                deliveryOrder.stream().map(d -> eligible.get(d.members())).toList());
        finishStagedWindows(frame, sink);
    }

    private void finishStagedWindows(SimulationCoordinator.Frame live, DeliverySink sink) {
        double end=worldTick*0.05+0.05;
        while (retryRound != null) {
            var round = retryRound;
            var participants = round.participants;
            try {
                var delivered = round.deliver(planner, live, end, sink, this::needsRecapture);
                if (delivered.isEmpty()) return;
                live = delivered.get();
            } catch(SimulationFailure failure) {
                inputFailure=failure.diagnostic();
                return;
            }
            if (round.boundary >= end) {
                retryRound = null;
                return;
            }
            var continuation = planner.afterProtection(round, live, quarantined, unknownQuarantine);
            var targets = continuation.targets();
            var blocked = continuation.frozen();
            // A later delivery can invalidate a previously reusable full window.
            // Resolve it before repartition can retire its native session.
            try {
                for (var iterator = round.carried.iterator(); iterator.hasNext();) {
                    var domain = iterator.next();
                    if (Collections.disjoint(domain.members(), blocked) && targets.contains(domain.members())) continue;
                    domain.coordinator().discardCarried();
                    iterator.remove();
                }
            } catch (SimulationFailure failure) {
                inputFailure = failure.diagnostic();
                return;
            }
            retryRound = null;
            migration.configure(targets);
            if (migration.pending()) {
                // Completed independent candidates still need fresh binding checks after recovery.
                if (!round.carried.isEmpty()) {
                    var carried = participants.stream().filter(round.carried::contains).toList();
                    retryRound = new StagedRound(live, carried, blocked,
                            planner.slicesFor(live, carried.stream().map(Domain::members).toList()));
                }
                return;
            }
            blocked.addAll(barrierMembers);
            var next = new ArrayList<Domain>();
            var nextInputs = new ArrayList<SimulationCoordinator.Frame>();
            for(var target:targets) {
                if(!Collections.disjoint(target,blocked))continue;
                var domain=domains.stream().filter(d->d.members().equals(target)).findFirst().orElseThrow();
                var input=slice(live,target);
                if(!input.blockers().isEmpty())continue;
                domain.coordinator().auditTo(audit);
                if(!round.carried.contains(domain))domain.coordinator().resumeWindow(input,worldTick);
                next.add(domain);
                nextInputs.add(input);
            }
            if (!next.isEmpty()) retryRound = new StagedRound(live, next, blocked, nextInputs);
        }
    }

    public static Set<DeviceId> changedBindings(SimulationCoordinator.Frame previous,SimulationCoordinator.Frame live) {
        if(previous==null)return identities(live);
        var affected=new HashSet<DeviceId>();
        var groups = FaultDomainGraph.groups(live, List.of(previous));
        var oldFrames = slices(previous, groups);
        var newFrames = slices(live, groups);
        for (int i = 0; i < groups.size(); i++) {
            var members = groups.get(i);
            var before = oldFrames.get(i);
            var after = newFrames.get(i);
            if(!SimulationCoordinator.sameBindings(after,before) || !after.waveforms().equals(before.waveforms())
                    || !after.blockers().equals(before.blockers()) || !before.recipients().sameElectricalRecipients(after.recipients()))
                affected.addAll(members);
        }
        return affected;
    }

    public Set<DeviceId> membersForBranch(UUID branch) {
        for(var domain:domains)if(domain.coordinator().acceptedBranch(branch).isPresent())return domain.members();
        return Set.of();
    }

    public boolean readyForDelivery(){return deliveryBlocked() || domains.stream().anyMatch(d->d.coordinator().readyForDelivery());}
    public void resumeDelivery(SimulationCoordinator.Frame live, DeliverySink sink) {
        deliverPending(live, sink, false);
    }

    public void endTick(SimulationCoordinator.Frame live, DeliverySink sink) {
        deliverPending(live, sink, true);
    }

    private void deliverPending(SimulationCoordinator.Frame live, DeliverySink sink, boolean closingCapture) {
        if (!migration.resolvePending()) return;
        if (!live.blockers().isEmpty()) {
            inputFailure = new Diagnostic(Status.UNSUPPORTED, String.join("; ", live.blockers()));
            domains.forEach(domain -> barrierMembers.addAll(domain.members()));
            return;
        }
        needsFreshCapture = false;
        if(retryRound!=null) {
            finishStagedWindows(live, sink);
            return;
        }
        var currentDomains = new ArrayList<Domain>();
        for (var domain : domains) {
            if (domain.coordinator().readyForDelivery() && !failedDeliveries.contains(domain))
                currentDomains.add(domain);
        }
        if (closingCapture) currentDomains.addAll(failedDeliveries);
        if (currentDomains.isEmpty()) return;
        var captured = live;
        var inputs = planner.slicesFor(captured, currentDomains.stream().map(Domain::members).toList());
        for (int i = 0; i < currentDomains.size(); i++) {
            var domain = currentDomains.get(i);
            var input = live == captured ? inputs.get(i) : slice(live, domain.members());
            var result = domain.coordinator().finishLiveTick(input, sink);
            if (needsRecapture(domain, live, result)) return;
            var updated = result.updatedWorld();
            if(updated!=null)live=updated;
        }
    }
    public SimulationCoordinator.Frame lastRecordedFrame(){return combine(domains.stream().map(d->d.coordinator().acceptedFrame()).toList());}
    public boolean canExchangeEnergy(){return !deliveryBlocked() && domains.stream().anyMatch(d->Collections.disjoint(d.members(),barrierMembers) && d.coordinator().canExchangeEnergy());}
    public boolean exchangeEnergy(SimulationCoordinator.Frame live,UUID branch,double joules,double maximum,boolean commit){
        if (deliveryBlocked()) return false;
        for(var domain:domains)if(Collections.disjoint(domain.members(),barrierMembers) && domain.coordinator().acceptedBranch(branch).isPresent())return domain.coordinator().exchangeEnergy(slice(live,domain.members()),branch,joules,maximum,commit);
        return false;
    }
    public Diagnostic status(){
        if(closed)return new Diagnostic(Status.CLOSED,"Fault domains closed");
        if(restoreFailure!=null)return restoreFailure;
        if(inputFailure!=null)return inputFailure;
        if(migration.failure()!=null)return migration.failure();
        for(var domain:domains){var status=domain.coordinator().status();if(status.status()!=Status.READY)return status;}
        return backend.availability();
    }
    public Set<DeviceId> faultedRecipients() {
        var result=new HashSet<DeviceId>(barrierMembers);
        for(var domain:domains) {
            if(domain.coordinator().faulted())result.addAll(domain.members());
        }
        return result;
    }
    public record TickReport(long tick,List<SimulationCoordinator.TickProgress> domains,Diagnostic diagnostic,
                             long captureToDeliveryNanos,long captureNanos,List<SolveAudit.Event> requests,long waitNanos,long auditTick,
                             SolveAudit.Timings timings) {
        public TickReport(long tick,List<SimulationCoordinator.TickProgress> domains,Diagnostic diagnostic,
                          long captureToDeliveryNanos,long captureNanos,List<SolveAudit.Event> requests,long waitNanos,long auditTick) {
            this(tick,domains,diagnostic,captureToDeliveryNanos,captureNanos,requests,waitNanos,auditTick,SolveAudit.Timings.EMPTY);
        }
        public TickReport(long tick,List<SimulationCoordinator.TickProgress> domains,Diagnostic diagnostic,long captureToDeliveryNanos,long captureNanos) {
            this(tick,domains,diagnostic,captureToDeliveryNanos,captureNanos,List.of(),0,tick);
        }
        public TickReport(long tick,List<SimulationCoordinator.TickProgress> domains,Diagnostic diagnostic,long captureToDeliveryNanos) {
            this(tick,domains,diagnostic,captureToDeliveryNanos,0);
        }
        public TickReport(long tick,List<SimulationCoordinator.TickProgress> domains,Diagnostic diagnostic) {
            this(tick,domains,diagnostic,0,0);
        }
    }
    public Optional<UUID> solvingDomain(UUID branch) {
        return domains.stream().map(Domain::coordinator).map(d -> d.solvingSession(branch))
                .filter(Objects::nonNull).findFirst();
    }

    public TickReport progress(){return progress(0,0);}
    public TickReport progress(long captureToDeliveryNanos){return progress(captureToDeliveryNanos,0);}
    public TickReport progress(long captureToDeliveryNanos,long captureNanos){
        return new TickReport(worldTick,domains.stream().map(d->d.coordinator().tickProgress()).toList(),status(),captureToDeliveryNanos,captureNanos,List.copyOf(audit.events),audit.waitNanos,requestedWorldTick,audit.timings());
    }
    public Saved checkpoint() {
        requireResolvedMigration();
        var saved=new ArrayList<SavedDomain>();
        for(var domain:domains) {
            var coordinator=domain.coordinator();
            saved.add(coordinator.checkpoint(domain.members()));
        }
        return new Saved(saved);
    }
    @Override public void close() {
        if (closed) return;
        requireResolvedMigration();
        domains.forEach(d -> d.coordinator().close());
        closed = true;
    }
}
