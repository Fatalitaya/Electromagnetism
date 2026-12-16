package com.electromagnetism.simulation;

import java.util.*;
import java.util.concurrent.Executor;
import static com.electromagnetism.simulation.FaultDomainGraph.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

final class FaultDomainMigration {
    record Domain(SimulationCoordinator coordinator,Set<DeviceId> members) {
        Domain {members=Set.copyOf(members);}
    }
    private final SimulationBackend backend;
    private final Executor workers;
    private final List<Domain> domains;
    private final Set<DeviceId> barrierMembers;
    private Diagnostic boundaryFailure;
    private record Pending(List<Domain> sources, Repartition request, List<Domain> replacements) {}
    private Pending pending;

    boolean pending() { return pending != null; }

    // Preserve the exact destination IDs and branch order across an uncertain JNI exchange.
    boolean resolvePending() {
        if (pending == null) return true;
        try {
            backend.repartition(pending.request());
        } catch (SimulationFailure failure) {
            if (!failure.uncertain()) pending = null;
            return failed(failure.diagnostic(), failure);
        }
        pending.sources().forEach(source -> source.coordinator().relinquish());
        domains.removeAll(pending.sources());
        domains.addAll(pending.replacements());
        pending = null;
        return true;
    }
    private final SimulationFaultLog faults=new SimulationFaultLog();
    private boolean failed(Diagnostic diagnostic,Throwable cause) {
        boundaryFailure=diagnostic;
        faults.report("Repartitioning electrical domains "+domains.stream().map(d->d.coordinator().revision()).toList(),diagnostic,cause);
        return false;
    }

    FaultDomainMigration(SimulationBackend backend,Executor workers,List<Domain> domains,Set<DeviceId> barrierMembers) {
        this.backend=backend;this.workers=workers;this.domains=domains;this.barrierMembers=barrierMembers;
    }
    Diagnostic failure(){return boundaryFailure;}
    void configure(List<Set<DeviceId>> groups) {
        if (pending()) return;
        barrierMembers.clear();
        boundaryFailure=null;
        if (domains.size() == groups.size()) {
            int index = 0;
            while (index < domains.size() && domains.get(index).members().equals(groups.get(index))) index++;
            if (index == domains.size()) {
                faults.recovered();
                return;
            }
        }
        var unmatched = new LinkedHashSet<>(groups);
        var sources = new ArrayList<Domain>();
        for (var domain : domains) if (!unmatched.remove(domain.members())) sources.add(domain);
        var targets = new ArrayList<>(unmatched);

        // Group migrations by overlap between old and new owners. Complete retirements and merges
        // before allocating independent sessions.
        while(!sources.isEmpty()) {
            if (pending()) return;
            var component=new ArrayList<Domain>();
            component.add(sources.removeFirst());
            var members=new HashSet<>(component.getFirst().members());
            var destinations=new ArrayList<Set<DeviceId>>();
            boolean expanded;
            do {
                expanded=false;
                for(var it=targets.iterator();it.hasNext();) {
                    var target=it.next();
                    if(Collections.disjoint(members,target))continue;
                    destinations.add(target);members.addAll(target);it.remove();expanded=true;
                }
                for(var it=sources.iterator();it.hasNext();) {
                    var source=it.next();
                    if(Collections.disjoint(members,source.members()))continue;
                    component.add(source);members.addAll(source.members());it.remove();expanded=true;
                }
            } while(expanded);
            if(destinations.isEmpty() && component.stream().allMatch(d->d.coordinator().canRepartition()
                    && d.coordinator().acceptedFrame().branches().isEmpty()
                    && d.coordinator().acceptedFrame().devices().isEmpty())) {
                component.forEach(d->d.coordinator().close());
                domains.removeAll(component);
            } else if(destinations.isEmpty() || !migrate(component,destinations))barrierMembers.addAll(members);
        }
        for(var target:targets)if(!migrate(List.of(),List.of(target)))barrierMembers.addAll(target);
        if(boundaryFailure==null)faults.recovered();
    }

    boolean migrate(List<Domain> sources,List<Set<DeviceId>> destinations) {
        if (pending()) return false;
        if(sources.isEmpty()) {
            // A newly disconnected circuit has no accepted state to inherit from another domain.
            var empty=new SimulationCoordinator.Frame(List.of(),List.of(),List.of(),RemovalDisposition.EXPORT_STORED_ENERGY);
            var members=destinations.getFirst();
            try {
                var revision=new Revision(backend.create(),0,0,0);
                var owner=new SimulationCoordinator(backend,workers,SimulationCoordinator.UNLIMITED_STEPS,
                        SimulationCoordinator.UNLIMITED_NANOS,revision,0,empty);
                domains.add(new Domain(owner,members));
            } catch(SimulationFailure failure) {
                return failed(failure.diagnostic(),failure);
            }
            return true;
        }
        for(var source:sources)if(!source.coordinator().canRepartition())
            return failed(new Diagnostic(Status.REJECTED,"Cannot transfer unconfirmed circuit state: "+source.coordinator().progress()),null);
        // Rebase frozen states to the latest boundary without integrating missing inputs.
        double time=sources.stream().mapToDouble(d->d.coordinator().acceptedTime()).max().orElseThrow();
        try {
            Repartition.validateSize(sources.size(), destinations.size());
            var prepared = prepare(sources, destinations, time);
            var request = new Repartition(sources.stream().map(d -> d.coordinator().revision()).toList(), prepared.targets());
            pending = new Pending(List.copyOf(sources), request, prepared.replacements());
        } catch (SimulationFailure invalid) {
            return failed(invalid.diagnostic(), invalid);
        } catch (IllegalArgumentException invalid) {
            return failed(new Diagnostic(Status.REJECTED, invalid.getMessage()), invalid);
        }
        return resolvePending();
    }

    private record Prepared(List<Partition> targets,List<Domain> replacements) {}
    private Prepared prepare(List<Domain> sources,List<Set<DeviceId>> destinations,double time) {
        var previous=combine(sources.stream().map(d->d.coordinator().acceptedFrame()).toList());
        var frames=destinations.stream().map(g->slice(previous,g)).map(f->new SimulationCoordinator.Frame(f.devices(),f.branches(),f.blockers(),f.removalDisposition(),List.of(),f.recipients())).toList();
        var targets=frames.stream().map(f->new Partition(new Revision(UUID.randomUUID(),0,0,0),NativeWireCodec.compile(new Topology(new Revision(new UUID(0,0),0,0,0),f.devices(),f.branches(),f.removalDisposition())).stream().map(Branch::id).toList())).toList();
        var replacements=new ArrayList<Domain>();
        double excluded=Math.max(0,sources.stream().mapToDouble(d->d.coordinator().progress().targetTime()+d.coordinator().progress().excludedSeconds()).max().orElse(time)-time);
        for(int index=0;index<destinations.size();index++)replacements.add(new Domain(
                new SimulationCoordinator(backend,workers,SimulationCoordinator.UNLIMITED_STEPS,SimulationCoordinator.UNLIMITED_NANOS,targets.get(index).revision(),time,frames.get(index),excluded),destinations.get(index)));
        return new Prepared(targets,List.copyOf(replacements));
    }
}
