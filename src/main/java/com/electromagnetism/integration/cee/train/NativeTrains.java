package com.electromagnetism.integration.cee.train;

import com.electromagnetism.integration.cee.moving.MovingCircuit;
import com.electromagnetism.integration.cee.wire.NativeConductors;
import com.electromagnetism.simulation.SimulationProtocol.*;
import com.george_vi.electroenergetics.content.railway_electrification.pantograph.*;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.*;
import com.george_vi.electroenergetics.mixin_interfaces.IPantographList;
import com.george_vi.electroenergetics.simulation.infrastructure.*;
import com.simibubi.create.content.contraptions.AbstractContraptionEntity;
import com.simibubi.create.content.trains.entity.CarriageContraption;
import com.simibubi.create.content.trains.entity.CarriageContraptionEntity;
import net.minecraft.core.BlockPos;
import net.minecraft.server.level.ServerLevel;
import net.minecraft.world.phys.Vec3;
import net.neoforged.neoforge.event.entity.*;
import java.nio.charset.StandardCharsets;
import java.util.*;

/** Moving circuits join the world at physical contacts. Create alone drives ordinary trains. */
public final class NativeTrains {
    private static final Set<AbstractContraptionEntity> TRACKED =
            Collections.newSetFromMap(new WeakHashMap<>());
    private final NativeRunningRails.Cache railCache = new NativeRunningRails.Cache();
    private record Contact(InWorldNodeConnection wire, WireSimulationState.WireCutHandle handle,
                           AttachedNode node, float fraction, PortId terminal) {}
    private final Map<UUID, Contact> contacts = new HashMap<>();
    private final Map<AbstractContraptionEntity, MovingCircuit> active = new LinkedHashMap<>();

    public static void join(EntityJoinLevelEvent event) {
        if (event.getLevel() instanceof ServerLevel && event.getEntity() instanceof AbstractContraptionEntity entity)
            TRACKED.add(entity);
    }

    public static void leave(EntityLeaveLevelEvent event) {
        if (event.getLevel() instanceof ServerLevel && event.getEntity() instanceof AbstractContraptionEntity entity)
            TRACKED.remove(entity);
    }

    private static boolean participating(InfrastructureSavedData sd, AbstractContraptionEntity entity) {
        return entity.level() == sd.level && entity.isAlive() && entity.getContraption() != null
                && !MovingCircuit.of(entity.getContraption()).empty();
    }

    public boolean requiresCapture(InfrastructureSavedData sd) {
        return !contacts.isEmpty() || !active.isEmpty() || TRACKED.stream().anyMatch(e -> participating(sd, e));
    }

    public Map<Node, UUID> prepare(InfrastructureSavedData sd) {
        active.clear();
        var used = new HashSet<UUID>();
        TRACKED.stream().filter(e -> participating(sd, e)).sorted(Comparator.comparing(AbstractContraptionEntity::getUUID))
                .forEach(entity -> {
                    var body = entity.getContraption();
                    var circuit = MovingCircuit.of(body);
                    active.put(entity, circuit);
                    circuit.tick(entity);
                    body.getBlocks().forEach((pos, info) -> {
                        if (!(info.state().getBlock() instanceof IPantographBlock collector)) return;
                        var terminal = circuit.port(new InWorldNode(0, pos));
                        if (terminal == null) return;
                        if (entity instanceof CarriageContraptionEntity car && car.getCarriage() != null) {
                            var entries = ((IPantographList) car.getCarriage()).electroEnergetics$getPantographList();
                            if (entries.stream().anyMatch(e -> e.originalPos.equals(pos) && !e.active)) return;
                        }
                        var facing = info.state().getValue(PantographBlock.FACING);
                        var axis = collector.isSidewaysPantograph() ? facing.getClockWise() : facing;
                        var type = collector.getPantographType(info.state());
                        var local = Vec3.atCenterOf(pos).add(0, type.reach / 2 + type.topOffset, 0)
                                .add(Vec3.atLowerCornerOf(axis.getNormal()).scale(-type.backOffset));
                        var center = entity.toGlobalVector(local, 1);
                        if (!sd.level.isLoaded(BlockPos.containing(center))) return;
                        InWorldNodeConnection selected = null;
                        float fraction = 0;
                        double best = Double.POSITIVE_INFINITY;
                        for (var wire : sd.wireSimulationState.getAllConnections()) {
                            var geometry = wire.getValue();
                            if (geometry.wireData.wireType().isDecorative()) continue;
                            var delta = geometry.pos2.subtract(geometry.pos1);
                            if (delta.lengthSqr() <= 0) continue;
                            double t = Math.clamp(center.subtract(geometry.pos1).dot(delta) / delta.lengthSqr(), 0, 1);
                            var offset = center.subtract(geometry.pos1.add(delta.scale(t)));
                            var relative = entity.reverseRotation(offset, 1);
                            double along = relative.get(axis.getAxis());
                            double across = relative.get(axis.getClockWise().getAxis());
                            if (Math.abs(across) > type.sidewaysReach || Math.abs(relative.y) > type.reach / 2
                                    || Math.abs(along) > Math.max(0.125, (relative.y + type.reach / 2) * 0.2 + 0.125)) continue;
                            if (offset.lengthSqr() < best) {
                                best = offset.lengthSqr();
                                selected = wire.getKey();
                                fraction = (float) t;
                            }
                        }
                        if (selected != null) {
                            var id = terminal.device().instance();
                            if (used.add(id)) attach(sd, id, selected, fraction, terminal);
                        }
                    });
                });
        contacts.entrySet().removeIf(entry -> {
            if (used.contains(entry.getKey())) return false;
            var handle = entry.getValue().handle();
            if (handle.valid()) sd.wireSimulationState.invalidateHandle(handle);
            return true;
        });
        var stable = new HashMap<Node, UUID>();
        contacts.forEach((id, contact) -> stable.put(contact.node(), id));
        return stable;
    }

    private void attach(InfrastructureSavedData sd, UUID id, InWorldNodeConnection wire, float fraction, PortId port) {
        var state = sd.wireSimulationState;
        var old = contacts.get(id);
        if (old == null || !old.wire().equals(wire) || !state.cutExists(old.handle(), old.node())) {
            if (old != null && old.handle().valid()) state.invalidateHandle(old.handle());
            var handle = state.createHandle("NativeTrain/" + id);
            contacts.put(id, new Contact(wire, handle, state.createCut(handle, wire, fraction), fraction, port));
        } else if (old.fraction() != fraction) {
            state.relocateCut(old.handle(), old.node(), fraction);
            contacts.put(id, new Contact(wire, old.handle(), old.node(), fraction, port));
        }
    }

    public void capture(InfrastructureSavedData sd, NativeConductors.Capture conductors, Map<InWorldNode, PortId> ports,
                        List<DeviceInput> devices, List<Branch> branches, Set<DeviceId> identities,
                        Iterable<? extends SimulatedDevice> trackDevices, List<WaveformChannel> channels,
                        Map<DeviceId, List<String>> blockers) {
        var rails = new NativeRunningRails(sd, ports, devices, branches, identities, railCache, trackDevices);
        active.forEach((entity, circuit) -> {
            var body = entity.getContraption();
            circuit.capture(body, devices, branches, identities, channels, blockers);
            if (!(entity instanceof CarriageContraptionEntity car) || !(body instanceof CarriageContraption carriage)) return;
            var vehicle = car.getCarriage();
            if (vehicle == null || vehicle.train == null || vehicle.train.derailed || vehicle.train.graph == null) return;
            for (int n = 0; n < (vehicle.isOnTwoBogeys() ? 2 : 1); n++) {
                var pos = n == 0 ? BlockPos.ZERO : carriage.getSecondBogeyPos();
                if (n == 1 && (pos == null || pos.equals(BlockPos.ZERO) || !body.getBlocks().containsKey(pos)
                        || !(body.getBlocks().get(pos).state().getBlock() instanceof com.simibubi.create.content.trains.bogey.AbstractBogeyBlock<?>))) {
                    pos = body.getBlocks().entrySet().stream().filter(entry -> !entry.getKey().equals(BlockPos.ZERO)
                            && entry.getValue().state().getBlock() instanceof com.simibubi.create.content.trains.bogey.AbstractBogeyBlock<?>)
                            .map(Map.Entry::getKey).findFirst().orElse(null);
                }
                if (pos == null) continue;
                var bogey = n == 0 ? vehicle.leadingBogey() : vehicle.trailingBogey();
                if (bogey == null) continue;
                for (int i = 0; i < 3; i++) {
                    var terminal = circuit.port(new InWorldNode(i, pos));
                    if (terminal == null) continue;
                    for (boolean front : new boolean[]{true, false}) {
                        var point = front ? bogey.leading() : bogey.trailing();
                        if (point != null && point.edge != null)
                            rails.axle(vehicle.train.graph, point.edge, point.position,
                                    "create/" + terminal.device().instance() + "/" + i + "/" + front, terminal);
                    }
                }
            }
        });
        contacts.forEach((id, contact) -> {
            var cut = conductors.taps().get(contact.node());
            if (cut == null || !identities.contains(contact.terminal().device())) return;
            var key = UUID.nameUUIDFromBytes((id + "/collector").getBytes(StandardCharsets.UTF_8));
            branches.add(new Branch(key, cut, contact.terminal(), "resistor", Map.of("resistanceOhms", 0.01)));
        });
        rails.finish();
    }

    public boolean owns(UUID branch) {
        return active.values().stream().anyMatch(c -> c.owns(branch));
    }

    public boolean deliver(ProtectionEvent event) {
        for (var entry : active.entrySet())
            if (entry.getValue().deliver(entry.getKey(), event)) return true;
        return false;
    }

    public void apply(InfrastructureSavedData sd, Map<UUID, Reading> readings, Accepted accepted) {
        active.forEach((entity, circuit) -> {
            if (participating(sd, entity) && MovingCircuit.of(entity.getContraption()) == circuit)
                circuit.accept(entity, readings, accepted);
        });
    }

    public void invalidate(Set<DeviceId> members) {
        active.forEach((entity, circuit) -> circuit.invalidate(entity, members));
    }
}
