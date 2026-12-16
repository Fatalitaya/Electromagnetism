package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.CeeDeviceIdentity;
import com.electromagnetism.integration.cee.device.NativeAlternators;
import com.electromagnetism.integration.cee.device.NativeCaptureContext;
import com.electromagnetism.integration.cee.device.NativePanels;
import com.electromagnetism.integration.cee.device.NativeDeviceCapture;

import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.InWorldNode;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import it.unimi.dsi.fastutil.objects.Object2ObjectOpenHashMap;
import it.unimi.dsi.fastutil.objects.ObjectOpenHashSet;
import java.util.*;
import java.util.function.BooleanSupplier;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Reuse independently captured device models when another device needs a new world input. */
final class DeviceCircuitIndex {
    private record Entry(SimulatedDevice device, List<DeviceInput> devices, List<Branch> branches,
                         Map<InWorldNode,PortId> ports, Set<UUID> owners, List<WaveformChannel> waveforms, BooleanSupplier current) {}
    private final Map<DeviceId,Entry> entries = new HashMap<>();

    // Copy the occupied hash tables as arrays. Re-inserting every fixed terminal
    // into a new map dominated capture in worlds with many independent grids.
    // Only the copies may receive dynamic terminals, wire taps and panel parts.
    private record FixedInputs(List<DeviceInput> devices, List<Branch> branches, List<WaveformChannel> waveforms,
                               Object2ObjectOpenHashMap<InWorldNode,PortId> ports,
                               Object2ObjectOpenHashMap<UUID,SimulatedDevice> owners,
                               ObjectOpenHashSet<DeviceId> identities, List<BooleanSupplier> settings) {
        boolean current() {
            for (var setting : settings) if (!setting.getAsBoolean()) return false;
            return true;
        }
    }
    private FixedInputs fixed;

    record Sample(NativeCaptureContext context, List<SimulatedDevice> remaining) {}

    Sample begin(WorldDeviceIndex index, InfrastructureSavedData infrastructure, NativePanels panels,
                 NativeAlternators alternators, Map<SimulatedDevice,List<SimulatedDevice>> assemblies,
                 Set<UUID> fuses, double time) {
        if (fixed == null || !fixed.current()) {
            fixed = captureFixed(index, infrastructure, panels, alternators, assemblies, fuses, time);
        }
        if (fixed == null) {
            // Capture individually so the failed input is attributed to the right owner.
            return new Sample(new NativeCaptureContext(infrastructure, panels, alternators, new HashMap<>(),
                    assemblies, fuses, time, new ArrayList<>(), new ArrayList<>(), new ArrayList<>(),
                    new HashMap<>(), new HashSet<>()), index.registered());
        }
        return new Sample(new NativeCaptureContext(infrastructure, panels, alternators, fixed.owners().clone(),
                assemblies, fuses, time, new ArrayList<>(fixed.devices()), new ArrayList<>(fixed.branches()),
                new ArrayList<>(fixed.waveforms()), fixed.ports().clone(), fixed.identities().clone()), index.sampled());
    }

    private FixedInputs captureFixed(WorldDeviceIndex index, InfrastructureSavedData infrastructure, NativePanels panels,
                                     NativeAlternators alternators, Map<SimulatedDevice,List<SimulatedDevice>> assemblies,
                                     Set<UUID> fuses, double time) {
        int count = index.registered().size();
        var ports = new Object2ObjectOpenHashMap<InWorldNode,PortId>(count * 2);
        var owners = new Object2ObjectOpenHashMap<UUID,SimulatedDevice>(count);
        var ids = new ObjectOpenHashSet<DeviceId>(count);
        var settings = new ArrayList<BooleanSupplier>();
        var local = new NativeCaptureContext(infrastructure, panels, alternators, owners, assemblies, fuses, time,
                new ArrayList<>(), new ArrayList<>(), new ArrayList<>(), ports, ids);
        var capture = new NativeDeviceCapture(local);
        try {
            for (var device : index.fixed()) {
                if (!(device instanceof CeeDeviceIdentity identity) || !identity.electromagnetism$identityProblem().isEmpty())
                    return null;
                var id = identity.electromagnetism$nativeIdentity();
                if (!ids.add(id)) return null;
                capture(capture, local, device, id);
                var current = entries.get(id).current();
                if (current != null) settings.add(current);
            }
        } catch (IllegalArgumentException | IllegalStateException invalid) {
            return null;
        }
        return new FixedInputs(List.copyOf(local.descriptors()), List.copyOf(local.branches()),
                List.copyOf(local.waveforms()), ports, owners, ids, List.copyOf(settings));
    }

    void invalidate(CircuitChanges.Changes changes) {
        if (changes.all || !changes.devices.isEmpty() || !changes.settings.isEmpty() || !changes.chunks.isEmpty())
            fixed = null;
        if (changes.all) entries.clear();
        else if (!changes.devices.isEmpty() || !changes.settings.isEmpty())
            entries.values().removeIf(entry -> changes.devices.contains(entry.device().pos) || changes.settings.contains(entry.device().pos));
    }
    void retain(Set<DeviceId> present) { entries.keySet().retainAll(present); }

    void capture(NativeDeviceCapture capture, NativeCaptureContext target, SimulatedDevice device, DeviceId id) {
        if (!NativeDeviceCapture.canCacheModel(device)) {
            capture.capture(device, id);
            CircuitMetrics.of(target.infrastructure().level).capturedDevice();
            return;
        }
        var entry = entries.get(id);
        if (entry == null || entry.device() != device || (entry.current() != null && !entry.current().getAsBoolean())) {
            var descriptors = new ArrayList<DeviceInput>();
            var branches = new ArrayList<Branch>();
            var ports = new HashMap<InWorldNode,PortId>();
            var waveforms = new ArrayList<WaveformChannel>();
            var owners = new HashMap<UUID,SimulatedDevice>();
            var local = new NativeCaptureContext(target.infrastructure(), target.panels(), target.alternators(),
                    owners, target.damageAssemblies(), target.protectiveFuses(), target.captureTime(), descriptors,
                    branches, waveforms, ports, target.identities());
            new NativeDeviceCapture(local).capture(device, id);
            CircuitMetrics.of(target.infrastructure().level).capturedDevice();
            entry = new Entry(device, List.copyOf(descriptors), List.copyOf(branches), Map.copyOf(ports),
                    Set.copyOf(owners.keySet()), List.copyOf(waveforms), NativeDeviceCapture.watchSettings(device));
            entries.put(id,entry);
        }
        target.descriptors().addAll(entry.devices());
        target.branches().addAll(entry.branches());
        target.waveforms().addAll(entry.waveforms());
        target.ports().putAll(entry.ports());
        for (var branch : entry.owners()) target.devicesByBranch().put(branch,device);
    }
}
