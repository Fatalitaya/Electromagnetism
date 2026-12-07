package com.electromagnetism.integration.cee.train;

import com.electromagnetism.simulation.SimulationProtocol.*;
import com.electromagnetism.registry.ModDeviceTypes;
import com.george_vi.electroenergetics.content.connector.InsulatorDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.InWorldNode;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import com.simibubi.create.content.trains.entity.Train;
import com.simibubi.create.content.trains.graph.*;
import com.simibubi.create.content.trains.track.ITrackBlock;
import com.simibubi.create.content.trains.track.TrackMaterial;
import net.minecraft.core.BlockPos;
import net.minecraft.core.Direction;
import net.minecraft.world.phys.Vec3;
import java.nio.charset.StandardCharsets;
import java.util.*;

/** Create owns the mechanical track graph. The two running rails form one electrical conductor. */
public final class NativeRunningRails {
    private static final double RAIL_OHMS_PER_METRE = 0.00005;
    private record Tap(double metres, String key, PortId terminal) {}
    private final Map<TrackEdge,List<Tap>> taps = new IdentityHashMap<>();
    private final Set<TrackGraph> fedGraphs = new HashSet<>();
    // Each NativeTrains belongs to one level. Only live canonical edges survive a capture.
    static final class Cache {
        private Map<TrackEdge, EdgeCircuit> edges = new IdentityHashMap<>();
        private Set<BlockPos> unloadedInsulators = Set.of();
        private final NavigableMap<Integer, NavigableMap<Integer, List<BlockPos>>> byChunk = new TreeMap<>();

        void indexGaps(Set<BlockPos> positions) {
            if (unloadedInsulators.equals(positions)) return;
            byChunk.clear();
            for (var pos : positions) byChunk.computeIfAbsent(pos.getX() >> 4, unused -> new TreeMap<>())
                    .computeIfAbsent(pos.getZ() >> 4, unused -> new ArrayList<>()).add(pos);
            unloadedInsulators = Set.copyOf(positions);
        }
    }

    private record EdgeCircuit(String first, String last, double length, List<Tap> taps,
                               List<DeviceInput> devices, List<Branch> branches) {}
    private final Cache cache;
    private final Set<BlockPos> unloadedInsulators = new HashSet<>();
    private final InfrastructureSavedData sd;
    private final List<DeviceInput> devices;
    private final List<Branch> branches;
    private final Set<DeviceId> identities;

    private static boolean isSimurailBogey(SimulatedDevice device) {
        var id = device.type.id();
        return id.getNamespace().equals("simurail") && id.getPath().equals("physics_bogey");
    }

    public static boolean usesTrack(SimulatedDevice device) {
        return device instanceof InsulatorDevice || device.type == ModDeviceTypes.RAIL_TERMINAL.get()
                || device.type == ModDeviceTypes.BOGEY_TERMINAL.get() || isSimurailBogey(device);
    }

    NativeRunningRails(InfrastructureSavedData sd, Map<InWorldNode,PortId> ports,
            List<DeviceInput> devices, List<Branch> branches, Set<DeviceId> identities, Cache cache,
            Iterable<? extends SimulatedDevice> trackDevices) {
        this.cache = cache;
        this.sd = sd;
        this.devices = devices;
        this.branches = branches;
        this.identities = identities;
        var bogeys = new HashMap<BlockPos, List<PortId>>();
        for (var device : trackDevices) {
            if (isSimurailBogey(device)) {
                var pin = ports.get(new InWorldNode(0, device.pos));
                if (pin != null && sd.level.isLoaded(device.pos))
                    SimurailWheelContacts.captureWheels(this, sd, device, new PortId(pin.device(), 3));
                continue;
            }
            if (device.type == ModDeviceTypes.BOGEY_TERMINAL.get()) {
                if (!sd.level.isLoaded(device.pos)) continue;
                var terminals = new ArrayList<PortId>(3);
                for (int pin = 0; pin < 3; pin++) {
                    var port = ports.get(new InWorldNode(pin, device.pos));
                    if (port != null) terminals.add(port);
                }
                if (!terminals.isEmpty()) bogeys.put(device.pos, terminals);
                continue;
            }
            boolean feeder = device.type == ModDeviceTypes.RAIL_TERMINAL.get();
            if (!feeder && !(device instanceof InsulatorDevice)) continue;
            var port = feeder ? ports.get(new InWorldNode(0, device.pos)) : null;
            if (feeder && port == null) continue;
            var pos = feeder ? device.pos : device.pos.above();
            if (!sd.level.isLoaded(pos)) {
                if (!feeder) unloadedInsulators.add(pos.immutable());
                continue;
            }
            var state = sd.level.getBlockState(pos);
            if (!(state.getBlock() instanceof ITrackBlock track)) continue;
            var axes = track.getTrackAxes(sd.level, pos, state);
            if (axes.size() != 1) continue;
            var location = TrackGraphHelper.getGraphLocationAt(sd.level, pos, Direction.AxisDirection.POSITIVE, axes.getFirst());
            if (location == null) continue;
            var from = location.graph.locateNode(location.edge.getFirst());
            var to = location.graph.locateNode(location.edge.getSecond());
            if (from == null || to == null) continue;
            var edge = location.graph.getConnectionsFrom(from).get(to);
            if (!conducts(edge)) continue;
            if (feeder) fedGraphs.add(location.graph);
            tap(location.graph, edge, location.position, (feeder ? "terminal/" : "fitting/") + pos.asLong(), port);
        }
        if (!bogeys.isEmpty() && net.neoforged.fml.ModList.get().isLoaded("loconautics"))
            LoconauticsWheelContacts.capture(sd.level, bogeys, this);
        for (var entry : bogeys.entrySet()) {
            var pos = entry.getKey();
            var state = sd.level.getBlockState(pos);
            if (!(state.getBlock() instanceof com.simibubi.create.content.trains.bogey.AbstractBogeyBlock<?> bogey)) continue;
            var railPos = bogey.isUpsideDown(state) ? pos.above() : pos.below();
            if (!sd.level.isLoaded(railPos)) continue;
            var railState = sd.level.getBlockState(railPos);
            if (!(railState.getBlock() instanceof ITrackBlock track)) continue;
            var axes = track.getTrackAxes(sd.level, railPos, railState);
            if (axes.size() != 1) continue;
            var location = TrackGraphHelper.getGraphLocationAt(sd.level, railPos, Direction.AxisDirection.POSITIVE, axes.getFirst());
            if (location == null) continue;
            var from = location.graph.locateNode(location.edge.getFirst());
            var to = location.graph.locateNode(location.edge.getSecond());
            if (from != null && to != null)
                wheelTerminal(location.graph, location.graph.getConnectionsFrom(from).get(to), location.position, entry.getValue());
        }
    }

    void wheelTerminal(TrackGraph graph, TrackEdge edge, double metres, List<PortId> terminals) {
        if (!conducts(edge)) return;
        fedGraphs.add(graph);
        var first = terminals.getFirst();
        String key = "bogey/" + first.device().instance();
        tap(graph, edge, metres, key, first);
        // All three connections reach the same wheel contact on the track graph.
        if (terminals.size() > 1) {
            var wheel = port("tap/" + key);
            for (var terminal : terminals.subList(1, terminals.size()))
                resistor(branches, "contact/" + key + "/" + terminal.terminal(), wheel, terminal, 0.01);
        }
    }

    private boolean conducts(TrackEdge edge) {
        if (edge == null || edge.isInterDimensional() || !sd.level.dimension().equals(edge.node1.getLocation().dimension)) return false;
        return conductiveMaterial(edge.getTrackMaterial());
    }

    void axle(TrackGraph graph, TrackEdge edge, double metres, String key, PortId frame) {
        if (!conducts(edge)) return;
        fedGraphs.add(graph);
        tap(graph, edge, metres, key, frame);
    }

    public static boolean conductiveMaterial(TrackMaterial trackMaterial) {
        var material = trackMaterial.id;
        return !material.getNamespace().equals("railways")
                || !(material.getPath().contains("phantom") || material.getPath().contains("monorail"));
    }

    private void tap(TrackGraph graph, TrackEdge edge, double metres, String key, PortId terminal) {
        if (edge.node1.getNetId() > edge.node2.getNetId()) {
            metres = edge.getLength() - metres;
            edge = graph.getConnectionsFrom(edge.node2).get(edge.node1);
        }
        if (edge != null) taps.computeIfAbsent(edge, unused -> new ArrayList<>()).add(new Tap(metres, key, terminal));
    }

    void wheels(Train train, PortId railBus) {
        if (train.derailed || !fedGraphs.contains(train.graph)) return;
        int[] index = {0};
        train.forEachTravellingPoint(point -> {
            String key = train.id + "/wheel/" + index[0]++;
            if (conducts(point.edge)) tap(train.graph, point.edge, point.position, key, railBus);
        });
    }

    private static UUID id(String key) {
        return UUID.nameUUIDFromBytes(("electromagnetism/running-rail/" + key).getBytes(StandardCharsets.UTF_8));
    }

    private PortId port(String key) {
        var owner = new DeviceId(id(key), 0);
        var port = new PortId(owner, 0);
        if (identities.add(owner)) devices.add(new DeviceInput(owner, "ports", List.of(port), Map.of()));
        return port;
    }

    private String nodeKey(TrackNode node) {
        var loc = node.getLocation();
        return loc.dimension.location() + "/" + loc.getX() + "/" + loc.getY() + "/" + loc.getZ() + "/" + loc.yOffsetPixels;
    }

    private static void resistor(List<Branch> branches, String key, PortId a, PortId b, double ohms) {
        branches.add(new Branch(id(key), a, b, "resistor", Map.of("resistanceOhms", ohms)));
    }

    // Locate insulating gaps on straight track from the device inventory and track graph after
    // chunk unload, without loading the chunk during capture.
    private void addUnloadedGaps(TrackGraph graph, TrackEdge edge) {
        if (cache.byChunk.isEmpty() || edge.isTurn()) return;
        var start = edge.node1.getLocation().getLocation();
        var delta = edge.node2.getLocation().getLocation().subtract(start);
        double horizontalLengthSqr = delta.horizontalDistanceSqr();
        if (horizontalLengthSqr == 0) return;
        var end = edge.node2.getLocation().getLocation();
        int minX = (int) Math.floor(Math.min(start.x, end.x) - 0.001) >> 4;
        int maxX = (int) Math.floor(Math.max(start.x, end.x) + 0.001) >> 4;
        int minZ = (int) Math.floor(Math.min(start.z, end.z) - 0.001) >> 4;
        int maxZ = (int) Math.floor(Math.max(start.z, end.z) + 0.001) >> 4;
        for (var column : cache.byChunk.subMap(minX, true, maxX, true).values())
            for (var positions : column.subMap(minZ, true, maxZ, true).values())
                addGaps(graph, edge, start, delta, horizontalLengthSqr, positions);
    }

    private void addGaps(TrackGraph graph, TrackEdge edge, Vec3 start, Vec3 delta,
                         double horizontalLengthSqr, List<BlockPos> positions) {
        for (var pos : positions) {
            var centre = Vec3.atBottomCenterOf(pos);
            var offset = centre.subtract(start);
            double fraction = (offset.x * delta.x + offset.z * delta.z) / horizontalLengthSqr;
            if (fraction < 0 || fraction > 1) continue;
            var difference = start.add(delta.scale(fraction)).subtract(centre);
            if (difference.horizontalDistanceSqr() < 1e-8 && difference.y >= -1e-6 && difference.y < 1)
                tap(graph, edge, fraction * edge.getLength(), "fitting/" + pos.asLong(), null);
        }
    }

    void finish() {
        cache.indexGaps(unloadedInsulators);
        Map<TrackEdge, EdgeCircuit> live = new IdentityHashMap<>();
        for (var graph : fedGraphs) {
            for (var location : graph.getNodes()) {
                var from = graph.locateNode(location);
                for (var edge : graph.getConnectionsFrom(from).values()) {
                    if (from.getNetId() >= edge.node2.getNetId() || !conducts(edge)) continue;
                    String first = nodeKey(from), last = nodeKey(edge.node2);
                    addUnloadedGaps(graph, edge);
                    var points = taps.getOrDefault(edge, List.of());
                    if (!points.isEmpty()) points.sort(Comparator.comparingDouble(Tap::metres).thenComparing(Tap::key));
                    double length = edge.getLength();
                    var circuit = cache.edges.get(edge);
                    if (circuit == null || !circuit.first().equals(first) || !circuit.last().equals(last)
                            || circuit.length() != length || !circuit.taps().equals(points)) {
                        circuit = bake(first, last, length, points);
                    }
                    live.put(edge, circuit);
                    for (var device : circuit.devices()) if (identities.add(device.id())) devices.add(device);
                    branches.addAll(circuit.branches());
                }
            }
        }
        cache.edges = live;
    }

    private static EdgeCircuit bake(String first, String last, double length, List<Tap> points) {
        var edgeDevices = new ArrayList<DeviceInput>();
        var edgeBranches = new ArrayList<Branch>();
        PortId previous = edgePort(first, edgeDevices);
        double distance = 0;
        for (var point : points) {
            if (point.terminal() == null) {
                previous = null; // An insulator under the track breaks the running rail here.
            } else {
                var contact = edgePort("tap/" + point.key(), edgeDevices);
                resistor(edgeBranches, "contact/" + point.key(), contact, point.terminal(), 0.01);
                if (previous != null) segment(edgeBranches, previous, contact, point.metres() - distance);
                previous = contact;
            }
            distance = point.metres();
        }
        if (previous != null) segment(edgeBranches, previous, edgePort(last, edgeDevices), length - distance);
        return new EdgeCircuit(first, last, length, List.copyOf(points), List.copyOf(edgeDevices), List.copyOf(edgeBranches));
    }

    private static PortId edgePort(String key, List<DeviceInput> devices) {
        var owner = new DeviceId(id(key), 0);
        var port = new PortId(owner, 0);
        devices.add(new DeviceInput(owner, "ports", List.of(port), Map.of()));
        return port;
    }

    private static void segment(List<Branch> branches, PortId a, PortId b, double metres) {
        var left = a.device().instance();
        var right = b.device().instance();
        String key = left.compareTo(right) < 0 ? left + "/" + right : right + "/" + left;
        // Standstill axle jitter is sub-millimetre. Round only the electrical length,
        // after sorting contacts and cutting gaps. The maximum change is 25 nΩ
        // per segment, or 0.25% of the 10 µΩ minimum segment resistance.
        double electricalMetres = Math.rint(metres * 1000.0) / 1000.0;
        resistor(branches, key, a, b, Math.max(0.00001, electricalMetres * RAIL_OHMS_PER_METRE));
    }
}
