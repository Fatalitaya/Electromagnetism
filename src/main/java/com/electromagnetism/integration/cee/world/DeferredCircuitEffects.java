package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.CeeDeviceIdentity;
import com.electromagnetism.integration.cee.device.NativePanels;
import com.electromagnetism.integration.cee.wire.CeeWireIdentity;
import com.electromagnetism.integration.cee.wire.NativeConductors;

import com.electromagnetism.integration.cee.mixin.NativeCatenaryDataAccess;
import com.electromagnetism.simulation.FaultDomainManager;
import com.electromagnetism.simulation.SimulationCoordinator;
import com.electromagnetism.simulation.SimulationFaultLog;
import com.electromagnetism.simulation.WorldRecipients;
import com.george_vi.electroenergetics.content.railway_electrification.catenary.CatenaryConnection;
import com.george_vi.electroenergetics.content.relay.RelayDevice;
import com.george_vi.electroenergetics.content.electrical_panel.ElectricalPanelDevice;
import com.george_vi.electroenergetics.foundation.nodes.*;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import java.util.*;
import net.minecraft.core.BlockPos;
import net.minecraft.nbt.*;
import net.minecraft.nbt.NbtUtils;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Electrical disconnection survives independently of the chunk containing its world recipient. */
final class DeferredCircuitEffects {
    private record EventKey(UUID session, UUID id, DeviceId member) {}
    private record PendingEffect(EventKey event, UUID branch, DeviceId owner, long position, boolean wholeDevice, ProtectionEvent effect,
                          WorldRecipients.Wire wire, Set<UUID> disconnected) {}
    private final Map<EventKey, PendingEffect> pending = new LinkedHashMap<>();

    private final Map<EventKey,EffectOutcome> completed = new HashMap<>();

    EffectOutcome settle(InfrastructureSavedData sd, UUID session, ProtectionEvent event, WorldRecipients recipients,
                         NativeWorldCapture inputs) {
        if (!contains(session,event.id()) && !stage(sd,session,event,recipients)) return null;
        boolean deferred=false, delivered=false;
        for (var member : pending.values()) {
            var key=member.event();
            if (!key.session().equals(session) || !key.id().equals(event.id())) continue;
            if (!member.effect().equals(event)) throw new IllegalStateException("Saved member effect differs from accepted event");
            var outcome=completed.get(key);
            if (outcome==null) {
                outcome=deliver(sd,member,inputs);
                if (outcome!=EffectOutcome.DEFERRED) {
                    completed.put(key,outcome);
                    projected=null;
                    sd.setDirty();
                }
            }
            deferred |= outcome==EffectOutcome.DEFERRED;
            delivered |= outcome==EffectOutcome.DELIVERED;
        }
        return deferred ? EffectOutcome.DEFERRED : delivered ? EffectOutcome.DELIVERED : EffectOutcome.RETIRED;
    }

    private boolean contains(UUID session, UUID event) {
        return pending.keySet().stream().anyMatch(key -> key.session().equals(session) && key.id().equals(event));
    }

    private boolean stage(InfrastructureSavedData sd, UUID session, ProtectionEvent event, WorldRecipients recipients) {
        var wire = recipients.wires().get(event.branch());
        if (wire != null) {
            if (loaded(sd, wire.firstPosition()) && loaded(sd, wire.secondPosition())) return false;
            var key = new EventKey(session,event.id(),null);
            var strands = new HashSet<UUID>();
            recipients.wires().forEach((id, address) -> { if (wire.equals(address)) strands.add(id); });
            pending.put(key, new PendingEffect(key, event.branch(), null, 0, false, event, wire, Set.copyOf(strands)));
        } else {
            var owner = recipients.branches().get(event.branch());
            if (owner == null) return false;
            boolean assembly = event.action()==EventAction.DAMAGE && recipients.damageGroups().containsKey(owner);
            var members = assembly ? recipients.damageGroups().get(owner) : List.of(owner);
            if (!assembly && members.stream().allMatch(id -> {
                Long pos = recipients.positions().get(id);
                return pos != null && loaded(sd,pos)
                        && !sd.deviceSD.devicesToInitialize.contains(sd.deviceSD.getDevice(BlockPos.of(pos)));
            })) return false;
            var staged = new LinkedHashMap<EventKey,PendingEffect>();
            for (var member : members) {
                Long pos = recipients.positions().get(member);
                if (pos == null) throw new IllegalStateException("Missing protection address for " + member);
                var device = sd.deviceSD.getDevice(BlockPos.of(pos));
                boolean current = device instanceof CeeDeviceIdentity id && id.electromagnetism$nativeIdentity().equals(member);
                var key = new EventKey(session,event.id(),member);
                staged.put(key,new PendingEffect(key,event.branch(),member,pos,event.action()==EventAction.DAMAGE && (assembly || current && !(device instanceof ElectricalPanelDevice) && !DeviceProtection.appliesToPart(device)),event,
                        null,event.action()==EventAction.DAMAGE ? Set.of(event.branch()) : Set.of()));
            }
            if (staged.isEmpty()) return false;
            pending.putAll(staged);
        }
        projected = null;
        sd.setDirty();
        return true;
    }

    private SimulationCoordinator.Frame source, projected;

    SimulationCoordinator.Frame electricalFrame(SimulationCoordinator.Frame frame) {
        if (pending.isEmpty()) return frame;
        if (frame == source && projected != null) return projected;
        var disconnected = new HashSet<UUID>();
        var removed = new HashSet<DeviceId>();
        var relays = new HashMap<UUID,Boolean>();
        for (var damage : pending.values()) {
            if (completed.containsKey(damage.event())) continue;
            if (damage.effect().action()!=EventAction.DAMAGE)
                relays.put(damage.branch(),damage.effect().action()==EventAction.ENERGIZE);
            disconnected.addAll(damage.disconnected());
            if (damage.owner() != null && damage.wholeDevice()) removed.add(damage.owner());
        }
        var branches = frame.branches().stream().filter(b -> !disconnected.contains(b.id())
                && !removed.contains(b.positive().device()) && !removed.contains(b.negative().device())
                && b.additionalPorts().stream().noneMatch(p -> removed.contains(p.device()))).map(b -> {
            var active=relays.get(b.id());
            if (active==null || !b.model().equals("relay")) return b;
            var parameters=new HashMap<>(b.parameters());
            parameters.put("initialActive",active ? 1.0 : 0.0);
            return new Branch(b.id(),b.positive(),b.negative(),b.model(),parameters,b.additionalPorts());
        }).toList();
        // Retain terminal identities until CEE retires the physical owner.
        source = frame;
        projected = new SimulationCoordinator.Frame(frame.devices(), branches, frame.blockers(), frame.removalDisposition(),
                frame.waveforms(), frame.recipients());
        return projected;
    }

    private static boolean loaded(InfrastructureSavedData sd, long position) {
        return sd.level.isLoaded(BlockPos.of(position));
    }

    void deliverLoaded(InfrastructureSavedData sd, FaultDomainManager domains, Set<UUID> quarantined, NativeWorldCapture inputs) {
        if (pending.isEmpty()) return;
        var awaitingCommit = domains.pendingEvents();
        for (var damage : List.copyOf(pending.values())) {
            if (quarantined.contains(damage.event().session()) ||
                    awaitingCommit.getOrDefault(damage.event().session(), Set.of()).contains(damage.event().id())) continue;
            try {
                if (!completed.containsKey(damage.event()) && deliver(sd,damage,inputs)==EffectOutcome.DEFERRED) continue;
            } catch (RuntimeException failure) {
                faults.report("Delivering deferred protection " + damage.event(),
                        new Diagnostic(Status.REJECTED,"Deferred world effect requires retry"),failure);
                continue;
            }
            projected = null;
            source = null;
            pending.remove(damage.event());
            completed.remove(damage.event());
            sd.setDirty();
        }
    }

    private final SimulationFaultLog faults = new SimulationFaultLog();

    private EffectOutcome deliver(InfrastructureSavedData sd, PendingEffect damage, NativeWorldCapture inputs) {
        var wire = damage.wire();
        if (wire != null) {
            var connection = inputs.wires().get(damage.branch());
            if (connection == null) connection = new InWorldNodeConnection(
                    new InWorldNode(wire.firstTerminal(),BlockPos.of(wire.firstPosition())),
                    new InWorldNode(wire.secondTerminal(),BlockPos.of(wire.secondPosition())));
            var a = connection.node1();
            var b = connection.node2();
            if (!sd.level.isLoaded(a.sourcePos()) || !sd.level.isLoaded(b.sourcePos())) return EffectOutcome.DEFERRED;
            var data = wire.catenary()
                    ? ((NativeCatenaryDataAccess)sd).electromagnetism$catenaryData()
                            .get(new CatenaryConnection(a.sourcePos(), b.sourcePos()))
                    : sd.getConnectionData(connection);
            if (data instanceof CeeWireIdentity identity && NativeConductors.ownsIdentity(identity, damage.branch())) {
                if (wire.catenary()) sd.removeCatenary(a.sourcePos(), b.sourcePos());
                else sd.removeConnection(connection);
            } else return EffectOutcome.RETIRED;
        } else {
            var owner = inputs.synchronizeDevices().owner(damage.owner());
            var pos = owner == null ? BlockPos.of(damage.position()) : owner.pos;
            if (!sd.level.isLoaded(pos)) return EffectOutcome.DEFERRED;
            var device = sd.deviceSD.getDevice(pos);
            if (device instanceof CeeDeviceIdentity id && id.electromagnetism$nativeIdentity().equals(damage.owner())) {
                if (sd.deviceSD.devicesToInitialize.contains(device)) return EffectOutcome.DEFERRED;
                if (!DeviceProtection.ownsBlock(sd,device)) return EffectOutcome.RETIRED;
                if (damage.effect().action()!=EventAction.DAMAGE) {
                    if (!(device instanceof RelayDevice relay)) return EffectOutcome.RETIRED;
                    DeviceProtection.switchRelay(sd,relay,damage.effect());
                } else if (device instanceof ElectricalPanelDevice panel) {
                    if (!NativePanels.destroyAttachment(panel,damage.branch())) return EffectOutcome.RETIRED;
                } else if (!damage.wholeDevice() && DeviceProtection.appliesToPart(device)) {
                    if (!DeviceProtection.apply(sd,device,damage.effect())) return EffectOutcome.RETIRED;
                }
                else {
                    DeviceProtection.destroy(sd,device);
                }
            } else return EffectOutcome.RETIRED;
        }
        return EffectOutcome.DELIVERED;
    }

    ListTag save() {
        var records = new ListTag();
        for (var damage : pending.values()) {
            var tag = new CompoundTag();
            if (completed.containsKey(damage.event())) tag.putString("Outcome",completed.get(damage.event()).name());
            tag.putUUID("Session", damage.event().session());
            tag.putUUID("Event", damage.event().id());
            tag.putUUID("Branch", damage.branch());
            tag.putString("Action",damage.effect().action().name());
            tag.putDouble("Time",damage.effect().time());
            tag.putDouble("Temperature",damage.effect().temperatureKelvin());
            tag.putDouble("StoredJoules",damage.effect().storedJoules());
            if (damage.wire() != null) {
                var wire = damage.wire();
                tag.putLong("First", wire.firstPosition());
                tag.putInt("FirstTerminal", wire.firstTerminal());
                tag.putLong("Second", wire.secondPosition());
                tag.putInt("SecondTerminal", wire.secondTerminal());
                tag.putBoolean("Catenary", wire.catenary());
                var strands = new ListTag();
                for (UUID branch : damage.disconnected()) strands.add(NbtUtils.createUUID(branch));
                tag.put("Strands", strands);
            } else {
                tag.putUUID("Instance", damage.owner().instance());
                tag.putLong("Generation", damage.owner().generation());
                tag.putLong("Position", damage.position());
                tag.putBoolean("WholeDevice", damage.wholeDevice());
            }
            records.add(tag);
        }
        return records;
    }

    void restore(ListTag records) {
        for (var value : records) {
            var tag = (CompoundTag)value;
            UUID session = tag.getUUID("Session"), eventId = tag.getUUID("Event");
            UUID branch = tag.getUUID("Branch");
            NativeWorldPersistence.requireFields(tag, Tag.TAG_DOUBLE, "Time", "Temperature", "StoredJoules");
            var effect = new ProtectionEvent(eventId,branch,tag.getDouble("Time"),tag.getDouble("Temperature"),
                    tag.getDouble("StoredJoules"),EventAction.valueOf(tag.getString("Action")));
            PendingEffect damage;
            if (tag.contains("First") == tag.contains("Instance"))
                throw new IllegalArgumentException("Ambiguous deferred protection target");
            if (tag.contains("First")) {
                NativeWorldPersistence.requireFields(tag, Tag.TAG_LONG, "First", "Second");
                NativeWorldPersistence.requireFields(tag, Tag.TAG_INT, "FirstTerminal", "SecondTerminal");
                NativeWorldPersistence.requireFields(tag, Tag.TAG_BYTE, "Catenary");
                var wire = new WorldRecipients.Wire(tag.getLong("First"), tag.getInt("FirstTerminal"),
                        tag.getLong("Second"), tag.getInt("SecondTerminal"), tag.getBoolean("Catenary"));
                var strands = new HashSet<UUID>();
                for (var strand : tag.getList("Strands", Tag.TAG_INT_ARRAY))
                    if (!strands.add(NbtUtils.loadUUID(strand))) throw new IllegalArgumentException("Duplicate damaged conductor");
                if (!strands.contains(branch)) throw new IllegalArgumentException("Missing damaged conductor");
                damage = new PendingEffect(new EventKey(session,eventId,null), branch, null, 0, false, effect, wire, Set.copyOf(strands));
            } else {
                NativeWorldPersistence.requireFields(tag, Tag.TAG_LONG, "Generation", "Position");
                NativeWorldPersistence.requireFields(tag, Tag.TAG_BYTE, "WholeDevice");
                var owner = new DeviceId(tag.getUUID("Instance"), tag.getLong("Generation"));
                damage = new PendingEffect(new EventKey(session,eventId,owner), branch, owner, tag.getLong("Position"), tag.getBoolean("WholeDevice"), effect, null, effect.action()==EventAction.DAMAGE ? Set.of(branch) : Set.of());
            }
            if (tag.contains("Outcome")) {
                var outcome=EffectOutcome.valueOf(tag.getString("Outcome"));
                if (outcome!=EffectOutcome.DELIVERED && outcome!=EffectOutcome.RETIRED)
                    throw new IllegalArgumentException("Invalid completed protection member");
                completed.put(damage.event(),outcome);
            }
            if (pending.putIfAbsent(damage.event(), damage) != null) throw new IllegalArgumentException("Duplicate deferred damage");
        }
    }
}
