package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.CeeDeviceIdentity;
import com.electromagnetism.integration.cee.device.NativeCaptureContext;
import com.electromagnetism.integration.cee.device.NativeDeviceCapture;

import com.electromagnetism.content.electrical.switching.ReversingSwitchDevice;
import com.electromagnetism.content.instruments.SignalGeneratorDevice;
import com.electromagnetism.simulation.SimulationCoordinator;
import com.george_vi.electroenergetics.content.pole.ConcretePoleDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.current_transformer.CurrentTransformerDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.transformer.TransformerCoreDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.transformer.TransformerDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.voltage_regulator.VoltageRegulatorDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.InWorldNode;
import java.util.*;
import net.minecraft.nbt.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** The accepted frame supplies model values. This index identifies the adapter that emitted each branch. */
final class RetainedDeviceCircuits {
    private record Part(DeviceInput input, List<Branch> branches, List<Integer> pins,
                        List<WaveformChannel> waveforms, Set<UUID> outputs, List<DeviceId> assembly) {}
    private final Map<DeviceId,Part> parts = new HashMap<>();

    static boolean retains(SimulatedDevice device) {
        return device instanceof SignalGeneratorDevice
                || device instanceof ReversingSwitchDevice
                || device instanceof CurrentTransformerDevice
                || device instanceof TransformerCoreDevice
                || device instanceof TransformerDevice
                || device instanceof VoltageRegulatorDevice
                || device instanceof ConcretePoleDevice;
    }

    void capture(NativeCaptureContext target, SimulatedDevice device, DeviceId id) {
        var branches = new ArrayList<Branch>();
        var devices = new ArrayList<DeviceInput>();
        var waveforms = new ArrayList<WaveformChannel>();
        var ports = new HashMap<InWorldNode,PortId>();
        var outputs = new HashMap<UUID,SimulatedDevice>();
        var groups = new IdentityHashMap<SimulatedDevice,List<SimulatedDevice>>();
        var local = new NativeCaptureContext(target.infrastructure(),target.panels(),target.alternators(),outputs,
                groups,target.protectiveFuses(),target.captureTime(),devices,branches,waveforms,ports,target.identities());
        new NativeDeviceCapture(local).capture(device,id);
        var assembly = groups.getOrDefault(device,List.of()).stream()
                .map(d -> ((CeeDeviceIdentity)d).electromagnetism$nativeIdentity()).toList();
        parts.put(id,new Part(devices.getFirst(),List.copyOf(branches),ports.keySet().stream().map(InWorldNode::id).sorted().toList(),
                List.copyOf(waveforms),Set.copyOf(outputs.keySet()),assembly));
        target.descriptors().addAll(devices);
        target.branches().addAll(branches);
        target.waveforms().addAll(waveforms);
        target.ports().putAll(ports);
        target.devicesByBranch().putAll(outputs);
        target.damageAssemblies().putAll(groups);
    }

    boolean restoreInto(NativeCaptureContext target, SimulatedDevice device,DeviceId id,
                        Map<DeviceId,SimulatedDevice> owners) {
        var part = parts.get(id);
        if (part == null || !owners.keySet().containsAll(part.assembly())) return false;
        for (var branch : part.branches()) {
            if (!owners.containsKey(branch.positive().device()) || !owners.containsKey(branch.negative().device())
                    || branch.additionalPorts().stream().anyMatch(port -> !owners.containsKey(port.device()))) return false;
        }
        target.descriptors().add(part.input());
        target.branches().addAll(part.branches());
        target.waveforms().addAll(part.waveforms());
        for (int pin : part.pins()) target.ports().put(new InWorldNode(pin,device.pos),new PortId(id,pin));
        for (var output : part.outputs()) target.devicesByBranch().put(output,device);
        if (!part.assembly().isEmpty()) target.damageAssemblies().put(device,part.assembly().stream().map(owners::get).toList());
        return true;
    }

    void retain(Set<DeviceId> present) { parts.keySet().retainAll(present); }

    ListTag save() {
        var records = new ListTag();
        parts.forEach((id, part) -> {
            var tag = new CompoundTag();
            tag.putUUID("Owner",id.instance());
            tag.putLong("Generation",id.generation());
            tag.putIntArray("Pins",part.pins());
            var branches = new ListTag();
            part.branches().forEach(b -> branches.add(NbtUtils.createUUID(b.id())));
            tag.put("Branches",branches);
            records.add(tag);
        });
        return records;
    }

    void restore(ListTag records, SimulationCoordinator.Frame frame) {
        if (frame == null) return;
        var devices = new HashMap<DeviceId,DeviceInput>();
        frame.devices().forEach(d -> devices.put(d.id(),d));
        var branches = new HashMap<UUID,Branch>();
        frame.branches().forEach(b -> branches.put(b.id(),b));
        for (var value : records) {
            var tag = (CompoundTag)value;
            NativeWorldPersistence.requireFields(tag, Tag.TAG_LONG, "Generation");
            NativeWorldPersistence.requireFields(tag, Tag.TAG_INT_ARRAY, "Pins");
            if (!(tag.get("Branches") instanceof ListTag saved) || (!saved.isEmpty() && saved.getElementType() != Tag.TAG_INT_ARRAY))
                throw new IllegalArgumentException("Invalid saved device circuit branches");
            var id = new DeviceId(tag.getUUID("Owner"),tag.getLong("Generation"));
            var input = devices.get(id);
            if (input == null) continue;
            var members = new ArrayList<Branch>();
            for (var branch : saved) members.add(branches.get(NbtUtils.loadUUID(branch)));
            if (members.contains(null)) continue;
            var pins = Arrays.stream(tag.getIntArray("Pins")).boxed().toList();
            if (pins.stream().anyMatch(pin -> !input.ports().contains(new PortId(id,pin)))) continue;
            var outputs = new HashSet<UUID>();
            frame.recipients().branches().forEach((branch,owner) -> { if (owner.equals(id)) outputs.add(branch); });
            // No retained device emits scope channels. Live meters are bound separately each tick.
            parts.put(id,new Part(input,List.copyOf(members),pins,List.of(),Set.copyOf(outputs),
                    frame.recipients().damageGroups().getOrDefault(id,List.of())));
        }
    }
}
