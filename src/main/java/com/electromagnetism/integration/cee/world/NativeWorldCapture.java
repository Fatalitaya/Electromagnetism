package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.CeeDeviceIdentity;
import com.electromagnetism.integration.cee.device.NativeAlternators;
import com.electromagnetism.integration.cee.device.NativeCaptureContext;
import com.electromagnetism.integration.cee.device.NativeDeviceCapture;
import com.electromagnetism.integration.cee.device.NativePanels;
import com.electromagnetism.integration.cee.device.NativeProtection;
// import com.electromagnetism.integration.cee.device.NativeRadioLinks;
import com.electromagnetism.integration.cee.device.UnloadedDeviceGeometry;
import com.electromagnetism.integration.cee.train.NativeTrains;
import com.electromagnetism.integration.cee.wire.CeeWireIdentity;
import com.electromagnetism.integration.cee.wire.NativeConductors;

import com.electromagnetism.simulation.*;
// import com.electromagnetism.content.instruments.AntennaDevice;
import com.george_vi.electroenergetics.content.railway_electrification.pantograph.PantographBlockEntity;
import com.george_vi.electroenergetics.content.railway_electrification.pantograph.PantographDevice;
import com.george_vi.electroenergetics.content.railway_electrification.third_rail.RailContactShoeBlockEntity;
import com.george_vi.electroenergetics.content.railway_electrification.third_rail.RailContactShoeDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.*;
import com.george_vi.electroenergetics.simulation.infrastructure.*;
import java.nio.charset.StandardCharsets;
import java.util.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

import static com.electromagnetism.integration.cee.BranchIds.branchId;

final class NativeWorldCapture {
    private final SimulationFaultLog faults=new SimulationFaultLog();
    private final Map<DeviceId,SimulationFaultLog> deviceFaults=new HashMap<>();
    private final Map<UUID,SimulatedDevice> devicesByBranch=new HashMap<>();
    private final Map<UUID,InWorldNodeConnection> wiresByBranch=new HashMap<>();
    private final Map<SimulatedDevice,List<SimulatedDevice>> damageAssemblies=new IdentityHashMap<>();
    private final Set<UUID> protectiveFuses=new HashSet<>();
    private Set<UUID> catenaryBranches=Set.of();
    final RetainedDeviceCircuits retainedCircuits = new RetainedDeviceCircuits();
    private final ConductorCircuitIndex conductorIndex = new ConductorCircuitIndex();
    private final DeviceCircuitIndex deviceIndex = new DeviceCircuitIndex();
    private SimulationCoordinator.Frame staticCircuit, sampledCircuit;
    private NativeConductors.Capture staticConductors;
    private boolean staticEarth;
    private static final Comparator<DeviceInput> DEVICE_ORDER=Comparator.comparing((DeviceInput d)->d.id().instance())
            .thenComparingLong(d->d.id().generation());
    private static final Comparator<Branch> BRANCH_ORDER=Comparator.comparing(Branch::id);
    private List<DeviceInput> environmentalDevices = List.of();
    private List<Branch> environmentalBranches = List.of();
    private List<java.util.function.BooleanSupplier> settings = List.of();
    private final WorldDeviceIndex worldDevices = new WorldDeviceIndex();

    private long captureTick=Long.MIN_VALUE;
    private double captureTime;
    private Map<InWorldNode,PortId> nodePorts=Map.of();
    private final InfrastructureSavedData infrastructure;
    private final NativePanels panels;
    private final NativeAlternators alternators;
    // private final NativeRadioLinks radioLinks;
    private final NativeEnvironment environment;
    private final NativeTrains trains;
    private final java.util.function.DoubleSupplier targetTime;
    private final java.util.function.Supplier<SimulationCoordinator.Frame> previous;
    NativeWorldCapture(InfrastructureSavedData infrastructure,NativePanels panels,NativeAlternators alternators,/*NativeRadioLinks radioLinks,*/NativeEnvironment environment,NativeTrains trains,java.util.function.DoubleSupplier targetTime,java.util.function.Supplier<SimulationCoordinator.Frame> previous) {
        this.infrastructure=infrastructure;
        this.panels=panels;
        this.alternators=alternators;
        // this.radioLinks=radioLinks;
        this.environment=environment;
        this.trains=trains;
        this.targetTime=targetTime;
        this.previous=previous;
    }
    Map<UUID,InWorldNodeConnection> wires(){return wiresByBranch;}
    Map<InWorldNode,PortId> nodePorts(){return nodePorts;}
    double inputTime(){return captureTime;}
    @jdk.jfr.Name("electromagnetism.WorldCapture")
    @jdk.jfr.Label("Electrical world input capture")
    static final class CaptureTiming extends jdk.jfr.Event {
        long tick;
        @jdk.jfr.Timespan long devices;
        @jdk.jfr.Timespan long alternators;
        // @jdk.jfr.Timespan long radio;
        @jdk.jfr.Timespan long wires;
    }

    public SimulationCoordinator.Frame capture() {
        try { return currentFrame(); }
        catch(IllegalArgumentException | IllegalStateException invalid) {
            faults.report("Capturing electrical world "+infrastructure.level.dimension().location(),new Diagnostic(Status.REJECTED,invalid.getMessage()),invalid);
            staticCircuit=null;
            nodePorts=Map.of();
            return new SimulationCoordinator.Frame(List.of(),List.of(),List.of("Invalid world input: "+invalid.getMessage()),RemovalDisposition.REJECT_ENERGIZED);
        }
    }

    private SimulationCoordinator.Frame currentFrame() {
        if(captureTick!=infrastructure.level.getGameTime()){
            captureTick=infrastructure.level.getGameTime();
            captureTime=targetTime.getAsDouble();
        }
        synchronizeDevices();
        return sampleFrame();
    }

    WorldDeviceIndex synchronizeDevices() {
        var changes = CircuitChanges.take(infrastructure.level);
        worldDevices.synchronize(infrastructure,changes);
        if (changes != null) {
            deviceIndex.invalidate(changes);
            conductorIndex.changed(changes);
            staticCircuit = null;
        }
        return worldDevices;
    }

    private SimulationCoordinator.Frame sampleFrame() {
        if (staticCircuit != null && infrastructure.deviceSD.devicesToAddSable.isEmpty()
                && !trains.requiresCapture(infrastructure)
                && settings.stream().allMatch(java.util.function.BooleanSupplier::getAsBoolean)) {
            environment.prepareContacts(infrastructure);
            if (!CircuitChanges.pending(infrastructure.level)) return sampleEnvironment();
        }
        staticCircuit = null;
        var event=new CaptureTiming();
        event.tick=infrastructure.level.getGameTime();
        event.begin();
        try{var frame=captureChecked(event);if(frame.blockers().isEmpty())alternators.completeCapture();faults.recovered();return frame;}
        finally {event.commit();}
    }
    private SimulationCoordinator.Frame sampleEnvironment() {
        var devices = new ArrayList<DeviceInput>();
        var branches = new ArrayList<Branch>();
        var ids = new HashSet<DeviceId>();
        if (staticEarth) ids.add(NativeEnvironment.earth(infrastructure).device());
        environment.capture(infrastructure,nodePorts,ids,devices,branches,captureTime);
        environment.captureWireBodies(infrastructure,staticConductors,devices,branches);
        var effects = environment.recipients();
        devices.sort(DEVICE_ORDER);
        branches.sort(BRANCH_ORDER);
        if (devices.equals(environmentalDevices) && branches.equals(environmentalBranches)
                && effects.equals(sampledCircuit.recipients().effects())) return sampledCircuit;
        environmentalDevices = List.copyOf(devices);
        environmentalBranches = List.copyOf(branches);
        var r = staticCircuit.recipients();
        sampledCircuit = new SimulationCoordinator.Frame(
                merge(staticCircuit.devices(), environmentalDevices, DEVICE_ORDER),
                merge(staticCircuit.branches(), environmentalBranches, BRANCH_ORDER),staticCircuit.blockers(),
                staticCircuit.removalDisposition(),staticCircuit.waveforms(),new WorldRecipients(r.positions(),r.branches(),
                r.assemblies(),r.damageGroups(),r.mechanicalNetworks(),effects,r.blockers(),r.wires()));
        return sampledCircuit;
    }

    private static <T> List<T> merge(List<T> fixed, List<T> environment, Comparator<T> order) {
        var result = new ArrayList<T>(fixed.size() + environment.size());
        int a = 0, b = 0;
        while (a < fixed.size() && b < environment.size()) {
            int comparison=order.compare(fixed.get(a),environment.get(b));
            if (comparison==0) throw new IllegalArgumentException("Duplicate static and environmental circuit identity");
            if (comparison<0) result.add(fixed.get(a++));
            else result.add(environment.get(b++));
        }
        result.addAll(fixed.subList(a, fixed.size()));
        result.addAll(environment.subList(b, environment.size()));
        return result;
    }

    private SimulationCoordinator.Frame captureChecked(CaptureTiming event) {
        boolean profile=event.isEnabled();
        long phase=profile?System.nanoTime():0L;
        if(!infrastructure.deviceSD.devicesToAddSable.isEmpty())return new SimulationCoordinator.Frame(List.of(),List.of(),List.of("Pending Sable ownership handoff: "+((NativeSableTransfers)infrastructure.deviceSD).electromagnetism$transferProblem()),RemovalDisposition.REJECT_ENERGIZED);
        var descriptors=new ArrayList<DeviceInput>();var branches=new ArrayList<Branch>();var blockers=new ArrayList<String>();
        var ownedBlockers=new HashMap<DeviceId,List<String>>();
        var registeredDevices=worldDevices.registered();
        panels.begin();
        var loadedDevices=worldDevices.loaded();
        alternators.begin(infrastructure,loadedDevices);
        var waveforms=new ArrayList<WaveformChannel>();
        var ports=new HashMap<InWorldNode,PortId>();var identities=new HashSet<DeviceId>();
        devicesByBranch.clear();wiresByBranch.clear();damageAssemblies.clear();protectiveFuses.clear();
        var watchedChunks = new HashSet<Long>();
        for (var device : registeredDevices) watchedChunks.add(net.minecraft.world.level.ChunkPos.asLong(device.pos));
        var context=new NativeCaptureContext(infrastructure,panels,alternators,devicesByBranch,damageAssemblies,protectiveFuses,captureTime,descriptors,branches,waveforms,ports,identities);
        var deviceCapture=new NativeDeviceCapture(context);
        // var antennas = new ArrayList<AntennaDevice>();
        var physicalOwners=worldDevices.owners();
        var sampledDevices=deviceIndex.appendFixed(worldDevices,context) ? worldDevices.sampled() : registeredDevices;
        for(SimulatedDevice device:sampledDevices) {
            if(!(device instanceof CeeDeviceIdentity identity)) {
                // Use the temporary identity only to locate this blocked capture. Persistent state
                // and effect delivery require an actual device identity.
                var key=UUID.nameUUIDFromBytes(("unidentified-port/"+device.pos.asLong()).getBytes(StandardCharsets.UTF_8));
                var placeholder=new DeviceId(key,0);
                ownedBlockers.put(placeholder,List.of("Missing identity: "+device.type.id()+" at "+device.pos));
                for(var node:infrastructure.getNodesAt(device.pos))
                    ports.put(node.node,new PortId(placeholder,node.node.id()));
                continue;
            }
            var id=identity.electromagnetism$nativeIdentity();
            if(!identity.electromagnetism$identityProblem().isEmpty() || !identities.add(id)) {
                ownedBlockers.put(id,List.of("Invalid/duplicate identity: "+device.pos+" "+identity.electromagnetism$identityProblem()));
                for(var node:infrastructure.getNodesAt(device.pos))ports.put(node.node,new PortId(id,node.node.id()));
                continue;
            }
            if(!infrastructure.level.isLoaded(device.pos) && !NativeDeviceCapture.canRunDetached(device)) {
                if (RetainedDeviceCircuits.retains(device) && retainedCircuits.restoreInto(context,device,id,physicalOwners)) continue;
                ownedBlockers.put(id,List.of("Unloaded physical owner: "+device.type.id()+" at "+device.pos));retainPorts(id,device,descriptors,ports);continue;
            }
            try {
                if (RetainedDeviceCircuits.retains(device)) retainedCircuits.capture(context,device,id);
                else deviceIndex.capture(deviceCapture,context,device,id);
                // if (device instanceof AntennaDevice antenna) antennas.add(antenna);
                deviceFaults.remove(id);
            } catch(IllegalArgumentException | IllegalStateException invalid) {
                // A paired winding can straddle a chunk boundary. Reuse its last validated
                // assembly only while the recorded counterparts still have their identities.
                if(invalid instanceof UnloadedDeviceGeometry
                        && retainedCircuits.restoreInto(context,device,id,physicalOwners)) continue;
                deviceFaults.computeIfAbsent(id,key->new SimulationFaultLog()).report(
                        "Capturing "+device.type.id()+" at "+device.pos+" in "+infrastructure.level.dimension().location(),
                        new Diagnostic(Status.REJECTED,invalid.getMessage()),invalid);
                ownedBlockers.put(id,List.of("Invalid device input at "+device.pos+": "+invalid.getMessage()));
                retainPorts(id,device,descriptors,ports);
            }
        }
        // Join each supply rail across adjacent factory light segments through a finite contact
        // resistance.
        retainedCircuits.retain(identities);
        deviceIndex.retain(identities);
        deviceFaults.keySet().retainAll(identities);
        for(var device:worldDevices.lights()) {
            var light=(com.electromagnetism.content.lighting.factory.FactoryLightDevice)device;
            var axis=light.railAxis();
            if(axis==null) {
                ownedBlockers.put(((CeeDeviceIdentity)device).electromagnetism$nativeIdentity(),List.of("Missing factory rail orientation at "+device.pos));
                continue;
            }
            var neighbour=infrastructure.deviceSD.getDevice(device.pos.relative(net.minecraft.core.Direction.fromAxisAndDirection(axis,net.minecraft.core.Direction.AxisDirection.POSITIVE)));
            if(!(neighbour instanceof com.electromagnetism.content.lighting.factory.FactoryLightDevice other) || other.railAxis()!=axis)continue;
            for(int terminal=0;terminal<2;terminal++) {
                var a=ports.get(new InWorldNode(terminal,device.pos));var b=ports.get(new InWorldNode(terminal,neighbour.pos));
                if(a==null || b==null) {
                    var reason=List.of("Factory rail owner unloaded: "+device.pos);
                    if(device instanceof CeeDeviceIdentity id)ownedBlockers.put(id.electromagnetism$nativeIdentity(),reason);
                    if(neighbour instanceof CeeDeviceIdentity id)ownedBlockers.put(id.electromagnetism$nativeIdentity(),reason);
                    continue;
                }
                UUID one=a.device().instance(),two=b.device().instance();
                String key=one.compareTo(two)<0?one+"/"+two:two+"/"+one;
                UUID link=UUID.nameUUIDFromBytes(("factory-rail/"+key+"/"+terminal).getBytes(StandardCharsets.UTF_8));
                branches.add(new Branch(link,a,b,"resistor",Map.of("resistanceOhms",0.001)));
            }
        }
        if(profile){long now=System.nanoTime();event.devices=now-phase;phase=now;}
        alternators.finishFields(loadedDevices,branches);
        if(profile){long now=System.nanoTime();event.alternators=now-phase;phase=now;}
        // radioLinks.capture(infrastructure,branches,antennas);
        // if(profile){long now=System.nanoTime();event.radio=now-phase;phase=now;}
        environment.prepareContacts(infrastructure);
        var stableTaps=environment.stableContactIds();
        stableTaps.putAll(trains.prepare(infrastructure));
        trains.collectMissingInputs(ownedBlockers);
        for(var device:worldDevices.collectors()) {
            if(device instanceof CeeDeviceIdentity owner && infrastructure.level.getBlockEntity(device.pos) instanceof com.electromagnetism.integration.cee.mixin.NativeContactAccess contact && contact.electromagnetism$attachedNode()!=null)
                stableTaps.put(contact.electromagnetism$attachedNode(),owner.electromagnetism$nativeIdentity().instance());
        }
        restoreUnloadedEndpoints(ports,identities,descriptors);
        var conductors=conductorIndex.capture(infrastructure,ports,identities,descriptors,branches,wiresByBranch,stableTaps,ownedBlockers);
        if(profile)event.wires=System.nanoTime()-phase;
        trains.capture(infrastructure,conductors,ports,descriptors,branches,identities,worldDevices.railDevices());
        catenaryBranches=conductors.catenary();
        for(var contact:worldDevices.collectors()) {
            if(!(contact instanceof CeeDeviceIdentity identity))continue;
            Node attached = null;
            if (contact instanceof PantographDevice && infrastructure.level.getBlockEntity(contact.pos) instanceof PantographBlockEntity pantograph)
                attached = ((com.electromagnetism.integration.cee.mixin.NativeContactAccess) pantograph).electromagnetism$attachedNode();
            else if (contact instanceof RailContactShoeDevice && infrastructure.level.getBlockEntity(contact.pos) instanceof RailContactShoeBlockEntity shoe)
                attached = ((com.electromagnetism.integration.cee.mixin.NativeContactAccess) shoe).electromagnetism$attachedNode();
            if(attached==null)continue;
            var target=attached instanceof InWorldNode node?ports.get(node):conductors.taps().get(attached);
            var origin=ports.get(new InWorldNode(0,contact.pos));
            if(target==null || origin==null) {
                var reason=List.of("Unresolved current-collection contact at "+contact.pos);
                ownedBlockers.put(identity.electromagnetism$nativeIdentity(),reason);
                if(target!=null)ownedBlockers.put(target.device(),reason);
                continue;
            }
            UUID branch=branchId(contact,"main");branches.add(new Branch(branch,origin,target,"thermal_fuse",thermal(0.01,1,0.1,393.15)));devicesByBranch.put(branch,contact);
        }
        for (var node : ports.keySet()) watchedChunks.add(net.minecraft.world.level.ChunkPos.asLong(node.sourcePos()));
        CircuitChanges.watchChunks(infrastructure.level,watchedChunks);
        nodePorts=Map.copyOf(ports);
        int beforeEnvironment = branches.size(), beforeEnvironmentalDevices = descriptors.size();
        environment.capture(infrastructure,ports,identities,descriptors,branches,captureTime);
        environment.captureWireBodies(infrastructure,conductors,descriptors,branches);
        environmentalDevices = descriptors.subList(beforeEnvironmentalDevices,descriptors.size()).stream().sorted(DEVICE_ORDER).toList();
        environmentalBranches = branches.subList(beforeEnvironment,branches.size()).stream().sorted(BRANCH_ORDER).toList();
        for(var branch:branches)if(branch.model().equals("thermal_fuse") && !panels.owns(branch.id()) && !wiresByBranch.containsKey(branch.id())) {
            var owner=devicesByBranch.get(branch.id());
            if(owner==null)owner=physicalOwners.get(branch.positive().device());
            if(owner==null)ownedBlockers.put(branch.positive().device(),List.of("Missing protection consumer: "+branch.id()));
            else devicesByBranch.putIfAbsent(branch.id(),owner);
        }
        // Resolve damage against the actual recipient. Fuses still operate when general component
        // damage is disabled.
        branches.replaceAll(branch->{
            if(wiresByBranch.containsKey(branch.id()))
                return NativeProtection.destructive(branch,com.george_vi.electroenergetics.config.CEEConfigs.server().wiresBreak.get());
            var owner=devicesByBranch.get(branch.id());
            if (owner instanceof com.electromagnetism.content.electronics.PowerChokeDevice
                    || (owner != null && owner.type == com.electromagnetism.registry.ModDeviceTypes.AC_MOTOR_TERMINALS.get()))
                return NativeProtection.destructive(branch, com.electromagnetism.config.ModConfigs.server().componentDamage.get());
            if(owner!=null && !protectiveFuses.contains(branch.id()) && owner.type.id().getNamespace().equals("electroenergetics")
                    && !(owner instanceof com.george_vi.electroenergetics.content.fuse.FuseDevice))
                return NativeProtection.destructive(branch,com.george_vi.electroenergetics.config.CEEConfigs.server().componentDamage.get());
            return branch;
        });
        descriptors.sort(DEVICE_ORDER);branches.sort(BRANCH_ORDER);Collections.sort(blockers);
        waveforms.sort(Comparator.comparing(WaveformChannel::channel));
        var positions=new HashMap<DeviceId,Long>();var recipients=new HashMap<UUID,DeviceId>();
        var networks=worldDevices.mechanicalNetworks(infrastructure);
        var groups=new HashMap<DeviceId,List<DeviceId>>();
        physicalOwners.forEach((id,device) -> positions.put(id,device.pos.asLong()));
        devicesByBranch.forEach((branch,device)->recipients.put(branch,((CeeDeviceIdentity)device).electromagnetism$nativeIdentity()));
        damageAssemblies.forEach((device,members)->groups.put(((CeeDeviceIdentity)device).electromagnetism$nativeIdentity(),members.stream().map(d->((CeeDeviceIdentity)d).electromagnetism$nativeIdentity()).toList()));
        for(var branch:branches)if(panels.owns(branch.id()) && physicalOwners.containsKey(branch.positive().device()))recipients.putIfAbsent(branch.id(),branch.positive().device());
        var wires=new HashMap<UUID,WorldRecipients.Wire>();
        wiresByBranch.forEach((id,wire)->wires.put(id,new WorldRecipients.Wire(wire.node1().sourcePos().asLong(),wire.node1().id(),wire.node2().sourcePos().asLong(),wire.node2().id(),catenaryBranches.contains(id))));
        alternators.locate(positions,networks);
        var frame = new SimulationCoordinator.Frame(descriptors,branches,blockers,RemovalDisposition.EXPORT_STORED_ENERGY,waveforms,
                new WorldRecipients(positions,recipients,alternators.recipients(),groups,networks,environment.recipients(),ownedBlockers,wires));
        if (ownedBlockers.isEmpty() && blockers.isEmpty()
                && infrastructure.getDynamicNodes().isEmpty() && networks.isEmpty()
                && !trains.requiresCapture(infrastructure)
                && worldDevices.autonomous()) {
            settings = registeredDevices.stream().map(NativeDeviceCapture::watchSettings).filter(Objects::nonNull).toList();
            staticConductors = conductors;
            var baseDevices = new ArrayList<>(frame.devices());
            baseDevices.removeAll(environmentalDevices);
            var earth = NativeEnvironment.earth(infrastructure).device();
            staticEarth = baseDevices.stream().anyMatch(d -> d.id().equals(earth));
            var baseBranches = new ArrayList<>(frame.branches());
            baseBranches.removeAll(environmentalBranches);
            staticCircuit = new SimulationCoordinator.Frame(baseDevices,baseBranches,blockers,frame.removalDisposition(),
                    waveforms,frame.recipients());
            sampledCircuit = frame;
        }
        return frame;
    }
    private void restoreUnloadedEndpoints(Map<InWorldNode,PortId> ports, Set<DeviceId> identities, List<DeviceInput> devices) {
        var prior = previous.get();
        if (prior == null || prior.recipients().wires().isEmpty()) return;
        for (var branch : prior.branches()) {
            var address = prior.recipients().wires().get(branch.id());
            if (address == null) continue;
            var a = new InWorldNode(address.firstTerminal(),net.minecraft.core.BlockPos.of(address.firstPosition()));
            var b = new InWorldNode(address.secondTerminal(),net.minecraft.core.BlockPos.of(address.secondPosition()));
            if (infrastructure.level.isLoaded(a.sourcePos()) && infrastructure.level.isLoaded(b.sourcePos())) continue;
            var geometry = infrastructure.wireSimulationState.getConnection(new InWorldNodeConnection(a,b));
            if (geometry == null || !(geometry.wireData instanceof CeeWireIdentity identity)
                    || !identity.electromagnetism$wireIdentity().equals(branch.id())) continue;
            restoreEndpoint(prior,a,branch.positive(),ports,identities,devices);
            restoreEndpoint(prior,b,branch.negative(),ports,identities,devices);
        }
    }

    private void restoreEndpoint(SimulationCoordinator.Frame prior, InWorldNode node, PortId port,
                                Map<InWorldNode,PortId> ports, Set<DeviceId> identities,List<DeviceInput> devices) {
        if (node.id()!=0 || port.terminal()!=0 || infrastructure.level.isLoaded(node.sourcePos()) || ports.containsKey(node)
                || prior.recipients().positions().containsKey(port.device())) return;
        if (identities.add(port.device())) {
            ports.put(node,port);
            devices.add(new DeviceInput(port.device(),"ports",List.of(port),Map.of()));
        }
    }

    private void retainPorts(DeviceId id,SimulatedDevice device,List<DeviceInput> descriptors,Map<InWorldNode,PortId> ports) {
        var latest=previous.get();
        if(latest==null)return;
        latest.devices().stream().filter(d->d.id().equals(id)).findFirst().ifPresent(old->{
            descriptors.removeIf(d->d.id().equals(id));descriptors.add(old);
            old.ports().forEach(port->ports.put(new InWorldNode(port.terminal(),device.pos),port));
        });
    }
    private static Map<String,Double> thermal(double resistance,double capacity,double conductance,double trip) {
        return NativeProtection.thermal(resistance,capacity,conductance,trip);
    }
}
