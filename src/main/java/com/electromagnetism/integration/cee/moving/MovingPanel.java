package com.electromagnetism.integration.cee.moving;

import com.electromagnetism.integration.cee.device.NativeCaptureContext;
import com.electromagnetism.integration.cee.device.NativePanelPart;
import com.electromagnetism.simulation.SimulationProtocol.*;
import com.george_vi.electroenergetics.content.electrical_panel.ElectricalPanelDevice;
import com.george_vi.electroenergetics.content.electrical_panel.attachments.*;
import com.george_vi.electroenergetics.content.electrical_panel.special_interaction.*;
import net.minecraft.nbt.*;
import java.nio.charset.StandardCharsets;
import java.util.*;

/** Keep physical slot numbers separate from the compact list shown to a player. */
final class MovingPanel {
    private MovingPanel() {}

    static void capture(ElectricalPanelDevice panel, CompoundTag data, NativeCaptureContext context, DeviceId id) {
        var slots = new ListTag();
        var inputs = context.descriptors();
        if (inputs.isEmpty()) return;
        var terminals = new ArrayList<>(inputs.getFirst().ports());
        for (int slot = 0; slot < panel.attachments.length; slot++) {
            var part = panel.attachments[slot];
            if (part == null) continue;
            var record = new CompoundTag();
            record.putInt("Slot", slot);
            var key = ((NativePanelPart) part).electromagnetism$partId();
            record.putUUID("Branch", UUID.nameUUIDFromBytes((key + "/main").getBytes(StandardCharsets.UTF_8)));
            if (part instanceof CutOffSwitchPanelAttachment || part instanceof EStopPanelAttachment
                    || part instanceof MomentarySwitchPanelAttachment || part instanceof MCBPanelAttachment) {
                var pins = Arrays.asList(part.nodes);
                if (pins.size() != 2) continue;
                record.putInt("End", pins.get(1).id());
                record.putBoolean("Button", part instanceof MomentarySwitchPanelAttachment);
                record.putBoolean("Breaker", part instanceof MCBPanelAttachment);
                if (part instanceof MCBPanelAttachment) context.protectiveFuses().add(record.getUUID("Branch"));
                var free = new PortId(id, Integer.MAX_VALUE - 3 * slot);
                if (!terminals.contains(free)) terminals.add(free);
            } else if (part instanceof AnalogLeverPanelAttachment || part instanceof SteeringWheelPanelAttachment) {
                record.putBoolean("Analog", true);
            }
            slots.add(record);
        }
        var input = inputs.getFirst();
        inputs.set(0, new DeviceInput(id, input.model(), terminals, input.parameters()));
        data.put("Slots", slots);
    }

    private static CompoundTag settings(CompoundTag data, CompoundTag slot) {
        return data.getCompound("Settings").getCompound("AttachmentSlot" + slot.getInt("Slot")).getCompound("Data");
    }

    private static CompoundTag find(CompoundTag data, UUID id) {
        for (var value : data.getList("Slots", Tag.TAG_COMPOUND)) {
            var slot = (CompoundTag) value;
            if (slot.getUUID("Branch").equals(id)) return slot;
        }
        return null;
    }

    static String labels(CompoundTag data) {
        var result = new StringJoiner("|");
        for (var value : data.getList("Slots", Tag.TAG_COMPOUND)) {
            var slot = (CompoundTag) value;
            var setting = settings(data, slot);
            String label = Integer.toString(slot.getInt("Slot") + 1);
            if (slot.contains("End")) label += slot.getBoolean("Button") ? " [ ]" : setting.getBoolean("IsClosed") ? " I" : " O";
            else if (slot.getBoolean("Analog")) label += "  " + setting.getInt("RedstoneSignal");
            else label += slot.getString("Sample");
            result.add(label);
        }
        return result.toString();
    }

    static boolean adjust(CompoundTag data, int action, long tick) {
        var slots = data.getList("Slots", Tag.TAG_COMPOUND);
        if (action < 0 || action >= slots.size()) return false;
        var slot = slots.getCompound(action);
        var setting = settings(data, slot);
        if (slot.getBoolean("Button")) {
            slot.putLong("Release", tick + 5);
            setting.putInt("ClosedTicks", 5);
        } else if (slot.contains("End")) setting.putBoolean("IsClosed", !setting.getBoolean("IsClosed"));
        else if (slot.getBoolean("Analog"))
            setting.putByte("RedstoneSignal", (byte) ((setting.getInt("RedstoneSignal") + 1) % 16));
        else return false;
        return true;
    }

    static void release(CompoundTag data, long tick) {
        for (var value : data.getList("Slots", Tag.TAG_COMPOUND)) {
            var slot = (CompoundTag) value;
            if (slot.getBoolean("Button"))
                settings(data, slot).putInt("ClosedTicks", (int) Math.clamp(slot.getLong("Release") - tick, 0L, 5L));
        }
    }

    static Branch configure(CompoundTag data, Branch branch) {
        var slot = find(data, branch.id());
        if (slot == null || !slot.contains("End")) return branch;
        var setting = settings(data, slot);
        boolean closed = slot.getBoolean("Button") ? setting.getInt("ClosedTicks") > 0 : setting.getBoolean("IsClosed");
        int terminal = closed ? slot.getInt("End") : Integer.MAX_VALUE - 3 * slot.getInt("Slot");
        return new Branch(branch.id(), branch.positive(), new PortId(branch.positive().device(), terminal),
                branch.model(), branch.parameters(), branch.additionalPorts());
    }

    static UUID trip(CompoundTag data, UUID branch) {
        var slot = find(data, branch);
        if (slot == null || !slot.getBoolean("Breaker")) return null;
        settings(data, slot).putBoolean("IsClosed", false);
        var part = UUID.randomUUID();
        data.getCompound("Settings").getCompound("AttachmentSlot" + slot.getInt("Slot")).putUUID("NativePart", part);
        var next = UUID.nameUUIDFromBytes((part + "/main").getBytes(StandardCharsets.UTF_8));
        slot.putUUID("Branch", next);
        return next;
    }

    static void observe(CompoundTag data, Reading r) {
        var slot = find(data, r.branch());
        if (slot != null && !slot.contains("End"))
            slot.putString("Sample", String.format(Locale.ROOT, " %.2f V  %.2f A", r.rmsVoltage(), r.rmsCurrent()));
    }
}
