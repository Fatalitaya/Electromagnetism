package com.electromagnetism.integration.cee.moving;

import com.electromagnetism.content.electrical.switching.ReversingSwitchBlock;
import com.electromagnetism.content.electrical.switching.ReversingSwitchDevice;
import com.electromagnetism.integration.cee.BranchIds;
import com.electromagnetism.integration.cee.CeeDeviceIdentity;
import com.electromagnetism.integration.cee.device.*;
import com.electromagnetism.simulation.NativeLinearBridge;
import com.electromagnetism.simulation.SimulationProtocol.*;
import com.george_vi.electroenergetics.config.CEEConfigs;
import com.george_vi.electroenergetics.content.cut_off_switch.*;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import com.google.gson.Gson;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.network.chat.Component;
import com.electromagnetism.content.instruments.SignalGeneratorBlockEntity;
import net.minecraft.world.level.block.state.BlockState;
import java.util.*;

/** Capture device geometry while CEE still owns the blocks. Never look up local coordinates in the overworld. */
final class MovingDevice {
    private static final Gson JSON = new Gson();
    private record Model(DeviceId id, List<DeviceInput> inputs, List<Branch> branches,
                         Map<Integer, PortId> pins, List<WaveformChannel> channels, Set<UUID> shafts,
                         Set<UUID> fuses) {}

    private Model model;
    private final CompoundTag data;
    private double radiansPerSecond;
    private Reading last;
    private double lastTorque;
    boolean motor() { return !model.shafts().isEmpty(); }
    double torque() { return lastTorque; }
    private boolean damaged;
    private UUID lastSession;
    private double lastEnd = Double.NEGATIVE_INFINITY;

    private MovingDevice(Model model, CompoundTag data) {
        this.model = model;
        this.data = data;
        radiansPerSecond = data.getDouble("RadiansPerSecond");
        damaged = data.getBoolean("Damaged");
        if (data.hasUUID("Session")) {
            lastSession = data.getUUID("Session");
            lastEnd = data.getDouble("EndSeconds");
        }
    }

    static MovingDevice capture(InfrastructureSavedData sd, SimulatedDevice device) {
        var owner = (CeeDeviceIdentity) device;
        var id = owner.electromagnetism$nativeIdentity();
        var context = new NativeCaptureContext(sd, new NativePanels(), new NativeAlternators(),
                new HashMap<>(), new IdentityHashMap<>(), new HashSet<>(), sd.level.getGameTime() * 0.05,
                new ArrayList<>(), new ArrayList<>(), new ArrayList<>(), new HashMap<>(), new HashSet<>());
        try {
            if (NativeAlternators.isBrushDevice(device)) context.alternators().begin(sd, List.of(device));
            new NativeDeviceCapture(context).capture(device, id);
        } catch (IllegalArgumentException | IllegalStateException unsupported) {
            // Still carry the settings and wires of an incomplete assembly. Its pins stay isolated.
            com.electromagnetism.ElectromagnetismMod.LOGGER.warn("Open moving device at {}", device.pos, unsupported);
            context.descriptors().clear();
            context.branches().clear();
            context.waveforms().clear();
            context.ports().clear();
            for (var node : sd.getNodesAt(device.pos))
                context.ports().put(node.node, new PortId(id, node.node.id()));
            context.descriptors().add(new DeviceInput(id, "ports", List.copyOf(context.ports().values()), Map.of()));
        }
        var pins = new HashMap<Integer, PortId>();
        context.ports().forEach((node, port) -> {
            if (node.sourcePos().equals(device.pos)) pins.put(node.id(), port);
        });
        var shafts = new HashSet<UUID>();
        for (var branch : context.branches()) {
            if (branch.model().equals("shaft_boundary") && !NativeAlternators.isBrushDevice(device)) shafts.add(branch.id());
            if (branch.model().equals("field_shaft")) {
                for (int i = 0; i < 3; i++) for (int j = 0; j < 3; j++)
                    if (branch.id().equals(BranchIds.branchId(device, "mutual/" + i + "/" + j))) shafts.add(branch.id());
            }
        }
        // Free rotors no longer see the stationary Create network's load controller.
        if (!shafts.isEmpty()) {
            context.branches().replaceAll(branch -> {
                if (!branch.model().equals("coupled_windings")) return branch;
                var parameters = new HashMap<>(branch.parameters());
                parameters.put("secondaryOhms", (double) com.electromagnetism.config.ModConfigs.server().acMotorWindingOhms.getF());
                return new Branch(branch.id(), branch.positive(), branch.negative(), branch.model(),
                        parameters, branch.additionalPorts(), branch.audio());
            });
        }
        var model = new Model(id, context.descriptors(), context.branches(), pins, context.waveforms(),
                shafts, context.protectiveFuses());
        var data = new CompoundTag();
        data.putString("Type", device.type.id().toString());
        data.put("Identity", owner.electromagnetism$saveIdentity().copy());
        var settings = new CompoundTag();
        device.write(settings);
        if (device instanceof com.george_vi.electroenergetics.content.fuse.FuseDevice)
            data.putBoolean("Fuse", true);
        if (device instanceof com.george_vi.electroenergetics.content.energy_meter.EnergyMeterDevice
                || device instanceof com.george_vi.electroenergetics.content.energy_meter.TriPolarEnergyMeterDevice) {
            data.putString("Control", "meter");
            if (sd.level.getBlockEntity(device.pos) instanceof com.george_vi.electroenergetics.content.energy_meter.EnergyMeterBlockEntity meter
                    && meter.owner != null) data.putUUID("Owner", meter.owner);
        } else if (device instanceof com.george_vi.electroenergetics.content.variac.VariacDevice variac) {
            data.putDouble("TapRatio", variac.ratio);
            data.putString("Control", "tap");
        } else if (device instanceof com.george_vi.electroenergetics.content.potentiometer.PotentiometerDevice pot) {
            data.putDouble("TrackOhms", pot.resistance);
            data.putString("Control", "tap");
        } else if (device instanceof com.george_vi.electroenergetics.content.creative_battery.CreativeBatteryDevice) {
            data.putString("Control", "source");
        } else if (device instanceof com.george_vi.electroenergetics.content.electronic_components.resistor.ResistorDevice r && r.creative) {
            data.putString("Control", "resistor");
        } else if (device instanceof com.george_vi.electroenergetics.content.gauge.GaugeDevice) {
            data.putBoolean("Gauge", true);
        } else if (sd.level.getBlockEntity(device.pos) instanceof com.electromagnetism.content.instruments.SignalGeneratorBlockEntity generator) {
            data.putString("Control", "generator");
            data.putString("Generator", JSON.toJson(generator.settings()));
        }
        if (device instanceof NativeFuseHolder holder && !context.branches().isEmpty()) {
            data.putString("Control", "holder");
            var terminals = new ArrayList<>(context.descriptors().getFirst().ports().subList(0, 4));
            for (var slot : holder.electromagnetism$slots()) {
                String key = slot.positive() == 1 ? "First" : "Second";
                data.putString(key + "Kind", slot.kind());
                data.putUUID(key + "Branch", BranchIds.branchId(device, "fuse-holder/" + slot.identity()));
                if (slot.kind().equals("switch")) terminals.add(new PortId(id, 4 + slot.positive()));
            }
            context.descriptors().set(0, new DeviceInput(id, "ports", terminals, Map.of()));
        }
        if (device instanceof com.george_vi.electroenergetics.content.electrical_panel.ElectricalPanelDevice panel) {
            data.putString("Control", "panel");
            MovingPanel.capture(panel, data, context, id);
        }
        data.put("Settings", settings);
        data.putString("Model", JSON.toJson(model));
        for (var branch : model.branches()) if (shafts.contains(branch.id()))
            data.putDouble("RadiansPerSecond", branch.parameters().get("radiansPerSecond"));
        return new MovingDevice(model, data);
    }

    static MovingDevice read(CompoundTag tag) {
        var model = JSON.fromJson(tag.getString("Model"), Model.class);
        var data = tag.copy();
        // Already assembled switches may still carry the original four pins.
        if ("electromagnetism:reversing_switch".equals(data.getString("Type")) && model.pins().size() == 4) {
            var pins = new LinkedHashMap<Integer, PortId>();
            for (int pin = 0; pin < ReversingSwitchDevice.TERMINALS; pin++)
                pins.put(pin, new PortId(model.id(), pin));
            var input = new DeviceInput(model.id(), "ports", List.copyOf(pins.values()), Map.of());
            model = new Model(model.id(), List.of(input), model.branches(), pins,
                    model.channels(), model.shafts(), model.fuses());
            data.putString("Model", JSON.toJson(model));
        }
        return new MovingDevice(model, data);
    }

    CompoundTag save() {
        var tag = data.copy();
        tag.putDouble("RadiansPerSecond", radiansPerSecond);
        tag.putBoolean("Damaged", damaged);
        if (lastSession != null) {
            tag.putUUID("Session", lastSession);
            tag.putDouble("EndSeconds", lastEnd);
        }
        return tag;
    }

    boolean restore(SimulatedDevice target, BlockState state) {
        if (target == null || !target.type.id().toString().equals(data.getString("Type"))) return false;
        var settings = data.getCompound("Settings").copy();
        var property = MovingInteraction.toggle(state.getBlock());
        if (state.getBlock() instanceof ReversingSwitchBlock)
            settings.putBoolean("Closed", state.getValue(CutOffSwitchBlock.CLOSED));
        else if (property != null) settings.putBoolean("Closed", closed(state));
        target.read(settings);
        ((CeeDeviceIdentity) target).electromagnetism$restoreIdentity(data.get("Identity"));
        target.update();
        return true;
    }

    private static boolean closed(BlockState state) {
        boolean value = state.getValue(MovingInteraction.toggle(state.getBlock()));
        return state.getBlock() instanceof EmergencyStopBlock ? !value : value;
    }

    PortId pin(int number) { return damaged ? null : model.pins().get(number); }
    DeviceId id() { return model.id(); }
    List<DeviceInput> inputs() { return model.inputs(); }
    List<WaveformChannel> channels() { return model.channels(); }
    Reading reading() { return last; }
    double rpm() { return radiansPerSecond * 30 / Math.PI; }
    boolean damaged() { return damaged; }
    boolean relay(EventAction action) {
        if (damaged || model.branches().stream().noneMatch(b -> b.model().equals("relay"))) return false;
        data.getCompound("Settings").putBoolean("Closed", action == EventAction.ENERGIZE);
        return true;
    }

    private String slot(UUID branch) {
        for (String key : List.of("First", "Second"))
            if (data.hasUUID(key + "Branch") && data.getUUID(key + "Branch").equals(branch)) return key;
        return null;
    }

    boolean damage(UUID branch) {
        if (control().equals("holder")) {
            String key = slot(branch);
            if (key == null) return false;
            var settings = data.getCompound("Settings");
            if ("fuse".equals(data.getString(key + "Kind"))) settings.getCompound(key + "Data").putBoolean("Broken", true);
            else {
                settings.remove(key + "ID");
                settings.remove(key + "Data");
                data.remove(key + "Kind");
            }
            var remaining = model.branches().stream().filter(b -> !branch.equals(b.id())).toList();
            model = new Model(id(), inputs(), remaining, model.pins(), channels(), model.shafts(), model.fuses());
            data.putString("Model", JSON.toJson(model));
            last = null;
            return false;
        }
        if (control().equals("panel")) {
            var replacement = MovingPanel.trip(data, branch);
            if (replacement != null) {
                var branches = model.branches().stream().map(b -> b.id().equals(branch)
                        ? new Branch(replacement, b.positive(), b.negative(), b.model(), b.parameters()) : b).toList();
                var fuses = new HashSet<>(model.fuses());
                fuses.remove(branch);
                fuses.add(replacement);
                model = new Model(id(), inputs(), branches, model.pins(), channels(), model.shafts(), fuses);
                data.putString("Model", JSON.toJson(model));
                return false;
            }
        }
        last = null;
        if (data.getBoolean("Fuse")) {
            data.getCompound("Settings").putBoolean("Broken", true);
            model = new Model(id(), inputs(), List.of(), model.pins(), channels(), Set.of(), Set.of());
            data.putString("Model", JSON.toJson(model));
            return false;
        }
        damaged = true;
        return true;
    }
    void invalidate() { last = null; }

    boolean gauge() { return data.getBoolean("Gauge"); }
    String control() { return data.getString("Control"); }

    private com.electromagnetism.core.signal.SignalGenerator generator() {
        return JSON.fromJson(data.getString("Generator"), com.electromagnetism.core.signal.SignalGenerator.class);
    }

    void tick(long tick) {
        if (control().equals("panel")) MovingPanel.release(data, tick);
    }

    Component description() {
        var settings = data.getCompound("Settings");
        return switch (control()) {
            case "holder" -> {
                var labels = Component.empty();
                for (String key : List.of("First", "Second")) {
                    var slot = settings.getCompound(key + "Data");
                    var kind = data.getString(key + "Kind");
                    String state = switch (kind) {
                        case "switch" -> slot.getBoolean("Closed") ? "closed" : "open";
                        case "fuse" -> slot.getBoolean("Broken") ? "blown" : "fuse";
                        case "indicator", "copper" -> kind;
                        default -> "empty";
                    };
                    labels.append(key.equals("First") ? "1  " : "     2  ")
                            .append(Component.translatable("electromagnetism.holder." + state));
                }
                yield labels;
            }
            case "panel" -> Component.literal(MovingPanel.labels(data));
            case "meter" -> Component.literal(String.format(Locale.ROOT, "%s   %.5f kWh   %.2f W",
                    settings.getBoolean("Closed") ? "I" : "O", data.getDouble("Joules") / 3.6e6, data.getDouble("Watts")));
            case "tap" -> Component.literal(String.format(Locale.ROOT, "%.0f%%", settings.getFloat("Progress") * 100));
            case "source" -> Component.literal(String.format(Locale.ROOT, "%.2f V   %.2f Hz   %.1f°",
                    settings.getDouble("Voltage"), settings.getDouble("ACFrequency"), settings.getFloat("PhaseOffset")));
            case "resistor" -> Component.literal(String.format(Locale.ROOT, "%.4g Ω", settings.getDouble("Resistance")));
            case "generator" -> SignalGeneratorBlockEntity.describe(generator());
            default -> Component.empty();
        };
    }

    boolean adjust(int action, CompoundTag blockData, UUID player, long tick) {
        if (data.hasUUID("Owner") && !player.equals(data.getUUID("Owner"))) return false;
        if (control().equals("panel")) return MovingPanel.adjust(data, action, tick);
        var settings = data.getCompound("Settings");
        if (action < 0 || action > 9) return false;
        int sign = (action & 1) == 0 ? -1 : 1;
        switch (control()) {
            case "holder" -> {
                String key = action == 0 ? "First" : "Second";
                if (action > 1 || !data.getString(key + "Kind").equals("switch")) return false;
                var slot = settings.getCompound(key + "Data");
                slot.putBoolean("Closed", !slot.getBoolean("Closed"));
            }
            case "meter" -> {
                if (action == 0) settings.putBoolean("Closed", !settings.getBoolean("Closed"));
                else if (action == 1) {
                    settings.putUUID("NativeCounter", UUID.randomUUID());
                    data.putDouble("Joules", 0);
                } else return false;
            }
            case "tap" -> {
                if (action > 1) return false;
                settings.putFloat("Progress", Math.clamp(settings.getFloat("Progress") + sign * 0.05f, 0f, 1f));
            }
            case "resistor" -> {
                if (action > 1) return false;
                settings.putDouble("Resistance", Math.clamp(settings.getDouble("Resistance") * (sign > 0 ? 2 : 0.5), 0.001, 1e9));
            }
            case "source" -> {
                if (action > 5) return false;
                if (action < 2) settings.putDouble("Voltage", Math.clamp(settings.getDouble("Voltage") + sign, -10000, 10000));
                else if (action < 4) settings.putDouble("ACFrequency", Math.clamp(settings.getDouble("ACFrequency") + sign, 0, 100));
                else settings.putFloat("PhaseOffset", (settings.getFloat("PhaseOffset") + sign * 15 + 360) % 360);
            }
            case "generator" -> {
                if (blockData == null) return false;
                var s = generator().adjusted(action);
                data.putString("Generator", JSON.toJson(s));
                blockData.putInt("Wave", s.wave().ordinal());
                blockData.putDouble("Frequency", s.frequency());
                blockData.putDouble("Amplitude", s.amplitude());
                blockData.putDouble("Offset", s.offset());
                blockData.putBoolean("Enabled", s.enabled());
                var inputs = new ArrayList<DeviceInput>();
                var branches = new ArrayList<Branch>();
                GeneratorCircuit.emit(s, id(), role -> BranchIds.branchId(id(), role), inputs, branches);
                model = new Model(id(), inputs, branches, model.pins(), model.channels(), model.shafts(), model.fuses());
                data.putString("Model", JSON.toJson(model));
            }
            default -> { return false; }
        }
        last = null;
        return true;
    }

    private Branch configured(Branch branch) {
        var settings = data.getCompound("Settings");
        if (control().equals("holder")) {
            var slot = slot(branch.id());
            if (slot != null && data.getString(slot + "Kind").equals("switch")) {
                boolean closed = settings.getCompound(slot + "Data").getBoolean("Closed");
                var end = new PortId(id(), (closed ? 2 : 4) + branch.positive().terminal());
                return new Branch(branch.id(), branch.positive(), end, branch.model(), branch.parameters());
            }
        }
        if (control().equals("panel")) return MovingPanel.configure(data, branch);
        if (control().equals("meter")) {
            int exposed = model.pins().size();
            int first = settings.getBoolean("Closed") ? exposed / 2 : exposed;
            if (branch.model().equals("wattmeter_contact")) {
                int leg = branch.positive().terminal() / 2;
                var counter = BranchIds.branchId(id(), "counter/" + settings.getUUID("NativeCounter") + "/" + leg);
                return new Branch(counter, branch.positive(), branch.negative(), branch.model(), branch.parameters(),
                        List.of(new PortId(id(), first + 2 * leg)));
            }
            if (branch.id().equals(BranchIds.branchId(id(), "return_contact")))
                return new Branch(branch.id(), branch.positive(), new PortId(id(), first + 1), branch.model(), branch.parameters());
        }
        if (control().equals("source") && branch.model().endsWith("_voltage_source")) {
            double volts = settings.getDouble("Voltage"), hz = settings.getDouble("ACFrequency");
            if (hz == 0) return new Branch(BranchIds.branchId(id(), "source/dc"), branch.positive(), branch.negative(),
                    "dc_voltage_source", Map.of("voltageVolts", volts));
            double phase = Math.toRadians(settings.getFloat("PhaseOffset")) + Math.PI / 2 + (volts < 0 ? Math.PI : 0);
            return new Branch(BranchIds.branchId(id(), "source/ac/" + Double.toHexString(phase)), branch.positive(),
                    branch.negative(), "sine_voltage_source", Map.of("offsetVolts", 0.0, "peakVolts", Math.abs(volts),
                    "frequencyHz", hz, "phaseRadians", phase));
        }
        if (!control().equals("resistor") && !control().equals("tap")) return branch;
        var params = new HashMap<>(branch.parameters());
        double tap = settings.getFloat("Progress");
        if (control().equals("resistor")) params.put("resistanceOhms", settings.getDouble("Resistance"));
        else if (branch.model().equals("tapped_transformer"))
            params.put("secondaryTurnsPerPrimaryTurn", data.getDouble("TapRatio") * tap);
        else if (branch.model().equals("tapped_wire")) {
            double ohms = data.getDouble("TrackOhms");
            params.put("position2", (0.001 + tap * ohms) / (ohms + 0.002));
        }
        return new Branch(branch.id(), branch.positive(), branch.negative(), branch.model(), params, branch.additionalPorts());
    }

    void emit(BlockState state, List<Branch> result) {
        if (damaged) return;
        for (var branch : model.branches()) {
            branch = configured(branch);
            var start = branch.positive();
            var end = branch.negative();
            var parameters = branch.parameters();
            if (state.getBlock() instanceof ReversingSwitchBlock) {
                // Assembled contraptions retain the last mechanically selected contact bank.
                int pin = ReversingSwitchDevice.contactStart(state.getValue(CutOffSwitchBlock.CLOSED),
                        start.terminal() % 2);
                start = new PortId(id(), pin);
                end = new PortId(id(), pin + 2);
            } else if (MovingInteraction.toggle(state.getBlock()) != null) {
                int lines = model.branches().size();
                end = new PortId(id(), start.terminal() + (closed(state) ? lines : 2 * lines));
            }
            if (parameters.containsKey("radiansPerSecond")) {
                parameters = new HashMap<>(parameters);
                // Disconnected machine shafts must not retain the drive speed captured during assembly.
                parameters.put("radiansPerSecond", motor() ? radiansPerSecond : 0.0);
            }
            var effective = new Branch(branch.id(), start, end, branch.model(), parameters,
                    branch.additionalPorts(), branch.audio());
            boolean damage = data.getBoolean("Fuse") || model.fuses().contains(branch.id()) || (data.getString("Type").startsWith("electromagnetism:")
                    ? com.electromagnetism.config.ModConfigs.server().componentDamage.get()
                    : CEEConfigs.server().componentDamage.get());
            result.add(NativeProtection.destructive(effective, damage));
        }
    }

    void accept(Map<UUID, Reading> readings, UUID session, double start, double end) {
        if (damaged || end <= start) return;
        boolean sameSession = session.equals(lastSession);
        if (sameSession && end < lastEnd) return;
        // A delivery failure can invalidate the display after the rotor advanced.
        // Restore that sample on retry without integrating the accepted torque twice.
        boolean replay = sameSession && end == lastEnd;
        if (replay && last != null) return;
        double torque = 0;
        int count = 0;
        var contacts = control().equals("meter") ? new ArrayList<UUID>(2) : null;
        Reading sample = null;
        for (var branch : model.branches()) {
            UUID branchId = configured(branch).id();
            if (contacts != null && branch.model().equals("wattmeter_contact")) contacts.add(branchId);
            var reading = readings.get(branchId);
            if (reading == null || reading.windowStart() != start || reading.windowEnd() != end) continue;
            if (control().equals("panel")) MovingPanel.observe(data, reading);
            if (sample == null) sample = reading;
            if (model.shafts().contains(branch.id()) && reading.torqueNewtonMetres().isPresent()) {
                torque += reading.torqueNewtonMetres().getAsDouble();
                count++;
            }
        }
        if (sample == null) return;
        if (contacts != null) {
            var meter = EnergyMeterSample.from(contacts, readings, start, end);
            if (meter.isEmpty()) return;
            data.putDouble("Joules", meter.get().joules());
            data.putDouble("Watts", meter.get().watts());
        }
        last = sample;
        if (motor()) {
            var copper = readings.get(BranchIds.branchId(id(), "copper/0"));
            if (copper != null) last = copper;
            lastTorque = count == model.shafts().size() ? torque : Double.NaN;
        }
        if (!replay && count > 0 && count == model.shafts().size()) {
            double next = NativeLinearBridge.freeRotorSpeed(radiansPerSecond, torque, end - start);
            if (Double.isFinite(next)) radiansPerSecond = next;
        }
        lastSession = session;
        lastEnd = end;
    }
}
