package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.wire.CeeWireIdentity;
import com.electromagnetism.integration.cee.wire.NativeConductors;

import com.george_vi.electroenergetics.foundation.nodes.*;
import com.george_vi.electroenergetics.simulation.infrastructure.*;
import java.nio.charset.StandardCharsets;
import java.util.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

final class ConductorCircuitIndex {
    private Map<InWorldNode,PortId> endpoints, addedPorts;
    private Map<Node,UUID> contacts;
    private Map<UUID,InWorldNodeConnection> owners;
    private List<DeviceInput> devices;
    private List<Branch> branches;
    private NativeConductors.Capture cached;

    private final Set<InWorldNodeConnection> dirty = new HashSet<>();
    void changed(CircuitChanges.Changes changes) {
        if (changes.all || changes.wires || !changes.chunks.isEmpty() || !changes.devices.isEmpty()) cached = null;
        dirty.addAll(changes.connections);
    }

    private boolean updatePlainWires(InfrastructureSavedData sd) {
        if (dirty.isEmpty()) return true;
        if (!devices.isEmpty() || !cached.taps().isEmpty() || !addedPorts.isEmpty() || !cached.catenary().isEmpty()
                || !sd.wireCrossContactModule.crossContacts.isEmpty() || branches.size()!=owners.size()) return false;
        var nextOwners = new HashMap<>(owners);
        nextOwners.values().removeIf(dirty::contains);
        var nextBranches = new ArrayList<Branch>();
        for (var branch : branches) if (nextOwners.containsKey(branch.id())) nextBranches.add(branch);
        var edits = new ArrayList<Map.Entry<InWorldNodeConnection,ConnectionEntry>>();
        for (var connection : dirty) {
            var geometry = sd.wireSimulationState.getConnection(connection);
            if (geometry == null) continue;
            if (!geometry.cuts.isEmpty() || geometry.isCatenary || !endpoints.containsKey(connection.node1())
                    || !endpoints.containsKey(connection.node2())) return false;
            edits.add(Map.entry(connection,geometry));
        }
        var failures = new HashMap<DeviceId,List<String>>();
        NativeConductors.capture(sd,new HashMap<>(endpoints),new HashSet<>(),new ArrayList<>(),nextBranches,
                nextOwners,Map.of(),failures,edits,false);
        if (!failures.isEmpty()) return false;
        CircuitMetrics.of(sd.level).capturedWires(dirty.size(),false);
        branches = List.copyOf(nextBranches);
        owners = Map.copyOf(nextOwners);
        dirty.clear();
        return true;
    }

    NativeConductors.Capture capture(InfrastructureSavedData infrastructure, Map<InWorldNode,PortId> ports,
            Set<DeviceId> identities, List<DeviceInput> descriptors, List<Branch> output,
            Map<UUID,InWorldNodeConnection> wires, Map<Node,UUID> stableTaps, Map<DeviceId,List<String>> blockers) {
        if (cached != null && !CircuitChanges.pending(infrastructure.level)
                && endpoints.equals(ports) && contacts.equals(stableTaps)
                && devices.stream().noneMatch(d -> identities.contains(d.id())) && updatePlainWires(infrastructure)) {
            devices.forEach(d -> identities.add(d.id()));
            ports.putAll(addedPorts);
            descriptors.addAll(devices);
            output.addAll(branches);
            wires.putAll(owners);
            return cached;
        }
        cached = null;
        dirty.clear();
        endpoints = Map.copyOf(ports);
        contacts = Map.copyOf(stableTaps);
        addCrossContacts(infrastructure,stableTaps);
        int firstDevice = descriptors.size(), firstBranch = output.size();
        var wireBlockers = new HashMap<DeviceId,List<String>>();
        var result = NativeConductors.capture(infrastructure,ports,identities,descriptors,output,wires,stableTaps,wireBlockers);
        CircuitMetrics.of(infrastructure.level).capturedWires(wires.size(),true);
        blockers.putAll(wireBlockers);
        if (wireBlockers.isEmpty() && infrastructure.getDynamicNodes().isEmpty()) {
            devices = List.copyOf(descriptors.subList(firstDevice,descriptors.size()));
            branches = List.copyOf(output.subList(firstBranch,output.size()));
            owners = Map.copyOf(wires);
            var extra = new HashMap<>(ports);
            extra.keySet().removeAll(endpoints.keySet());
            addedPorts = Map.copyOf(extra);
            cached = result;
        }
        return result;
    }

    private static void addCrossContacts(InfrastructureSavedData infrastructure, Map<Node,UUID> stableTaps) {
        var crosses = new IdentityHashMap<WireSimulationState.WireCutHandle,List<UUID>>();
        var crossByNode = new HashMap<Node,WireSimulationState.WireCutHandle>();
        for (var entry : infrastructure.wireSimulationState.getAllConnections()) {
            for (var cut : entry.getValue().cuts) {
                var handle = cut.handle();
                if (!handle.name.equals("CrossContact")) continue;
                var wire = (CeeWireIdentity) entry.getValue().wireData;
                crosses.computeIfAbsent(handle, key -> new ArrayList<>()).add(wire.electromagnetism$wireIdentity());
                crossByNode.put(cut.node(), handle);
            }
        }
        var crossIds = new IdentityHashMap<WireSimulationState.WireCutHandle,UUID>();
        crosses.forEach((handle, members) -> {
            members.sort(UUID::compareTo);
            crossIds.put(handle, UUID.nameUUIDFromBytes(("cross-contact/" + members).getBytes(StandardCharsets.UTF_8)));
        });
        crossByNode.forEach((node, handle) -> stableTaps.put(node, crossIds.get(handle)));
    }
}
