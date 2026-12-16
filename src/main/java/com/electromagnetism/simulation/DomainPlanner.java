package com.electromagnetism.simulation;

import java.util.*;
import com.electromagnetism.simulation.FaultDomainMigration.Domain;
import static com.electromagnetism.simulation.FaultDomainGraph.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Derives the migration targets and the dependency closure of unavailable owners. */
final class DomainPlanner {
    private final List<Domain> domains;
    DomainPlanner(List<Domain> domains) { this.domains = domains; }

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

    List<SimulationCoordinator.Frame> slicesFor(SimulationCoordinator.Frame frame, List<Set<DeviceId>> groups) {
        if (frame != slicingFrame || !groups.equals(slicingGroups)) {
            cachedSlices = slices(frame, groups);
            slicingGroups = List.copyOf(groups);
            slicingFrame = frame;
        }
        return cachedSlices;
    }

    record Plan(List<Set<DeviceId>> targets, Map<Set<DeviceId>, SimulationCoordinator.Frame> eligible,
                Set<DeviceId> frozen, Diagnostic failure) {}

    Plan plan(SimulationCoordinator.Frame frame, Set<DeviceId> quarantined, boolean unknownQuarantine,
              Diagnostic restoreFailure, SolveAudit audit) {
        var groups=groupsFor(frame);
        var known = knownOwners(unknownQuarantine);
        var eligible=new LinkedHashMap<Set<DeviceId>,SimulationCoordinator.Frame>();
        var frozen=new HashSet<DeviceId>();
        // A pending world receipt or late worker still owns its original circuit.
        for (var domain : domains) {
            if (!domain.coordinator().canRepartition()) frozen.addAll(domain.members());
        }
        Diagnostic inputFailure=null;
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
        eligible.keySet().removeIf(group->!Collections.disjoint(group,frozen));
        var desired = targets(eligible.keySet(), frozen);
        return new Plan(desired, eligible, frozen, inputFailure);
    }

    private Set<DeviceId> knownOwners(boolean needed) {
        var known = new HashSet<DeviceId>();
        if (needed) domains.forEach(domain -> known.addAll(domain.members()));
        return known;
    }

    private List<Set<DeviceId>> targets(Collection<Set<DeviceId>> available, Set<DeviceId> frozen) {
        var desired = new ArrayList<>(available);
        for (var domain : domains) {
            if (!Collections.disjoint(domain.members(), frozen)) desired.add(domain.members());
        }
        return desired;
    }

    record Continuation(List<Set<DeviceId>> targets, Set<DeviceId> frozen) {}

    Continuation afterProtection(StagedRound round, SimulationCoordinator.Frame live,
                                 Set<DeviceId> quarantined, boolean unknownQuarantine) {
        var frozen = new HashSet<>(round.frozen);
        var known = knownOwners(unknownQuarantine);
        var groups = FaultDomainGraph.groups(live, List.of());
        for (var group : groups) {
            if (!Collections.disjoint(group, quarantined) || unknownQuarantine && !known.containsAll(group)
                    || !Collections.disjoint(group, live.recipients().blockers().keySet()))
                frozen.addAll(group);
        }
        for (var domain : domains) {
            if (round.carried.contains(domain)) continue;
            var owner = domain.coordinator();
            if (!round.participants.contains(domain) || owner.faulted() || !owner.canRepartition()
                    || owner.acceptedTime() != round.boundary) frozen.addAll(domain.members());
        }
        expandDependencies(frozen, groups);
        var available = groups.stream().filter(group -> Collections.disjoint(group, frozen)).toList();
        return new Continuation(targets(available, frozen), frozen);
    }
}
