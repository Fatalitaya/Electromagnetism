package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.CeeSimulationAccess;
import com.electromagnetism.integration.cee.device.NativeAlternators;
import com.electromagnetism.integration.cee.device.NativeConverterBoundary;
import com.electromagnetism.integration.cee.device.NativePanels;
import com.electromagnetism.integration.cee.device.NativePumpBoundary;
import com.electromagnetism.integration.cee.device.NativeRadioLinks;
import com.electromagnetism.integration.cee.train.NativeTrains;

import com.electromagnetism.simulation.*;
import com.george_vi.electroenergetics.simulation.infrastructure.*;
import net.minecraft.nbt.*;
import java.util.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Capture CEE inputs and deliver accepted results on the world thread. */
public final class CeeNativeWorld implements AutoCloseable {
    private final InfrastructureSavedData infrastructure;
    private JniSimulationBackend backend;
    private FaultDomainManager coordinator;
    private CompoundTag retained;
    private Tag invalidRoot;
    private final ListTag quarantinedDomains=new ListTag();
    private final Set<UUID> quarantinedSessions=new HashSet<>();
    private Diagnostic failure;
    private final SimulationFaultLog faults=new SimulationFaultLog();
    private SimulationCoordinator.Frame latest;
    private final DeferredCircuitEffects deferredEffects = new DeferredCircuitEffects();
    private final NativeWorldCapture inputs;
    private final NativeWorldDelivery delivery;
    private boolean closed;
    // Restored sessions can own prepared equations before world interactions are valid.
    private boolean worldActive;
    private boolean firstRestoredTick;
    private final NativeWorldCommands commands=new NativeWorldCommands();
    private final NativePanels panels=new NativePanels();
    private final NativeAlternators alternators=new NativeAlternators();
    private final NativeRadioLinks radioLinks=new NativeRadioLinks();
    private final NativeEnvironment environment=new NativeEnvironment();
    private final NativeTrains trains=new NativeTrains();
    public CeeNativeWorld(InfrastructureSavedData infrastructure){
        this.infrastructure=infrastructure;
        inputs=new NativeWorldCapture(infrastructure,panels,alternators,radioLinks,environment,trains,()->infrastructure.level.getGameTime()*0.05,()->latest);
        delivery=new NativeWorldDelivery(infrastructure,panels,alternators,environment,trains,inputs,deferredEffects,this::capture);
    }
    public boolean exchangeEnergy(UUID branch,double joules,double maximumJoules,boolean commit){
        if (!worldActive || closed || failure != null || coordinator.deliveryBlocked()) return false;
        boolean result=coordinator.exchangeEnergy(capture(),branch,joules,maximumJoules,commit);
        if(result && commit){delivery.invalidateElectrical(latest,coordinator.membersForBranch(branch));infrastructure.setDirty();}
        return result;
    }

    public void prepareRestored() {
        if (retained != null) initialize();
    }

    private void initialize() {
        if(coordinator!=null || failure!=null || closed)return;
        long start = System.nanoTime();
        backend=JniSimulationBackend.adaptivePackaged();
        if(backend.availability().status()!=Status.READY) {
            failure=backend.availability();
            return;
        }
        try {
            coordinator=new FaultDomainManager(backend,null);
            if(retained!=null) {
                NativeWorldPersistence.restoreDomains(retained,coordinator,quarantinedDomains,quarantinedSessions);
                deferredEffects.restore(NativeWorldPersistence.records(retained, "DeferredEffects"));
                delivery.restoreEvents(NativeWorldPersistence.records(retained, "ConfirmedEvents"));
                alternators.restoreIdentities(NativeWorldPersistence.records(retained, "AssemblyIdentities"));
            }
            delivery.retainPendingEvents(coordinator,quarantinedSessions);
            var recorded=coordinator.lastRecordedFrame();
            latest=recorded;
            if(retained!=null)inputs.retainedCircuits.restore(NativeWorldPersistence.records(retained, "DeviceCircuits"),recorded);
        } catch(RuntimeException invalid) {
            coordinator=null;
            try {backend.close();}catch(RuntimeException cleanup){invalid.addSuppressed(cleanup);}
            backend=null;failure=new Diagnostic(Status.UNAVAILABLE,"Native world restore failed: "+invalid.getMessage());
            faults.report("Restoring electrical world "+infrastructure.level.dimension().location(),failure,invalid);
            return;
        }
        if (retained != null) {
            var log = com.mojang.logging.LogUtils.getLogger();
            log.info("Electrical restore dimension={} durationUs={} quarantined={}",
                    infrastructure.level.dimension().location(), (System.nanoTime() - start) / 1000, quarantinedDomains.size());
            var before = planStatistics();
            coordinator.prepareRestoredDomains();
            logPlanChanges("load", before);
            firstRestoredTick = true;
        }
    }

    private SimulationBackend.PlanStatistics planStatistics() {
        try {
            return backend.planStatistics();
        } catch (RuntimeException unavailable) {
            com.mojang.logging.LogUtils.getLogger().warn("Electrical plan statistics unavailable", unavailable);
            return null;
        }
    }

    private void logPlanChanges(String phase, SimulationBackend.PlanStatistics before) {
        if (before == null) return;
        var after = planStatistics();
        if (after == null) return;
        com.mojang.logging.LogUtils.getLogger().info(
                "Electrical plans dimension={} phase={} builds={} cacheHits={} cacheMisses={} cacheEvictions={} cacheBytes={}",
                infrastructure.level.dimension().location(), phase, after.planBuilds() - before.planBuilds(),
                after.hits() - before.hits(), after.misses() - before.misses(), after.evictions() - before.evictions(),
                after.chargedBytes());
    }

    public void restore(Tag raw) {
        if(coordinator!=null || retained!=null || invalidRoot!=null)throw new IllegalStateException("Native world already has an owner");
        if (!(raw instanceof CompoundTag tag)) {
            invalidRoot = raw.copy();
            failure = new Diagnostic(Status.UNAVAILABLE, "Malformed electrical world record, expected compound tag");
            faults.report("Restoring electrical world " + infrastructure.level.dimension().location(), failure,
                    new IllegalArgumentException(failure.reason()));
            return;
        }
        retained=tag.copy();
        try {
            if (!tag.contains("Environment", Tag.TAG_COMPOUND)) throw new IllegalArgumentException("Missing saved environment");
            environment.restore(tag.getCompound("Environment"));
        } catch(IllegalArgumentException | IllegalStateException invalid) {
            failure=new Diagnostic(Status.UNAVAILABLE,"Native environment restore failed: "+invalid.getMessage());
            faults.report("Restoring electrical environment "+infrastructure.level.dimension().location(),failure,invalid);
        }
    }
    public Diagnostic status(){return closed?new Diagnostic(Status.CLOSED,"Native world closed"):failure!=null?failure:coordinator==null?NativeSimulation.UNAVAILABLE:coordinator.status();}
    private long captureStartedNanos, captureToDeliveryNanos, captureNanos;
    public Optional<FaultDomainManager.TickReport> progress(){
        if(coordinator==null || closed)return Optional.empty();
        return Optional.of(coordinator.progress(captureToDeliveryNanos,captureNanos));
    }
    public OptionalDouble displayCurrent(UUID branch){return delivery.displayCurrent(branch);}
    public Optional<Reading> reading(UUID branch){return delivery.reading(branch);}

    public Optional<Reading> meterReading(net.minecraft.world.item.ItemStack stack) {
        var channel=com.electromagnetism.content.instruments.DualLeadVoltmeter.channel(stack,infrastructure.level,inputs.nodePorts());
        return channel==null ? Optional.empty() : delivery.meterReading(channel);
    }

    public PortId terminal(com.george_vi.electroenergetics.foundation.nodes.InWorldNode node) {
        return inputs.nodePorts().get(node);
    }

    public List<CeeSimulationAccess.ProtectionDelivery> protectionDeliveries() {
        return List.copyOf(delivery.tickEvents);
    }
    public Optional<UUID> solvingDomain(UUID branch) {
        return coordinator == null || closed ? Optional.empty() : coordinator.solvingDomain(branch);
    }

    public SimulationCoordinator.Frame capture(){
        long start=System.nanoTime();
        try {
            var frame=deferredEffects.electricalFrame(inputs.capture());
            var channels=new ArrayList<>(frame.waveforms());
            for(var player:infrastructure.level.players())for(var stack:player.getHandSlots()) {
                if(!(stack.getItem() instanceof com.electromagnetism.content.instruments.DualLeadVoltmeter))continue;
                var channel=com.electromagnetism.content.instruments.DualLeadVoltmeter.channel(stack,infrastructure.level,inputs.nodePorts());
                if(channel!=null && channels.size()<32 && !channels.contains(channel))channels.add(channel);
            }
            return channels.size()==frame.waveforms().size()?frame:new SimulationCoordinator.Frame(frame.devices(),
                    frame.branches(),frame.blockers(),frame.removalDisposition(),channels,frame.recipients());
        }
        finally {captureNanos+=System.nanoTime()-start;}
    }
    private long lastWorldTick=Long.MIN_VALUE;
    public void tick() {
        long worldTick=infrastructure.level.getGameTime();
        if(lastWorldTick==worldTick)return;
        lastWorldTick=worldTick;
        delivery.tickEvents.clear();
        var devices=inputs.synchronizeDevices();
        commands.tick(infrastructure.level,infrastructure.deviceSD,devices.commands());
        com.electromagnetism.content.instruments.AudioNetworking.tick(infrastructure.level,devices.microphones());
        initialize();if(coordinator==null || failure!=null || closed)return;
        worldActive = true;
        if (!coordinator.deliveryBlocked()) deferredEffects.deliverLoaded(infrastructure, coordinator, quarantinedSessions, inputs);
        captureNanos=0;
        captureStartedNanos=System.nanoTime();
        coordinator.beginWorldTick(worldTick,captureStartedNanos);
        var frame=capture();
        long mutations=delivery.worldMutations();
        if(coordinator.readyForDelivery())coordinator.resumeDelivery(frame,delivery);
        if (coordinator.deliveryBlocked()) {
            delivery.invalidateFaultedRecipients(frame, coordinator.faultedRecipients());
            infrastructure.setDirty();
            return;
        }
        if(exchangeExternalEffects() || mutations!=delivery.worldMutations())frame=capture();
        if(frame.blockers().isEmpty())try {
            if(environment.tickWeather(infrastructure,inputs.nodePorts(),inputs.inputTime()))frame=capture();
        } catch(IllegalArgumentException | IllegalStateException invalid) {
            faults.report("Capturing electrical weather "+infrastructure.level.dimension().location(),new Diagnostic(Status.REJECTED,invalid.getMessage()),invalid);
            frame=new SimulationCoordinator.Frame(List.of(),List.of(),List.of("Invalid weather input: "+invalid.getMessage()),RemovalDisposition.REJECT_ENERGIZED);
        }
        boolean changed=!frame.equals(latest);
        if(changed)delivery.invalidateForFrame(latest,frame);
        latest=frame;
        var before = firstRestoredTick ? planStatistics() : null;
        long solveStart = firstRestoredTick ? System.nanoTime() : 0;
        coordinator.tick(frame,delivery);
        if (firstRestoredTick) {
            firstRestoredTick = false;
            long elapsedMicros = (System.nanoTime() - solveStart) / 1000;
            com.mojang.logging.LogUtils.getLogger().info("First restored electrical tick dimension={} coordinatorUs={}",
                    infrastructure.level.dimension().location(), elapsedMicros);
            logPlanChanges("firstTick", before);
        }
        var faulted = coordinator.faultedRecipients();
        if (!faulted.isEmpty()) delivery.invalidateFaultedRecipients(frame,faulted);
        if (!coordinator.deliveryBlocked()) deferredEffects.deliverLoaded(infrastructure, coordinator, quarantinedSessions, inputs);
        captureToDeliveryNanos=System.nanoTime()-captureStartedNanos;
        infrastructure.setDirty();
    }
    public void endTick() {
        if(!worldActive || failure!=null || closed)return;
        var alreadyFaulted = coordinator.faultedRecipients();
        long mutations=delivery.worldMutations();
        var live=capture();
        if(!live.equals(latest))delivery.invalidateForFrame(latest,live);
        coordinator.endTick(live,delivery);
        exchangeExternalEffects();
        if(delivery.worldMutations()!=mutations)captureToDeliveryNanos=System.nanoTime()-captureStartedNanos;
        delivery.retainPendingEvents(coordinator,quarantinedSessions);
        var faulted=coordinator.faultedRecipients();
        if (delivery.worldMutations()==mutations) faulted.removeAll(alreadyFaulted);
        if(!faulted.isEmpty())delivery.invalidateFaultedRecipients(live,faulted);
    }
    private boolean exchangeExternalEffects() {
        // External handlers run at an idle, accepted boundary. A busy interval leaves this tick's
        // attempt available for later delivery.
        if (coordinator == null || coordinator.deliveryBlocked() || !coordinator.canExchangeEnergy()) return false;
        boolean touched=false;
        for(var device:inputs.synchronizeDevices().exchanges()) {
            if(!infrastructure.level.isLoaded(device.pos))continue;
            var entity=infrastructure.level.getBlockEntity(device.pos);
            if(entity instanceof NativePumpBoundary pump) {
                pump.electromagnetism$pump().tick(entity);
                touched=true;
            }
            if(entity instanceof com.george_vi.electroenergetics.content.converter.ConverterBlockEntity be && be instanceof NativeConverterBoundary converter) {
                converter.electromagnetism$converter().tick(be);
                touched=true;
            }
        }
        return touched;
    }
    public Tag save() {
        if (invalidRoot != null) return invalidRoot.copy();
        if(closed || !worldActive)return retained==null?null:retained.copy();
        if(failure!=null || coordinator==null || backend.availability().status()!=Status.READY)return retained==null?null:retained.copy();
        var saved=coordinator.checkpoint();
        if(saved.domains().isEmpty())return retained==null?null:retained.copy();
        delivery.retainPendingEvents(coordinator,quarantinedSessions);
        var tag=NativeWorldPersistence.encode(saved,environment.save(),alternators.saveIdentities(),delivery.saveEvents());
        tag.put("DeviceCircuits",inputs.retainedCircuits.save());
        tag.put("DeferredEffects",deferredEffects.save());
        tag.getList("Domains",Tag.TAG_COMPOUND).addAll(quarantinedDomains);
        retained=tag;return tag.copy();
    }
    @Override public void close() {
        if(closed)return;
        save();infrastructure.setDirty();infrastructure.level.getDataStorage().save();
        if(coordinator!=null)coordinator.close();if(backend!=null)backend.close();closed=true;delivery.clear();
    }
}
