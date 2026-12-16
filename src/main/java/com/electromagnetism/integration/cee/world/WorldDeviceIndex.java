package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.CeeDeviceIdentity;
import com.electromagnetism.integration.cee.device.NativeDeviceCapture;
import com.electromagnetism.integration.cee.device.NativeAlternators;
import com.electromagnetism.content.electromechanics.excitation.ExcitationStatorDevice;
import com.electromagnetism.integration.cee.train.NativeRunningRails;

// import com.electromagnetism.content.instruments.MicrophoneDevice;
import com.electromagnetism.content.lighting.factory.FactoryLightDevice;
import com.electromagnetism.registry.ModDeviceTypes;
import com.electromagnetism.simulation.SimulationProtocol;
import com.george_vi.electroenergetics.content.converter.ConverterDevice;
import com.george_vi.electroenergetics.content.cut_off_switch.MomentarySwitchDevice;
import com.george_vi.electroenergetics.content.electric_pump.ElectricPumpDevice;
import com.george_vi.electroenergetics.content.electrical_panel.ElectricalPanelDevice;
import com.george_vi.electroenergetics.content.railway_electrification.pantograph.PantographDevice;
import com.george_vi.electroenergetics.content.railway_electrification.third_rail.RailContactShoeDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.hv_switch.HVSwitchDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.base.TemporaryDevice;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import java.util.*;
import net.minecraft.core.BlockPos;
import net.minecraft.world.level.ChunkPos;

final class WorldDeviceIndex {
    private final Map<BlockPos,SimulatedDevice> byPosition = new LinkedHashMap<>();
    private List<SimulatedDevice> registered, commands = List.of(), /*microphones = List.of(),*/ exchanges = List.of();
    private final Map<Long,Set<BlockPos>> byChunk = new HashMap<>();
    private final Map<BlockPos,SimulatedDevice> loadedByPosition = new LinkedHashMap<>();
    private List<SimulatedDevice> brushes = List.of(), fields = List.of();
    private List<SimulatedDevice> collectors = List.of(), lights = List.of();
    private final Map<SimulationProtocol.DeviceId,SimulatedDevice> owners = new HashMap<>();
    private final Set<SimulationProtocol.DeviceId> ambiguous = new HashSet<>();
    private final Set<BlockPos> kineticPositions = new LinkedHashSet<>();
    private List<SimulatedDevice> fixed = List.of(), sampled = List.of();
    private List<SimulatedDevice> railDevices = List.of();
    private boolean autonomous;

    void synchronize(InfrastructureSavedData sd, CircuitChanges.Changes changes) {
        if (registered == null || (changes != null && changes.all)) {
            byPosition.clear();
            byChunk.clear();
            loadedByPosition.clear();
            kineticPositions.clear();
            for (var device : sd.deviceSD.getDevices()) update(sd,device.pos,device);
        } else if (changes != null && (!changes.devices.isEmpty() || !changes.chunks.isEmpty())) {
            var positions = new HashSet<>(changes.devices);
            for (long chunk : changes.chunks) positions.addAll(byChunk.getOrDefault(chunk,Set.of()));
            for (var pos : positions) update(sd,pos,sd.deviceSD.getDevice(pos));
        } else return;
        CircuitChanges.watchDevices(sd.level,byPosition.keySet());
        registered = List.copyOf(byPosition.values());
        // Registration can precede chunk availability on reload. Plan assemblies
        // from the same registered owners as capture, checking live chunks there.
        brushes = registered.stream().filter(NativeAlternators::isBrushDevice).toList();
        fields = registered.stream().filter(ExcitationStatorDevice.class::isInstance).toList();
        owners.clear();
        ambiguous.clear();
        for (var device : registered) if (device instanceof CeeDeviceIdentity identity) {
            var id = identity.electromagnetism$nativeIdentity();
            if (owners.putIfAbsent(id,device)!=null) ambiguous.add(id);
        }
        railDevices = registered.stream().filter(NativeRunningRails::usesTrack).toList();
        lights = registered.stream().filter(d -> d instanceof FactoryLightDevice).toList();
        collectors = loadedByPosition.values().stream().filter(d -> d instanceof PantographDevice
                || d instanceof RailContactShoeDevice).toList();
        fixed = registered.stream().filter(NativeDeviceCapture::canCacheModel).toList();
        sampled = registered.stream().filter(d -> !NativeDeviceCapture.canCacheModel(d)).toList();
        autonomous = byPosition.values().stream().allMatch(device -> NativeDeviceCapture.canCacheModel(device)
                || device instanceof com.george_vi.electroenergetics.content.ground_rod.GroundRodDevice
                || device instanceof com.electromagnetism.content.instruments.SignalGeneratorDevice);
        commands = registered.stream().filter(d ->
                d instanceof HVSwitchDevice
                || d instanceof ElectricalPanelDevice
                || d instanceof TemporaryDevice
                || d instanceof MomentarySwitchDevice).toList();
        // microphones = registered.stream().filter(d -> d instanceof MicrophoneDevice).toList();
        exchanges = registered.stream().filter(d ->
                d instanceof ElectricPumpDevice
                || d instanceof ConverterDevice).toList();
    }

    private void update(InfrastructureSavedData sd, BlockPos pos, SimulatedDevice device) {
        long chunk = ChunkPos.asLong(pos);
        if (device != null && (device.type == ModDeviceTypes.RAIL_TERMINAL.get()
                || device.type == ModDeviceTypes.BOGEY_TERMINAL.get())
                && sd.getNodesAt(pos).isEmpty()) device = null;
        kineticPositions.remove(pos);
        if (device == null) {
            byPosition.remove(pos);
            loadedByPosition.remove(pos);
            var positions = byChunk.get(chunk);
            if (positions != null && positions.remove(pos) && positions.isEmpty()) byChunk.remove(chunk);
        } else {
            byPosition.put(pos,device);
            byChunk.computeIfAbsent(chunk,k -> new HashSet<>()).add(pos);
            if (sd.level.isLoaded(pos)) {
                loadedByPosition.put(pos,device);
                if (sd.level.getBlockEntity(pos) instanceof com.simibubi.create.content.kinetics.base.KineticBlockEntity)
                    kineticPositions.add(pos);
            }
            else loadedByPosition.remove(pos);
        }
    }

    SimulatedDevice owner(SimulationProtocol.DeviceId id) {
        if (ambiguous.contains(id)) throw new IllegalStateException("Ambiguous electrical device " + id);
        return owners.get(id);
    }
    List<SimulatedDevice> registered() { return registered; }
    List<SimulatedDevice> fixed() { return fixed; }
    List<SimulatedDevice> sampled() { return sampled; }
    Map<SimulationProtocol.DeviceId,SimulatedDevice> owners() { return Collections.unmodifiableMap(owners); }
    List<SimulatedDevice> brushes() { return brushes; }
    List<SimulatedDevice> fields() { return fields; }
    Set<Long> chunks() { return Collections.unmodifiableSet(byChunk.keySet()); }
    List<SimulatedDevice> lights() { return lights; }
    List<SimulatedDevice> railDevices() { return railDevices; }
    List<SimulatedDevice> collectors() { return collectors; }
    List<SimulatedDevice> commands() { return commands; }
    // List<SimulatedDevice> microphones() { return microphones; }
    List<SimulatedDevice> exchanges() { return exchanges; }
    Map<SimulationProtocol.DeviceId,Long> mechanicalNetworks(InfrastructureSavedData sd) {
        var networks=new HashMap<SimulationProtocol.DeviceId,Long>();
        for (var pos : kineticPositions) {
            if (sd.level.isLoaded(pos) && sd.level.getBlockEntity(pos) instanceof com.simibubi.create.content.kinetics.base.KineticBlockEntity kinetic
                    && kinetic.hasNetwork() && byPosition.get(pos) instanceof CeeDeviceIdentity identity)
                networks.put(identity.electromagnetism$nativeIdentity(),kinetic.getOrCreateNetwork().id);
        }
        return networks;
    }

    boolean autonomous() { return autonomous && kineticPositions.isEmpty(); }
}
