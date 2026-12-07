package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.CeeDeviceIdentity;
import com.electromagnetism.integration.cee.device.NativeCaptureContext;
import com.electromagnetism.integration.cee.device.NativeDeviceCapture;

import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.InWorldNode;
import java.util.*;
import java.util.function.BooleanSupplier;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Reuse independently captured device models when another device needs a new world input. */
final class DeviceCircuitIndex {
    private record Entry(SimulatedDevice device, List<DeviceInput> devices, List<Branch> branches,
                         Map<InWorldNode,PortId> ports, Set<UUID> owners, List<WaveformChannel> waveforms, BooleanSupplier current) {}
    private final Map<DeviceId,Entry> entries = new HashMap<>();

    private record FixedInputs(List<DeviceInput> devices,List<Branch> branches,List<WaveformChannel> waveforms,
                               Map<InWorldNode,PortId> ports,Map<UUID,SimulatedDevice> owners,Set<DeviceId> identities,
                               List<BooleanSupplier> settings) {}
    private FixedInputs fixed;

    boolean appendFixed(WorldDeviceIndex index, NativeCaptureContext target) {
        if (fixed == null || fixed.settings().stream().anyMatch(current -> !current.getAsBoolean())) {
            var devices = new ArrayList<DeviceInput>();
            var branches = new ArrayList<Branch>();
            var waves = new ArrayList<WaveformChannel>();
            var ports = new HashMap<InWorldNode,PortId>();
            var owners = new HashMap<UUID,SimulatedDevice>();
            var ids = new HashSet<DeviceId>();
            var settings = new ArrayList<BooleanSupplier>();
            var local = new NativeCaptureContext(target.infrastructure(),target.panels(),target.alternators(),owners,
                    target.damageAssemblies(),target.protectiveFuses(),target.captureTime(),devices,branches,waves,ports,ids);
            var capture = new NativeDeviceCapture(local);
            fixed = null;
            try {
                for (var device : index.fixed()) {
                    if (!(device instanceof CeeDeviceIdentity identity) || !identity.electromagnetism$identityProblem().isEmpty()
                            || !ids.add(identity.electromagnetism$nativeIdentity())) return false;
                    var id = identity.electromagnetism$nativeIdentity();
                    capture(capture,local,device,id);
                    var current = entries.get(id).current();
                    if (current!=null) settings.add(current);
                }
            } catch (IllegalArgumentException | IllegalStateException invalid) {
                // The per-device capture path attaches diagnostics to the individual owner.
                return false;
            }
            fixed = new FixedInputs(List.copyOf(devices),List.copyOf(branches),List.copyOf(waves),
                    Map.copyOf(ports),Map.copyOf(owners),Set.copyOf(ids),List.copyOf(settings));
        }
        target.descriptors().addAll(fixed.devices());
        target.branches().addAll(fixed.branches());
        target.waveforms().addAll(fixed.waveforms());
        target.ports().putAll(fixed.ports());
        target.devicesByBranch().putAll(fixed.owners());
        target.identities().addAll(fixed.identities());
        return true;
    }

    void invalidate(CircuitChanges.Changes changes) {
        if (changes.all || !changes.devices.isEmpty() || !changes.settings.isEmpty()) fixed=null;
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
