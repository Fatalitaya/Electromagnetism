package com.electromagnetism.integration.cee.moving;

import com.electromagnetism.ElectromagnetismMod;
import com.electromagnetism.integration.cee.world.CircuitChanges;
import com.electromagnetism.simulation.SimulationProtocol.*;
import com.george_vi.electroenergetics.content.cut_off_switch.MomentarySwitchBlock;
import com.george_vi.electroenergetics.foundation.nodes.InWorldNode;
import com.george_vi.electroenergetics.foundation.nodes.InWorldNodeConnection;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import com.simibubi.create.content.contraptions.AbstractContraptionEntity;
import com.simibubi.create.content.contraptions.Contraption;
import com.simibubi.create.content.contraptions.StructureTransform;
import net.minecraft.core.BlockPos;
import net.minecraft.nbt.*;
import net.minecraft.server.level.ServerPlayer;
import net.neoforged.neoforge.network.PacketDistributor;
import net.minecraft.server.level.ServerLevel;
import net.minecraft.world.entity.player.Player;
import net.minecraft.world.level.levelgen.structure.templatesystem.StructureTemplate.StructureBlockInfo;
import net.minecraft.world.phys.Vec3;
import java.util.*;

/** A contraption owns local terminals. Only its collectors and wheels can touch world conductors. */
public final class MovingCircuit {
    private final Map<BlockPos, MovingDevice> devices = new HashMap<>();
    private final List<MovingWire> wires = new ArrayList<>();
    private final Map<BlockPos, Long> release = new HashMap<>();
    private final Map<UUID, BlockPos> owners = new HashMap<>();

    public static MovingCircuit of(Contraption body) {
        return ((CircuitCarrier) body).electromagnetism$circuit();
    }

    public record MotorSample(double endSeconds, double rmsAmps, double torqueNewtonMetres, double rpm) {}

    public List<MotorSample> motors() {
        return devices.values().stream().filter(MovingDevice::motor).map(device -> {
            var sample = device.reading();
            return sample == null ? new MotorSample(Double.NaN, Double.NaN, Double.NaN, Double.NaN)
                    : new MotorSample(sample.windowEnd(), sample.rmsCurrent(), device.torque(), device.rpm());
        }).toList();
    }

    public List<MovingWire> wires() { return Collections.unmodifiableList(wires); }
    public boolean empty() { return devices.isEmpty() && release.isEmpty(); }

    public void assemble(ServerLevel level, Contraption body, BlockPos origin) {
        if (!devices.isEmpty() || !wires.isEmpty()) return;
        var sd = InfrastructureSavedData.load(level);
        var candidates = new HashSet<InWorldNodeConnection>();
        MovingInteraction.restore(body);
        for (var local : body.getBlocks().keySet()) {
            var world = origin.offset(local);
            var device = sd.deviceSD.getDevice(world);
            if (device == null || !level.getBlockState(world).is(body.getBlocks().get(local).state().getBlock())) continue;
            try {
                devices.put(local, MovingDevice.capture(sd, device));
            } catch (IllegalArgumentException | IllegalStateException unsupported) {
                ElectromagnetismMod.LOGGER.warn("Cannot capture moving device at {}", world, unsupported);
            }
            for (var node : sd.getNodesAt(world)) candidates.addAll(sd.getConnections(node));
        }
        var offset = Vec3.atLowerCornerOf(origin);
        var internal = new LinkedHashMap<InWorldNodeConnection, MovingWire>();
        for (var entry : sd.wireSimulationState.getAllConnections()) {
            var connection = entry.getKey();
            var geometry = entry.getValue();
            if (!candidates.contains(connection) || geometry.isCatenary) continue;
            var a = connection.node1();
            var b = connection.node2();
            var first = a.sourcePos().subtract(origin);
            var second = b.sourcePos().subtract(origin);
            if (!devices.containsKey(first) || !devices.containsKey(second)) continue;
            internal.put(connection, new MovingWire(new InWorldNode(a.id(), first), new InWorldNode(b.id(), second),
                    geometry.pos1.subtract(offset), geometry.pos2.subtract(offset), geometry.wireData));
        }
        internal.forEach((connection, wire) -> {
            if (sd.removeConnectionNoDrops(connection) != null) wires.add(wire);
        });
        if (!devices.isEmpty() || !wires.isEmpty()) CircuitChanges.invalidate(level);
    }

    public void place(ServerLevel level, Contraption body, StructureTransform transform) {
        if (devices.isEmpty() && wires.isEmpty()) return;
        var sd = InfrastructureSavedData.load(level);
        var placed = new HashSet<BlockPos>();
        devices.forEach((local, device) -> {
            var pos = transform.apply(local);
            var info = body.getBlocks().get(local);
            if (info == null || !level.getBlockState(pos).is(info.state().getBlock())) return;
            if (info.state().getBlock() instanceof com.george_vi.electroenergetics.foundation.device.ElectricalDeviceBlock<?> block)
                block.ensureNodesExist(level, pos, level.getBlockState(pos));
            var target = sd.deviceSD.getDevice(pos);
            // Never overwrite a pre-existing block when Create could not place the travelling part.
            if (target == null || !sd.deviceSD.devicesToInitialize.remove(target)) return;
            target.initialize();
            if (device.damaged()) {
                level.destroyBlock(pos, false);
            } else if (device.restore(target, level.getBlockState(pos))) {
                placed.add(local);
            }
        });
        for (var wire : wires) {
            if (!placed.contains(wire.first().sourcePos()) || !placed.contains(wire.second().sourcePos())) continue;
            var a = new InWorldNode(wire.first().id(), transform.apply(wire.first().sourcePos()));
            var b = new InWorldNode(wire.second().id(), transform.apply(wire.second().sourcePos()));
            if (sd.hasNode(a) && sd.hasNode(b)) sd.connect(a, b, wire.wire());
        }
        release.clear();
        devices.clear();
        wires.clear();
        owners.clear();
        sd.deviceSD.setDirty();
        sd.setDirty();
        CircuitChanges.invalidate(level);
    }

    public void write(CompoundTag parent, boolean spawn) {
        if (empty() && wires.isEmpty()) return;
        var tag = new CompoundTag();
        var connections = new ListTag();
        for (var wire : wires) connections.add(wire.save());
        tag.put("Wires", connections);
        if (!spawn) {
            var parts = new ListTag();
            devices.forEach((pos, device) -> {
                var part = device.save();
                part.putLong("Pos", pos.asLong());
                parts.add(part);
            });
            tag.put("Devices", parts);
            var held = new CompoundTag();
            release.forEach((pos, tick) -> held.putLong(Long.toString(pos.asLong()), tick));
            tag.put("Held", held);
        }
        parent.put("ElectromagnetismCircuit", tag);
    }

    public void read(CompoundTag parent, boolean client) {
        var tag = parent.getCompound("ElectromagnetismCircuit");
        wires.clear();
        devices.clear();
        owners.clear();
        clientGauges.clear();
        release.clear();
        for (var value : tag.getList("Wires", Tag.TAG_COMPOUND)) wires.add(MovingWire.load((CompoundTag) value));
        if (client) return;
        for (var value : tag.getList("Devices", Tag.TAG_COMPOUND)) {
            var part = (CompoundTag) value;
            devices.put(BlockPos.of(part.getLong("Pos")), MovingDevice.read(part));
        }
        var held = tag.getCompound("Held");
        for (var key : held.getAllKeys()) release.put(BlockPos.of(Long.parseLong(key)), held.getLong(key));
    }

    void hold(BlockPos pos, long until) { release.put(pos, until); }

    public void tick(AbstractContraptionEntity entity) {
        for (var part : devices.values()) part.tick(entity.level().getGameTime());
        if (release.isEmpty()) return;
        release.entrySet().removeIf(entry -> {
            if (entry.getValue() > entity.level().getGameTime()) return false;
            var pos = entry.getKey();
            var info = entity.getContraption().getBlocks().get(pos);
            if (info != null && info.state().getBlock() instanceof MomentarySwitchBlock) {
                entity.setBlock(pos, new StructureBlockInfo(pos,
                        info.state().setValue(MomentarySwitchBlock.CLOSED, false), info.nbt()));
                CircuitChanges.invalidate(entity.level());
            }
            return true;
        });
    }

    private final Map<BlockPos, MovingControls.Gauge> clientGauges = new HashMap<>();

    void updateGauge(MovingControls.Gauge gauge) {
        clientGauges.put(gauge.pos(), gauge);
    }

    public double gauge(BlockPos pos, boolean voltage) {
        var gauge = clientGauges.get(pos);
        if (gauge != null) return voltage ? gauge.volts() : gauge.amps();
        var device = devices.get(pos);
        if (device == null || device.reading() == null) return Double.NaN;
        return voltage ? device.reading().rmsVoltage() : device.reading().rmsCurrent();
    }

    boolean inspect(Player player, AbstractContraptionEntity entity, BlockPos pos) {
        if (player.level().isClientSide) return true;
        var part = devices.get(pos);
        if (part == null || part.damaged() || !(player instanceof ServerPlayer server)) return false;
        sendView(server, entity, pos, part, true);
        return true;
    }

    void control(ServerPlayer player, AbstractContraptionEntity entity, MovingControls.Action request) {
        var part = devices.get(request.pos());
        var info = entity.getContraption().getBlocks().get(request.pos());
        if (part == null || part.damaged() || info == null || !part.id().instance().equals(request.owner())) return;
        if (request.action() != -1) {
            if (!player.mayBuild() || !part.adjust(request.action(), info.nbt(), player.getUUID(), entity.level().getGameTime())) return;
            CircuitChanges.invalidate(entity.level());
        }
        sendView(player, entity, request.pos(), part, false);
    }

    private static void sendView(ServerPlayer player, AbstractContraptionEntity entity, BlockPos pos,
                                 MovingDevice part, boolean open) {
        var r = part.reading();
        String reading = r == null ? "—" : String.format(Locale.ROOT, "%.3f V   %.3f A",
                r.rmsVoltage(), r.rmsCurrent());
        if (part.rpm() != 0) reading += String.format(Locale.ROOT, "   %.1f RPM", part.rpm());
        else if (r != null && part.control().isEmpty())
            reading += String.format(Locale.ROOT, "   %.3f W", r.activePower());
        PacketDistributor.sendToPlayer(player, new MovingControls.View(entity.getId(), pos, part.id().instance(),
                part.control(), part.description(), reading, open));
    }

    public PortId port(InWorldNode node) {
        var part = devices.get(node.sourcePos());
        return part == null ? null : part.pin(node.id());
    }

    public void capture(Contraption body, List<DeviceInput> inputs, List<Branch> branches,
                        Set<DeviceId> identities, List<WaveformChannel> channels, Map<DeviceId, List<String>> blockers) {
        owners.clear();
        var bound = new HashSet<BlockPos>();
        var localPorts = new HashSet<PortId>();
        devices.forEach((pos, part) -> {
            var info = body.getBlocks().get(pos);
            if (info == null || part.damaged() || part.inputs().stream().anyMatch(input -> identities.contains(input.id()))) return;
            for (var input : part.inputs()) {
                identities.add(input.id());
                inputs.add(input);
                localPorts.addAll(input.ports());
            }
            bound.add(pos);
        });
        // A multi-block may have been split at assembly. Do not keep world references to a missing half.
        for (var pos : bound) {
            var part = devices.get(pos);
            var info = body.getBlocks().get(pos);
            for (var channel : part.channels())
                if (localPorts.contains(channel.positive()) && localPorts.contains(channel.negative())) channels.add(channel);
            int start = branches.size();
            try {
                part.emit(info.state(), branches);
            } catch (IllegalArgumentException invalid) {
                branches.subList(start, branches.size()).clear();
                blockers.put(part.id(), List.of("Invalid moving device at " + pos + ": " + invalid.getMessage()));
                continue;
            }
            branches.subList(start, branches.size()).removeIf(branch -> !localPorts.contains(branch.positive())
                    || !localPorts.contains(branch.negative()) || !localPorts.containsAll(branch.additionalPorts()));
            for (int i = start; i < branches.size(); i++) owners.put(branches.get(i).id(), pos);
        }
        for (var wire : wires) {
            if (!bound.contains(wire.first().sourcePos()) || !bound.contains(wire.second().sourcePos())) continue;
            int start = branches.size();
            wire.capture(this::port, branches);
            for (int i = start; i < branches.size(); i++) owners.put(branches.get(i).id(), wire.first().sourcePos());
        }
    }

    public boolean owns(UUID branch) { return owners.containsKey(branch); }

    void remove(MovingControls.Removed change) {
        if (change.device()) {
            clientGauges.remove(change.pos());
            wires.removeIf(wire -> wire.first().sourcePos().equals(change.pos())
                    || wire.second().sourcePos().equals(change.pos()));
        } else wires.removeIf(wire -> wire.owns(change.branch()));
    }

    public boolean deliver(AbstractContraptionEntity entity, ProtectionEvent event) {
        var branch = event.branch();
        var pos = owners.get(branch);
        if (pos == null || !entity.isAlive()) return false;
        if (entity.getContraption() == null || of(entity.getContraption()) != this) return false;
        if (event.action() != EventAction.DAMAGE) return devices.get(pos).relay(event.action());
        boolean wire = wires.stream().anyMatch(candidate -> candidate.owns(branch));
        if (wire || devices.get(pos).damage(branch)) {
            var change = new MovingControls.Removed(entity.getId(), pos, branch, !wire);
            remove(change);
            PacketDistributor.sendToPlayersTrackingEntity(entity, change);
        }
        CircuitChanges.invalidate(entity.level());
        return true;
    }

    public void accept(AbstractContraptionEntity entity, Map<UUID, Reading> readings, Accepted accepted) {
        for (var device : devices.values())
            device.accept(readings, accepted.revision().session(), accepted.start(), accepted.end());
        devices.forEach((pos, device) -> {
            var sample = device.reading();
            if (sample == null || !readings.containsKey(sample.branch())) return;
            var info = entity.getContraption().getBlocks().get(pos);
            if (info != null && info.state().getBlock() instanceof com.george_vi.electroenergetics.content.bulb.BulbBlock) {
                var light = com.george_vi.electroenergetics.content.bulb.BulbBlock.LIGHT;
                int value = (int) Math.round(Math.clamp(com.electromagnetism.integration.cee.display.NativeBulbDisplay.brightness(sample), 0, 1) * 15);
                if (info.state().getValue(light) != value)
                    entity.setBlock(pos, new StructureBlockInfo(pos, info.state().setValue(light, value), info.nbt()));
            }
            if (device.gauge() && entity.level().getGameTime() % 4 == 0)
                PacketDistributor.sendToPlayersTrackingEntity(entity, new MovingControls.Gauge(entity.getId(),
                        pos, gauge(pos, true), gauge(pos, false)));
        });
    }

    public void invalidate(AbstractContraptionEntity entity, Set<DeviceId> ids) {
        devices.forEach((pos, device) -> {
            if (!ids.contains(device.id())) return;
            device.invalidate();
            if (device.gauge() && entity.isAlive())
                PacketDistributor.sendToPlayersTrackingEntity(entity,
                        new MovingControls.Gauge(entity.getId(), pos, Double.NaN, Double.NaN));
        });
    }
}
