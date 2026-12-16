package com.electromagnetism.simulation;

import java.util.*;
import com.electromagnetism.simulation.FaultDomainMigration.Domain;
import static com.electromagnetism.simulation.FaultDomainGraph.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** A common physical boundary, including candidates held across protection and delivery retries. */
final class StagedRound {
    private enum DeferredPhase { CHECK_BINDINGS, RESTORING, DISCARDING, DELIVERING }
    private enum Step { CLASSIFY, CONFIRM, DELIVER }
    private final SimulationCoordinator.Frame captured;
    final List<Domain> participants;
    private final List<SimulationCoordinator.Frame> inputs;
    final Set<DeviceId> frozen;
    private final Set<Domain> complete = new HashSet<>();
    private final Set<Domain> deferred = new LinkedHashSet<>();
    final Set<Domain> carried = new HashSet<>();
    double boundary;
    private Step step = Step.CLASSIFY;
    private int deliveryIndex, deferredIndex;
    private DeferredPhase phase = DeferredPhase.CHECK_BINDINGS;
    StagedRound(SimulationCoordinator.Frame captured, List<Domain> participants, Set<DeviceId> frozen,
                List<SimulationCoordinator.Frame> inputs) {
        this.inputs = List.copyOf(inputs);
        this.captured=captured;
        this.participants=List.copyOf(participants);
        this.frozen=Set.copyOf(frozen);
    }
    private void prepare(DomainPlanner planner, SimulationCoordinator.Frame live, double end) {
        if (step == Step.CLASSIFY) classify(planner, live, end);
        if (step == Step.CONFIRM) confirm();
    }

    private void classify(DomainPlanner planner, SimulationCoordinator.Frame live, double end) {
        var validation = captured == live ? inputs
                : planner.slicesFor(live, participants.stream().map(Domain::members).toList());
        boolean shortened;
        do {
            boundary=end;
            for(var domain:participants)boundary=Math.min(boundary,domain.coordinator().firstEventTime());
            shortened=false;
            complete.clear();
            for (int i = 0; i < participants.size(); i++) {
                var domain = participants.get(i);
                // Leave an independent event-free window staged until the world is recaptured.
                if (boundary < end && domain.coordinator().canCarryComplete(validation.get(i), end))
                    complete.add(domain);
                else shortened |= domain.coordinator().shortenCandidate(inputs.get(i), boundary);
            }
        } while(shortened);
        for(int i=0;i<participants.size();i++) {
            var domain=participants.get(i);
            var coordinator=domain.coordinator();
            if (complete.contains(domain) || (coordinator.hasReusableCandidate()
                    && coordinator.retainedMatches(validation.get(i)))) deferred.add(domain);
            else coordinator.validateCandidate(validation.get(i));
        }
        step = Step.CONFIRM;
    }

    private void confirm() {
        for (var domain : participants) {
            if (deferred.contains(domain)) continue;
            domain.coordinator().releaseRetained();
            domain.coordinator().confirmDecision();
        }
        step = Step.DELIVER;
    }

    @FunctionalInterface
    interface DeliveryGate {
        boolean needsRecapture(Domain domain, SimulationCoordinator.Frame world, SimulationCoordinator.DeliveryResult result);
    }

    Optional<SimulationCoordinator.Frame> deliver(DomainPlanner planner, SimulationCoordinator.Frame live,
                                                  double end, SimulationCoordinator.DeliverySink sink, DeliveryGate gate) {
        prepare(planner, live, end);
        SimulationCoordinator.Frame groupedFrame = null;
        List<Set<DeviceId>> currentGroups = List.of();
        while(deliveryIndex<participants.size()) {
            var domain=participants.get(deliveryIndex);
            if(!deferred.contains(domain)) {
                var current=live==captured?inputs.get(deliveryIndex):slice(live,domain.members());
                var result = domain.coordinator().finishLiveTick(current, sink);
                if (gate.needsRecapture(domain, live, result)) {
                    // The accepted effects remain with their owner. Resume the other domains
                    // only after a fresh capture, without re-entering this sink on the old frame.
                    deliveryIndex++;
                    return Optional.empty();
                }
                if (result.updatedWorld() != null) live = result.updatedWorld();
            }
            deliveryIndex++;
        }
        var order = List.copyOf(deferred);
        while(deferredIndex<order.size()) {
            if (groupedFrame != live) {
                currentGroups = FaultDomainGraph.groups(live, List.of());
                groupedFrame = live;
            }
            var domain=order.get(deferredIndex);
            var coordinator=domain.coordinator();
            var current=slice(live,domain.members());
            boolean fullWindow = complete.contains(domain);
            boolean reusable = phase == DeferredPhase.RESTORING
                    || (phase == DeferredPhase.CHECK_BINDINGS && currentGroups.contains(domain.members())
                    && (fullWindow ? coordinator.canCarryComplete(current, end) : coordinator.retainedMatches(current)));
            if (reusable) {
                if (!fullWindow) {
                    phase = DeferredPhase.RESTORING;
                    coordinator.restoreRetained();
                }
                carried.add(domain);
            } else {
                if (phase != DeferredPhase.DELIVERING) {
                    // This prefix precedes the topology change. Resolve against the captured
                    // inputs, then deliver only to the recipients that still own the effects.
                    phase = DeferredPhase.DISCARDING;
                    var input = inputs.get(participants.indexOf(domain));
                    if (fullWindow) {
                        coordinator.prepareDeferredPrefix(input, boundary);
                        complete.remove(domain);
                    }
                    coordinator.releaseRetained();
                    coordinator.validateCandidate(input);
                    coordinator.confirmDecision();
                    phase = DeferredPhase.DELIVERING;
                }
                // A retry must skip prefix preparation and the already confirmed decision.
                var result = coordinator.finishLiveTick(current, sink);
                if (gate.needsRecapture(domain, live, result)) {
                    phase = DeferredPhase.CHECK_BINDINGS;
                    deferredIndex++;
                    return Optional.empty();
                }
                if (result.updatedWorld() != null) live = result.updatedWorld();
            }
            phase = DeferredPhase.CHECK_BINDINGS;
            deferredIndex++;
        }
        return Optional.of(live);
    }
}
