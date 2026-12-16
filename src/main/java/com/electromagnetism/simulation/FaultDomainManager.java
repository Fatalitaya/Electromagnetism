package com.electromagnetism.simulation;

import java.util.*;
import com.electromagnetism.simulation.FaultDomainMigration.Domain;
import static com.electromagnetism.simulation.FaultDomainGraph.*;
import java.util.function.Function;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/**
 * Each dimension manages its own fault domains. Independent sessions can solve concurrently within
 * a world tick.
 */
public final class FaultDomainManager implements AutoCloseable {
    public record SavedDomain(Snapshot snapshot,byte[] history,boolean tickBoundary,Set<DeviceId> members) {
        public SavedDomain(Snapshot snapshot,byte[] history,boolean tickBoundary){this(snapshot,history,tickBoundary,null);}
        public SavedDomain {history=history.clone();members=members==null?null:Set.copyOf(members);}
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
    private enum DeferredPhase { CHECK_BINDINGS, RESTORING, DISCARDING, DELIVERING }

    private static final class StagedRound {
        final SimulationCoordinator.Frame captured;
        final List<Domain> participants;
        final List<SimulationCoordinator.Frame> inputs;
        final Set<DeviceId> frozen;
        final Set<Domain> complete = new HashSet<>();
        final Set<Domain> deferred=new LinkedHashSet<>(), carried=new HashSet<>();
        double boundary;
        boolean classified, confirmed;
        int deliveryIndex, deferredIndex;
        DeferredPhase phase = DeferredPhase.CHECK_BINDINGS;
        StagedRound(SimulationCoordinator.Frame captured, List<Domain> participants, Set<DeviceId> frozen,
                    List<SimulationCoordinator.Frame> inputs) {
            this.inputs = List.copyOf(inputs);
            this.captured=captured;
            this.participants=List.copyOf(participants);
            this.frozen=Set.copyOf(frozen);
        }
    }
    private StagedRound retryRound;
    private Domain awaitingRecapture;

    public boolean deliveryBlocked() {
        return awaitingRecapture != null || retryRound != null || migration.pending();
    }

    private boolean needsRecapture(Domain domain, SimulationCoordinator.Frame world,
                                   SimulationCoordinator.DeliveryResult result) {
        // An owner-specific blocker was detected before invoking the sink. The fresh frame
        // remains usable for other domains. The blocked owner still holds its accepted result.
        boolean localBlocker = result.status() == SimulationCoordinator.DeliveryStatus.BLOCKED_BEFORE_SINK
                && world.blockers().isEmpty()
                && !Collections.disjoint(domain.members(), world.recipients().blockers().keySet());
        if (result.status() != SimulationCoordinator.DeliveryStatus.COMPLETE && !localBlocker) {
            awaitingRecapture = domain;
            return true;
        }
        if (awaitingRecapture == domain) awaitingRecapture = null;
        return false;
    }

    /** A device can connect two old owners through a newly captured group and vice versa. */
    private void expandDependencies(Set<DeviceId> members, List<Set<DeviceId>> groups) {
        int size;
        do {
            size = members.size();
            for (var group : groups) {
                if (!Collections.disjoint(group, members)) members.addAll(group);
            }
            for (var domain : domains) {
                if (!Collections.disjoint(domain.members(), members)) members.addAll(domain.members());
            }
        } while (size != members.size());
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
        var coordinator=new SimulationCoordinator(backend,WORKERS,SimulationCoordinator.UNLIMITED_STEPS,
                SimulationCoordinator.UNLIMITED_NANOS,saved.snapshot(),saved.history(),saved.tickBoundary(),true);
        var members=saved.members()==null?identities(coordinator.acceptedFrame()):saved.members();
        var domain = new Domain(coordinator, members);
        domains.add(domain);
        // Reconcile restored world effects before external energy or deferred world changes.
        if (awaitingRecapture == null && coordinator.readyForDelivery()) awaitingRecapture = domain;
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
            domain.coordinator().beginTick();
        }
    }
    private SimulationCoordinator.Frame groupingFrame, slicingFrame;
    private List<SimulationCoordinator.Frame> groupingAccepted = List.of(), cachedSlices = List.of();
    private List<Set<DeviceId>> cachedGroups = List.of(), slicingGroups = List.of();

    private static boolean sameDependencies(SimulationCoordinator.Frame a, SimulationCoordinator.Frame b) {
        if (a == b) return true;
        if (a == null || b == null) return false;
        return sameWorldDependencies(a.recipients(),b.recipients()) && a.waveforms().equals(b.waveforms())
                && SimulationCoordinator.sameBindings(a,b);
    }

    private static boolean sameWorldDependencies(WorldRecipients before, WorldRecipients after) {
        return before.mechanicalNetworks().equals(after.mechanicalNetworks())
                && before.damageGroups().equals(after.damageGroups()) && before.assemblies().equals(after.assemblies())
                && before.effects().equals(after.effects()) && before.blockers().keySet().equals(after.blockers().keySet());
    }

    private List<Set<DeviceId>> groupsFor(SimulationCoordinator.Frame frame) {
        var accepted = domains.stream().map(d -> d.coordinator().acceptedFrame()).toList();
        if (groupingFrame == null || groupingAccepted.size() != accepted.size()) {
            cachedGroups = FaultDomainGraph.groups(frame, accepted);
        } else {
            var affected = new HashSet<DeviceId>();
            collectChanges(groupingFrame,frame,affected);
            for (int i=0;i<accepted.size();i++) collectChanges(groupingAccepted.get(i),accepted.get(i),affected);
            if (!affected.isEmpty()) cachedGroups = regroup(frame,accepted,affected);
        }
        groupingAccepted = accepted;
        groupingFrame = frame;
        return cachedGroups;
    }

    private static void collectChanges(SimulationCoordinator.Frame before, SimulationCoordinator.Frame after,
                                       Set<DeviceId> affected) {
        if (sameDependencies(before,after)) return;
        if (before == null || after == null || !sameWorldDependencies(before.recipients(),after.recipients())
                || !before.waveforms().equals(after.waveforms())) {
            affected.addAll(identities(before));
            affected.addAll(identities(after));
            return;
        }
        var oldDevices = new HashSet<DeviceId>();
        before.devices().forEach(d -> oldDevices.add(d.id()));
        for (var d : after.devices()) if (!oldDevices.remove(d.id())) affected.add(d.id());
        affected.addAll(oldDevices);
        var oldBranches = new HashMap<UUID,Branch>();
        before.branches().forEach(b -> oldBranches.put(b.id(),b));
        for (var branch : after.branches()) {
            var old = oldBranches.remove(branch.id());
            if (old != null && old.positive().equals(branch.positive()) && old.negative().equals(branch.negative())
                    && old.additionalPorts().equals(branch.additionalPorts())) continue;
            if (old != null) addEndpoints(old,affected);
            addEndpoints(branch,affected);
        }
        oldBranches.values().forEach(b -> addEndpoints(b,affected));
    }

    private static void addEndpoints(Branch branch, Set<DeviceId> owners) {
        owners.add(branch.positive().device());
        owners.add(branch.negative().device());
        branch.additionalPorts().forEach(p -> owners.add(p.device()));
    }

    private List<Set<DeviceId>> regroup(SimulationCoordinator.Frame frame,List<SimulationCoordinator.Frame> accepted,
                                        Set<DeviceId> affected) {
        var remaining = new ArrayList<Set<DeviceId>>();
        for (var group : cachedGroups) {
            if (!Collections.disjoint(group,affected)) affected.addAll(group);
            else if (!group.isEmpty()) remaining.add(group);
        }
        // Slice moves owned blockers into diagnostics. Preserve their identities when partitioning.
        if (!frame.recipients().blockers().isEmpty() || accepted.stream().filter(Objects::nonNull)
                .anyMatch(f -> !f.recipients().blockers().isEmpty())) return FaultDomainGraph.groups(frame,accepted);
        var local = accepted.stream().filter(Objects::nonNull).map(f -> slice(f,affected)).toList();
        for (var group : FaultDomainGraph.groups(slice(frame,affected),local)) if (!group.isEmpty()) remaining.add(group);
        remaining.sort(Comparator.comparing(group -> group.stream().map(DeviceId::instance).min(UUID::compareTo).orElseThrow()));
        return remaining.isEmpty() ? List.of(Set.of()) : List.copyOf(remaining);
    }

    private List<SimulationCoordinator.Frame> slicesFor(SimulationCoordinator.Frame frame, List<Set<DeviceId>> groups) {
        if (frame != slicingFrame || !groups.equals(slicingGroups)) {
            cachedSlices = slices(frame, groups);
            slicingGroups = List.copyOf(groups);
            slicingFrame = frame;
        }
        return cachedSlices;
    }

    public void tick(SimulationCoordinator.Frame frame,Function<Observations,List<UUID>> sink) {
        if(backend.availability().status()!=Status.READY)return;
        if (!migration.resolvePending()) return;
        if (retryRound != null || awaitingRecapture != null) {
            endTick(frame,sink);
            return;
        }
        if(requestedWorldTick!=worldTick)beginWorldTick(requestedWorldTick);
        var groups=groupsFor(frame);
        var known=new HashSet<DeviceId>();
        if(unknownQuarantine)domains.forEach(domain->known.addAll(domain.members()));
        var eligible=new LinkedHashMap<Set<DeviceId>,SimulationCoordinator.Frame>();
        var frozen=new HashSet<DeviceId>();
        inputFailure=null;
        var available = new ArrayList<Set<DeviceId>>();
        for(var group:groups) {
            if(!Collections.disjoint(group,quarantined) || (unknownQuarantine && !known.containsAll(group))) {
                audit.skip(group, restoreFailure == null ? "Quarantined domain" : restoreFailure.reason());
                frozen.addAll(group);
                continue;
            }
            available.add(group);
        }
        var inputs = slicesFor(frame, available);
        for (int i = 0; i < available.size(); i++) {
            var group = available.get(i);
            var input = inputs.get(i);
            if(!input.blockers().isEmpty()) {
                inputFailure=new Diagnostic(Status.UNSUPPORTED,String.join("; ",input.blockers()));
                audit.skip(group,inputFailure.reason());
                frozen.addAll(group);
            } else eligible.put(group,input);
        }
        // Freeze all source domains involved in a blocked migration to retain their last accepted
        // states.
        if (!frozen.isEmpty()) expandDependencies(frozen, groups);
        var frozenOwners=domains.stream().filter(domain->!Collections.disjoint(domain.members(),frozen)).toList();
        eligible.keySet().removeIf(group->!Collections.disjoint(group,frozen));
        var desired=new ArrayList<>(eligible.keySet());
        frozenOwners.forEach(domain->desired.add(domain.members()));
        migration.configure(desired);
        if (migration.pending()) return;
        barrierMembers.addAll(frozen);
        var active=eligible.keySet().stream().filter(group->Collections.disjoint(group,barrierMembers)).toList();
        var byMembers=new HashMap<Set<DeviceId>,Domain>();
        domains.forEach(domain->byMembers.put(domain.members(),domain));
        for (int i = 0; i < available.size(); i++) {
            var group = available.get(i);
            if (!Collections.disjoint(group,barrierMembers) && inputs.get(i).blockers().isEmpty())
                audit.skip(group, migration.failure()==null ? "Blocked domain migration" : migration.failure().reason());
        }
        var deliveryOrder=active.stream().map(byMembers::get).filter(Objects::nonNull).toList();
        var dispatchOrder=new ArrayList<>(deliveryOrder);
        dispatchOrder.sort(Comparator.comparingLong((Domain d)->d.coordinator().lastSolveNanos()).reversed());
        if (backend.stagesTicks()) for(var domain:dispatchOrder) {
            domain.coordinator().auditTo(audit);
            domain.coordinator().startWorldTick(worldTick);
            domain.coordinator().tick(eligible.get(domain.members()),worldTick);
        }
        if(backend.stagesTicks()) {
            if (deliveryOrder.isEmpty()) return;
            // Keep the exact captured slices in delivery order across a retry.
            // An updated live frame still requires fresh slices for validation.
            retryRound = new StagedRound(frame, deliveryOrder, frozen,
                    deliveryOrder.stream().map(d -> eligible.get(d.members())).toList());
            finishStagedWindows(frame, sink);
            return;
        }
        var live=frame;
        List<Set<DeviceId>> liveGroups=groups;
        for(var domain:deliveryOrder) {
            var current=live==frame?eligible.get(domain.members()):slice(live,domain.members());
            if(live!=frame && liveGroups.stream().anyMatch(g->!Collections.disjoint(g,domain.members())
                    && !domain.members().containsAll(g))) {
                current=new SimulationCoordinator.Frame(current.devices(),current.branches(),
                        List.of("Protection changed fault-domain membership during this tick"),
                        current.removalDisposition(),current.waveforms(),current.recipients());
            }
            if (!backend.stagesTicks()) {
                domain.coordinator().auditTo(audit);
                domain.coordinator().startWorldTick(worldTick);
                domain.coordinator().tick(current,worldTick);
            }
            var result = domain.coordinator().finishLiveTick(current, sink);
            if (needsRecapture(domain, live, result)) return;
            var updated = result.updatedWorld();
            if(updated!=null) {
                live=updated;
                liveGroups=FaultDomainGraph.groups(live,List.of());
            }
        }
        if(live!=frame)finishMergedWindows(live,frozen,sink);
    }

    private void classifyRound(StagedRound round, SimulationCoordinator.Frame live, double end) {
        var participants = round.participants;
        var inputs = round.inputs;
        var validation = round.captured == live ? inputs
                : slicesFor(live, participants.stream().map(Domain::members).toList());
        boolean shortened;
        do {
            round.boundary=end;
            for(var domain:participants)round.boundary=Math.min(round.boundary,domain.coordinator().firstEventTime());
            shortened=false;
            round.complete.clear();
            for (int i = 0; i < participants.size(); i++) {
                var domain = participants.get(i);
                // Leave an independent event-free window staged until the world is recaptured.
                if (round.boundary < end && domain.coordinator().canCarryComplete(validation.get(i), end))
                    round.complete.add(domain);
                else shortened |= domain.coordinator().shortenCandidate(inputs.get(i), round.boundary);
            }
        } while(shortened);
        for(int i=0;i<participants.size();i++) {
            var domain=participants.get(i);
            var coordinator=domain.coordinator();
            if (round.complete.contains(domain) || (coordinator.hasReusableCandidate()
                    && coordinator.retainedMatches(validation.get(i)))) round.deferred.add(domain);
            else coordinator.validateCandidate(validation.get(i));
        }
        round.classified = true;
    }

    private void confirmRound(StagedRound round) {
        for (var domain : round.participants) {
            if (round.deferred.contains(domain)) continue;
            domain.coordinator().releaseRetained();
            domain.coordinator().confirmDecision();
        }
        round.confirmed = true;
    }

    private void finishStagedWindows(SimulationCoordinator.Frame live, Function<Observations,List<UUID>> sink) {
        double end=worldTick*0.05+0.05;
        while (retryRound != null) {
            var round = retryRound;
            var participants = round.participants;
            var inputs = round.inputs;
            SimulationCoordinator.Frame groupedFrame = null;
            List<Set<DeviceId>> currentGroups = List.of();
            try {
                if (!round.classified) classifyRound(round, live, end);
                if (!round.confirmed) confirmRound(round);
                while(round.deliveryIndex<participants.size()) {
                    var domain=participants.get(round.deliveryIndex);
                    if(!round.deferred.contains(domain)) {
                        var current=live==round.captured?inputs.get(round.deliveryIndex):slice(live,domain.members());
                        var result = domain.coordinator().finishLiveTick(current, sink, false);
                        if (needsRecapture(domain, live, result)) return;
                        if (result.updatedWorld() != null) live = result.updatedWorld();
                    }
                    round.deliveryIndex++;
                }
                var deferred=List.copyOf(round.deferred);
                while(round.deferredIndex<deferred.size()) {
                    if (groupedFrame != live) {
                        currentGroups = FaultDomainGraph.groups(live, List.of());
                        groupedFrame = live;
                    }
                    var domain=deferred.get(round.deferredIndex);
                    var coordinator=domain.coordinator();
                    var current=slice(live,domain.members());
                    boolean complete = round.complete.contains(domain);
                    boolean reusable = round.phase == DeferredPhase.RESTORING
                            || (round.phase == DeferredPhase.CHECK_BINDINGS && currentGroups.contains(domain.members())
                            && (complete ? coordinator.canCarryComplete(current, end) : coordinator.retainedMatches(current)));
                    if (reusable) {
                        if (!complete) {
                            round.phase = DeferredPhase.RESTORING;
                            coordinator.restoreRetained();
                        }
                        round.carried.add(domain);
                    } else {
                        if (round.phase != DeferredPhase.DELIVERING) {
                            // This prefix precedes the topology change. Resolve against the captured
                            // inputs, then deliver only to the recipients that still own the effects.
                            round.phase = DeferredPhase.DISCARDING;
                            var input = inputs.get(participants.indexOf(domain));
                            if (complete) {
                                coordinator.prepareDeferredPrefix(input, round.boundary);
                                round.complete.remove(domain);
                            }
                            coordinator.releaseRetained();
                            coordinator.validateCandidate(input);
                            coordinator.confirmDecision();
                            round.phase = DeferredPhase.DELIVERING;
                        }
                        // A retry must skip prefix preparation and the already confirmed decision.
                        var result = coordinator.finishLiveTick(current, sink, false);
                        if (needsRecapture(domain, live, result)) return;
                        if (result.updatedWorld() != null) live = result.updatedWorld();
                    }
                    round.phase = DeferredPhase.CHECK_BINDINGS;
                    round.deferredIndex++;
                }
            } catch(SimulationFailure failure) {
                inputFailure=failure.diagnostic();
                return;
            }
            retryRound=null;
            if(round.boundary>=end)return;
            var blocked=new HashSet<>(round.frozen);
            for(var domain:domains)
                if(!round.carried.contains(domain) && (!participants.contains(domain) || domain.coordinator().faulted() || !domain.coordinator().canRepartition()
                        || domain.coordinator().acceptedTime()!=round.boundary))blocked.addAll(domain.members());
            var groups = groupedFrame == live ? currentGroups : FaultDomainGraph.groups(live, List.of());
            expandDependencies(blocked, groups);
            var targets=new ArrayList<>(groups.stream().filter(g->Collections.disjoint(g,blocked)).toList());
            for(var domain:domains)if(!Collections.disjoint(domain.members(),blocked))targets.add(domain.members());
            migration.configure(targets);
            if (migration.pending()) {
                // Completed independent candidates still need fresh binding checks after recovery.
                if (!round.carried.isEmpty()) {
                    var carried = participants.stream().filter(round.carried::contains).toList();
                    retryRound = new StagedRound(live, carried, round.frozen,
                            slicesFor(live, carried.stream().map(Domain::members).toList()));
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
            if (!next.isEmpty()) retryRound = new StagedRound(live, next, round.frozen, nextInputs);
        }
    }

    private void finishMergedWindows(SimulationCoordinator.Frame live,Set<DeviceId> frozen,
                                     Function<Observations,List<UUID>> sink) {
        double start=worldTick*0.05;
        double end=start+0.05;
        boolean recaptured;
        do {
            recaptured=false;
            var liveGroups=FaultDomainGraph.groups(live,List.of());
            for(var group:liveGroups) {
                if(!Collections.disjoint(group,frozen) || !Collections.disjoint(group,barrierMembers))continue;
                if(domains.stream().anyMatch(d->d.members().containsAll(group)))continue;
                var members=new HashSet<>(group);
                expandDependencies(members, liveGroups);
                if(!Collections.disjoint(members,frozen) || !Collections.disjoint(members,barrierMembers))continue;
                var sources=domains.stream().filter(d->!Collections.disjoint(d.members(),members)).toList();
                if(sources.isEmpty())continue;
                var targets=liveGroups.stream().filter(g->!Collections.disjoint(g,members)).toList();
                double boundary=Math.max(start,sources.getFirst().coordinator().acceptedTime());
                if(sources.stream().anyMatch(d->Math.max(start,d.coordinator().acceptedTime())!=boundary)) {
                    inputFailure=new Diagnostic(Status.REJECTED,"Merged fault domains have different accepted times within this tick");
                    continue;
                }
                if(boundary>=end)continue;
                if (!migration.migrate(sources, targets)) {
                    if (migration.pending()) return;
                    continue;
                }
                for(var target:targets) {
                    var input=slice(live,target);
                    var mergedDomain = domains.stream().filter(d -> target.equals(d.members())).findFirst().orElseThrow();
                    var merged = mergedDomain.coordinator();
                    if(recaptured && FaultDomainGraph.groups(live,List.of()).stream().anyMatch(g->
                            !Collections.disjoint(g,target) && !target.containsAll(g)))continue;
                    merged.auditTo(audit);
                    merged.startWorldTick(worldTick);
                    merged.tick(input, worldTick, true);
                    var result = merged.finishLiveTick(input, sink);
                    if (needsRecapture(mergedDomain, live, result)) return;
                    var changed = result.updatedWorld();
                    if(changed!=null) {
                        live=changed;
                        recaptured=true;
                    }
                }
                if(recaptured)break;
            }
        } while(recaptured);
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
    public void endTick(SimulationCoordinator.Frame live,Function<Observations,List<UUID>> sink) {
        if (!migration.resolvePending()) return;
        if(retryRound!=null) {
            finishStagedWindows(live, sink);
            return;
        }
        var currentDomains = new ArrayList<>(domains);
        if (awaitingRecapture != null && currentDomains.remove(awaitingRecapture))
            currentDomains.addFirst(awaitingRecapture);
        var captured = live;
        var inputs = slicesFor(captured, currentDomains.stream().map(Domain::members).toList());
        for (int i = 0; i < currentDomains.size(); i++) {
            var domain = currentDomains.get(i);
            var input = live == captured ? inputs.get(i) : slice(live, domain.members());
            var result = domain.coordinator().finishLiveTick(input, sink);
            if (needsRecapture(domain, live, result)) return;
            var updated = result.updatedWorld();
            if(updated!=null)live=updated;
        }
    }
    public SimulationCoordinator.Frame lastRecordedFrame(){return combine(domains.stream().map(d->d.coordinator().lastRecordedFrame()).toList());}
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
            saved.add(new SavedDomain(coordinator.acceptedSnapshot(),coordinator.acceptedBoundary(),true,domain.members()));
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
