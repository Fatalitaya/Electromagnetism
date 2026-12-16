package com.electromagnetism.integration.cee.moving;

import com.electromagnetism.integration.cee.device.NativeProtection;
import com.electromagnetism.integration.cee.wire.CeeWireIdentity;
import com.electromagnetism.integration.cee.wire.NativeConductors;
import com.electromagnetism.simulation.SimulationProtocol.*;
import com.george_vi.electroenergetics.CEEWireTypes;
import com.george_vi.electroenergetics.config.CEEConfigs;
import com.george_vi.electroenergetics.foundation.nodes.InWorldNode;
import com.george_vi.electroenergetics.simulation.infrastructure.WireData;
import com.george_vi.electroenergetics.CEERegistries;
import com.george_vi.electroenergetics.content.wire.WireAttachment;
import net.createmod.catnip.data.Pair;
import net.minecraft.nbt.ListTag;
import net.minecraft.nbt.Tag;
import net.minecraft.resources.ResourceLocation;
import net.minecraft.core.BlockPos;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.world.phys.Vec3;
import java.util.*;
import java.util.function.Function;

public record MovingWire(InWorldNode first, InWorldNode second, Vec3 start, Vec3 end, WireData wire) {
    private UUID id() {
        return ((CeeWireIdentity) wire).electromagnetism$wireIdentity();
    }

    CompoundTag save() {
        var tag = new CompoundTag();
        tag.putUUID("Id", id());
        put(tag, "A", first, start);
        put(tag, "B", second, end);
        tag.putString("Type", Objects.requireNonNull(CEERegistries.WIRE_TYPE.getKey(wire.wireType())).toString());
        tag.putDouble("Length", wire.length);
        tag.putFloat("Temperature", wire.temperature());
        var items = new ListTag();
        for (var entry : wire.attachments()) {
            var item = new CompoundTag();
            item.putFloat("At", entry.getFirst());
            item.put("Attachment", entry.getSecond().write());
            items.add(item);
        }
        tag.put("Attachments", items);
        return tag;
    }

    private static void put(CompoundTag tag, String key, InWorldNode node, Vec3 point) {
        tag.putLong(key, node.sourcePos().asLong());
        tag.putInt(key + "Pin", node.id());
        tag.putDouble(key + "X", point.x);
        tag.putDouble(key + "Y", point.y);
        tag.putDouble(key + "Z", point.z);
    }

    private static Vec3 point(CompoundTag tag, String key) {
        return new Vec3(tag.getDouble(key + "X"), tag.getDouble(key + "Y"), tag.getDouble(key + "Z"));
    }

    static MovingWire load(CompoundTag tag) {
        var items = new ArrayList<Pair<Float, WireAttachment>>();
        for (var value : tag.getList("Attachments", Tag.TAG_COMPOUND)) {
            var item = (CompoundTag) value;
            items.add(Pair.of(item.getFloat("At"), WireAttachment.read(item.getCompound("Attachment"))));
        }
        var type = CEERegistries.WIRE_TYPE.get(ResourceLocation.parse(tag.getString("Type")));
        var wire = new WireData(Objects.requireNonNull(type), tag.getFloat("Temperature"), items, tag.getDouble("Length"));
        ((CeeWireIdentity) wire).electromagnetism$restoreWireIdentity(tag.getUUID("Id"));
        return new MovingWire(new InWorldNode(tag.getInt("APin"), BlockPos.of(tag.getLong("A"))),
                new InWorldNode(tag.getInt("BPin"), BlockPos.of(tag.getLong("B"))),
                point(tag, "A"), point(tag, "B"), wire);
    }

    void capture(Function<InWorldNode, PortId> ports, List<Branch> branches) {
        boolean duplex = wire.wireType() == CEEWireTypes.DUPLEX.get();
        if (!duplex && wire.wireType().isDecorative()) return;
        double length = wire.length > 0 ? wire.length : start.distanceTo(end);
        double ohms = (duplex ? CEEWireTypes.BUNDLE_CONDUCTOR.get() : wire.wireType()).getResistance() * length;
        if (!(length > 0 && ohms > 0 && Double.isFinite(ohms))) return;
        for (int pin = duplex ? 1 : 0; pin <= (duplex ? 2 : 0); pin++) {
            var a = ports.apply(new InWorldNode(first.id() + pin, first.sourcePos()));
            var b = ports.apply(new InWorldNode(second.id() + pin, second.sourcePos()));
            if (a == null || b == null || a.equals(b)) continue;
            UUID branch = duplex ? NativeConductors.strandId(id(), pin) : id();
            branches.add(NativeProtection.destructive(new Branch(branch, a, b, "thermal_fuse",
                    NativeConductors.thermal(Math.max(1e-5, ohms), length)), CEEConfigs.server().wiresBreak.get()));
        }
    }

    boolean owns(UUID branch) {
        return NativeConductors.ownsIdentity((CeeWireIdentity) wire, branch);
    }
}
