package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.CeeDeviceIdentity;
import com.electromagnetism.integration.cee.CeeSimulationAccess;
import com.electromagnetism.integration.cee.device.NativeAlternators;
import com.electromagnetism.integration.cee.device.NativeConverterBoundary;
import com.electromagnetism.integration.cee.device.NativeFuseHolder;
import com.electromagnetism.integration.cee.device.NativeLamp;
import com.electromagnetism.integration.cee.device.NativeMotorBoundary;
import com.electromagnetism.integration.cee.device.NativePanels;
import com.electromagnetism.integration.cee.device.NativePumpBoundary;
import com.electromagnetism.integration.cee.device.NativeRotorBoundary;
import com.electromagnetism.integration.cee.display.NativeBulbDisplay;
import com.electromagnetism.integration.cee.display.NativeBuzzerDisplay;
import com.electromagnetism.integration.cee.display.NativeCellDisplay;
import com.electromagnetism.integration.cee.display.NativeEnergyDisplay;
import com.electromagnetism.integration.cee.display.NativeFrequencyDisplay;
import com.electromagnetism.integration.cee.display.NativeGauge;
import com.electromagnetism.integration.cee.display.NativeHeaterDisplay;
import com.electromagnetism.integration.cee.display.NativeHvDisplay;
import com.electromagnetism.integration.cee.display.NativeIndicatorDisplay;
import com.electromagnetism.integration.cee.display.NativeRegulatorDisplay;
import com.electromagnetism.integration.cee.display.NativeSynchroscopeDisplay;
import com.electromagnetism.integration.cee.display.NativeTransformerDisplay;
import com.electromagnetism.integration.cee.train.NativeTrains;
import com.electromagnetism.integration.cee.wire.NativeConductors;

import com.electromagnetism.simulation.*;
import com.electromagnetism.integration.cee.display.RmsDisplayWindow;
import com.electromagnetism.content.electromechanics.AcMotorBlockEntity;
import com.electromagnetism.content.thermal.heater.HeatingCoilDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.*;
import com.george_vi.electroenergetics.simulation.infrastructure.*;
import net.minecraft.nbt.*;
import java.util.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;


final class NativeWorldDelivery implements SimulationCoordinator.DeliverySink {
    private final InfrastructureSavedData infrastructure;
    private final NativeWorldCapture inputs;
    private final NativePanels panels;
    private final NativeAlternators alternators;
    private final NativeEnvironment environment;
    private final NativeTrains trains;
    private final Map<UUID,InWorldNodeConnection> wiresByBranch;
    private final java.util.function.Supplier<SimulationCoordinator.Frame> capture;
    private final Map<UUID,Reading> readings=new HashMap<>();
    private final Map<WaveformChannel,Reading> meterReadings=new HashMap<>();
    Optional<Reading> meterReading(WaveformChannel channel) { return Optional.ofNullable(meterReadings.get(channel)); }
    final List<CeeSimulationAccess.ProtectionDelivery> tickEvents = new ArrayList<>();
    private record EventKey(UUID session,UUID event) {}
    private record Confirmation(Revision revision,double time,EffectOutcome outcome) {}
    private final Map<EventKey,Confirmation> confirmedEvents=new HashMap<>();
    private final DeferredCircuitEffects deferredEffects;
    private long worldMutations;
    long worldMutations(){return worldMutations;}
    NativeWorldDelivery(InfrastructureSavedData infrastructure,NativePanels panels,NativeAlternators alternators,NativeEnvironment environment,NativeTrains trains,NativeWorldCapture inputs,DeferredCircuitEffects deferredEffects,java.util.function.Supplier<SimulationCoordinator.Frame> capture) {
        this.infrastructure=infrastructure;
        this.panels=panels;
        this.alternators=alternators;
        this.environment=environment;
        this.trains=trains;
        this.inputs=inputs;
        this.wiresByBranch=inputs.wires();
        this.deferredEffects=deferredEffects;
        this.capture=capture;
    }
    Optional<Reading> reading(UUID branch){return Optional.ofNullable(readings.get(branch));}
    private final Map<UUID,RmsDisplayWindow> displayWindows = new HashMap<>();
    private RmsDisplayWindow.Sample displaySample(Reading reading) {
        return displayWindows.computeIfAbsent(reading.branch(), id -> new RmsDisplayWindow()).accept(reading);
    }
    OptionalDouble displayCurrent(UUID branch) {
        var window = displayWindows.get(branch);
        return window == null || window.sample() == null || !readings.containsKey(branch)
                ? OptionalDouble.empty() : OptionalDouble.of(window.sample().current());
    }
    void clear(){meterReadings.clear();readings.clear();displayWindows.clear();}
    void invalidateFaultedRecipients(SimulationCoordinator.Frame latest,Set<DeviceId> faulted) {
        invalidateMembers(latest,faulted,true,true);
    }
    void invalidateElectrical(SimulationCoordinator.Frame latest,Set<DeviceId> members) {
        invalidateMembers(latest,members,false,false);
    }
    private void invalidateMembers(SimulationCoordinator.Frame latest,Set<DeviceId> faulted,boolean clearInstrumentHistory,boolean revokeMechanical) {
        if(faulted.isEmpty())return;
        if(revokeMechanical && latest!=null)for(var assembly:latest.recipients().assemblies())if(faulted.contains(new DeviceId(assembly.identity(),0))) {
            for(UUID member:assembly.members()) {
                Long position=latest.recipients().positions().get(new DeviceId(member,0));
                if(position!=null && infrastructure.level.isLoaded(net.minecraft.core.BlockPos.of(position)) && infrastructure.level.getBlockEntity(net.minecraft.core.BlockPos.of(position)) instanceof NativeRotorBoundary rotor
                        && rotor.electromagnetism$rotorIdentity().equals(member))rotor.electromagnetism$torque(0, 1, false);
            }
        }
        clearReadings(latest,faulted);
        panels.invalidate(faulted);
        invalidateDevices(clearInstrumentHistory,revokeMechanical,faulted);
        trains.invalidate(faulted);
    }
    private void clearReadings(SimulationCoordinator.Frame latest,Set<DeviceId> faulted) {
        if(latest!=null)latest.recipients().branches().forEach((branch,owner)->{if(faulted.contains(owner))readings.remove(branch);});
        if(latest!=null)for(var branch:latest.branches())
            if(faulted.contains(branch.positive().device()))readings.remove(branch.id());
        meterReadings.keySet().removeIf(c -> faulted.contains(c.positive().device()) || faulted.contains(c.negative().device()));
        displayWindows.keySet().retainAll(readings.keySet());
    }
    void invalidateForFrame(SimulationCoordinator.Frame latest,SimulationCoordinator.Frame frame) {
        boolean changedBindings=!SimulationCoordinator.sameBindings(frame,latest)
                || latest==null || !frame.waveforms().equals(latest.waveforms());
        if(latest!=null)for(var channel:latest.waveforms())
            if(channel.voltmeter() && !frame.waveforms().contains(channel))meterReadings.remove(channel);
        alternators.revokeChanged(infrastructure,latest,frame);
        if(latest!=null)for(var entry:latest.recipients().mechanicalNetworks().entrySet()) {
            var id=entry.getKey();
            if(!Objects.equals(entry.getValue(),frame.recipients().mechanicalNetworks().get(id))) {
                var device=resolve(latest.recipients(),id);
                if(device!=null && infrastructure.level.getBlockEntity(device.pos) instanceof NativeMotorBoundary motor)motor.electromagnetism$motor(0,0,0,0,false);
                if(device!=null && infrastructure.level.getBlockEntity(device.pos) instanceof AcMotorBlockEntity motor)motor.stopElectricalDrive();
            }
        }
        // Preserve accepted observations across later input changes, including speed changes after
        // Create consumes motor output.
        if(changedBindings || !frame.blockers().equals(latest.blockers())
                || !frame.recipients().sameElectricalRecipients(latest.recipients())) {
            var changed=FaultDomainManager.changedBindings(latest,frame);
            if(latest!=null)clearReadings(latest,changed);
            invalidateMembers(frame,changed,changedBindings,false);
        }
    }
    private void invalidateDevices(boolean clearInstrumentHistory,boolean revokeMechanical,Set<DeviceId> faulted) {
        for(var device:infrastructure.deviceSD.getDevices()) {
            if(faulted!=null && (!(device instanceof CeeDeviceIdentity identity) || !faulted.contains(identity.electromagnetism$nativeIdentity())))continue;
            if(!infrastructure.level.getChunkSource().hasChunk(device.pos.getX()>>4,device.pos.getZ()>>4))continue;
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeConverterBoundary converter)converter.electromagnetism$displayPower(0);
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativePumpBoundary pump)pump.electromagnetism$displayPower(OptionalDouble.empty());
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeRegulatorDisplay regulator)regulator.electromagnetism$displayRegulator(0,0,0);
            if(infrastructure.level.getBlockEntity(device.pos) instanceof com.electromagnetism.content.electromechanics.excitation.ExcitationStatorBlockEntity field)field.nativeUnavailable();
            if(device instanceof NativeFuseHolder holder)holder.electromagnetism$slotsUnavailable();
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeCellDisplay cell)cell.electromagnetism$cellsUnavailable();
            if(revokeMechanical && infrastructure.level.getBlockEntity(device.pos) instanceof NativeMotorBoundary motor)motor.electromagnetism$motor(0,0,0,0,false);
            if(revokeMechanical && infrastructure.level.getBlockEntity(device.pos) instanceof AcMotorBlockEntity motor)motor.stopElectricalDrive();
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeHvDisplay hv)hv.electromagnetism$arc(0,false);
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeSynchroscopeDisplay sync)sync.electromagnetism$synchroscope(Double.NaN,false);
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeFrequencyDisplay frequency)frequency.electromagnetism$frequency(java.util.OptionalDouble.empty());
            if(device instanceof NativeLamp lamp)lamp.nativeUnavailable();
            else if(device instanceof HeatingCoilDevice heater)heater.nativeUnavailable();
            if(infrastructure.level.getBlockEntity(device.pos) instanceof com.electromagnetism.content.acoustics.bell.ElectricBellBlockEntity bell)bell.nativeUnavailable();
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeIndicatorDisplay indicator)indicator.electromagnetism$indicators(0,0,false);
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeBuzzerDisplay buzzer)buzzer.electromagnetism$buzzer(0,false);
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeBulbDisplay bulb)bulb.electromagnetism$setNativeLight(0,false);
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeHeaterDisplay heater)heater.electromagnetism$heatUnavailable();
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeGauge gauge)gauge.electromagnetism$gaugeUnavailable();
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeTransformerDisplay transformer)transformer.electromagnetism$transformerUnavailable();
            if(infrastructure.level.getBlockEntity(device.pos) instanceof NativeEnergyDisplay meter)meter.electromagnetism$energyUnavailable();
            // Invalidate instantaneous displays when an input boundary changes. Existing waveform
            // history and accepted audio remain usable.
            if(clearInstrumentHistory && infrastructure.level.getBlockEntity(device.pos) instanceof com.electromagnetism.content.instruments.InstrumentBlockEntity instrument)instrument.nativeUnavailable();
        }
    }
    private SimulatedDevice resolve(WorldRecipients recipients,DeviceId id) {
        Long position=recipients.positions().get(id);if(position==null)return null;
        var pos=net.minecraft.core.BlockPos.of(position);
        if(!infrastructure.level.isLoaded(pos))return null;
        var device=infrastructure.deviceSD.getDevice(pos);
        return device instanceof CeeDeviceIdentity identity && identity.electromagnetism$nativeIdentity().equals(id)?device:null;
    }
    @Override public DeliveryReceipt apply(SimulationCoordinator.Frame historical,SimulationCoordinator.Frame live,Observations observations,java.util.function.BiConsumer<List<UUID>,SimulationCoordinator.Frame> destroyed) {
        worldMutations++;
        var devicesByBranch=new HashMap<UUID,SimulatedDevice>();
        historical.recipients().branches().forEach((branch,id)->{if(!id.equals(live.recipients().branches().get(branch)))return;
            var device=resolve(historical.recipients(),id);if(device!=null)devicesByBranch.put(branch,device);});
        var wiresByBranch=new HashMap<UUID,InWorldNodeConnection>();
        historical.recipients().wires().forEach((id,target)->{
            if(target.equals(live.recipients().wires().get(id)) && this.wiresByBranch.containsKey(id))wiresByBranch.put(id,this.wiresByBranch.get(id));
        });
        var damageAssemblies=new IdentityHashMap<SimulatedDevice,List<SimulatedDevice>>();
        historical.recipients().damageGroups().forEach((owner,members)->{
            var device=resolve(historical.recipients(),owner);
            if(device!=null)damageAssemblies.put(device,members.stream().map(id->resolve(historical.recipients(),id)).filter(Objects::nonNull).toList());
        });
        var beforeEvents=observations.events().isEmpty()?List.<Branch>of():historical.branches();
        var currentBranches=live.branches().stream().map(Branch::id).collect(java.util.stream.Collectors.toSet());
        historical.recipients().wires().keySet().stream().filter(id->!wiresByBranch.containsKey(id)).forEach(currentBranches::remove);
        var settled=new ArrayList<EffectReceipt>();
        // Check all live recipients first so a missing consumer cannot leave a damage batch partly applied.
        if(!observations.events().isEmpty() && !live.blockers().isEmpty())
            throw new IllegalStateException("Cannot resolve protection targets: "+live.blockers());
        var boundary = observations.accepted();
        for (var event : observations.events()) {
            var receipt = confirmedEvents.get(new EventKey(boundary.revision().session(), event.id()));
            if (receipt != null) {
                if (receipt.revision() != null && (!receipt.revision().equals(boundary.revision())
                        || receipt.time() != boundary.end()))
                    throw new IllegalStateException("Saved world effect belongs to a different accepted boundary");
                continue;
            }
            if(!currentBranches.contains(event.branch()))continue; // The recipient bound at capture has been explicitly retired.
            if (trains.owns(event.branch())) continue;
            var owner=devicesByBranch.get(event.branch());
            if(owner==null && historical.recipients().branches().containsKey(event.branch()))continue; // The original instance was removed. Never deliver its effect to a replacement at the same position.
            if(event.action()!=EventAction.DAMAGE && !(owner instanceof com.george_vi.electroenergetics.content.relay.RelayDevice))
                throw new IllegalStateException("Missing relay event consumer: "+event.branch());
            if(event.action()==EventAction.DAMAGE && owner==null && !wiresByBranch.containsKey(event.branch()) && !panels.owns(event.branch()))
                throw new IllegalStateException("Missing protection event consumer: "+event.branch());
        }
        for (var channel : historical.waveforms()) {
            if (channel.voltmeter()) meterReadings.remove(channel);
        }
        var effects=new HashMap<>(historical.recipients().effects());
        effects.entrySet().removeIf(entry->!entry.getValue().equals(live.recipients().effects().get(entry.getKey())));
        environment.apply(infrastructure,observations,effects);
        devicesByBranch.values().removeIf(device->infrastructure.deviceSD.getDevice(device.pos)!=device);

        if(observations.accepted().end()>observations.accepted().start()) {
            historical.branches().forEach(b -> readings.remove(b.id()));
            for (var reading : observations.readings()) {
                if(reading.source()==ReadingSource.TERMINAL_DIFFERENCE) {
                    live.waveforms().stream().filter(c -> c.voltmeter() && c.channel().equals(reading.branch())
                            && historical.waveforms().contains(c)).findFirst().ifPresent(c -> meterReadings.put(c,reading));
                    continue;
                }
                if(!currentBranches.contains(reading.branch()))continue;
                panels.accept(reading,this::displaySample);
                if(wiresByBranch.containsKey(reading.branch()))displaySample(reading);
                readings.put(reading.branch(),reading);
                BranchDisplayDelivery.apply(infrastructure, devicesByBranch.get(reading.branch()), reading,
                        historical, damageAssemblies, this::displaySample);
            }
        }
        var devices = new HashSet<>(devicesByBranch.values());
        for (var device : devices) {
            if (infrastructure.deviceSD.getDevice(device.pos) != device) continue;
            DeviceDisplayDelivery.apply(infrastructure, device, readings, damageAssemblies,
                    this::displaySample, observations.accepted());
        }
        if (observations.accepted().end() > observations.accepted().start()) {
            for (var device : devices) {
                if (infrastructure.deviceSD.getDevice(device.pos) != device) continue;
                MotorDelivery.apply(infrastructure, device, readings, historical, live);
            }
            alternators.apply(infrastructure, historical, live, readings);
        }
        var mechanicalReadings = new HashMap<UUID, Reading>();
        for (var reading : observations.readings()) {
            if (reading.source() != ReadingSource.BRANCH || !currentBranches.contains(reading.branch())) continue;
            if (reading.torqueNewtonMetres().isPresent()
                    && !SimulationCoordinator.currentMechanicalBranch(live, historical, reading.branch())) continue;
            mechanicalReadings.put(reading.branch(), reading);
        }
        trains.apply(infrastructure, mechanicalReadings, boundary);
        for (var event : observations.events()) {
            var key = new EventKey(observations.accepted().revision().session(),event.id());
            var receipt = confirmedEvents.get(key);
            if (receipt == null) {
                var result=deliverEffect(key.session(),event,historical,currentBranches,wiresByBranch,devicesByBranch);
                receipt=new Confirmation(boundary.revision(),boundary.end(),result);
                confirmedEvents.put(key,receipt);
                tickEvents.add(new CeeSimulationAccess.ProtectionDelivery(key.session(),event,boundary.end(),result));
                infrastructure.setDirty();
            }
            var outcome=receipt.outcome();
            if (outcome != EffectOutcome.RETIRED) {
                readings.remove(event.branch());
                displayWindows.remove(event.branch());
            }
            settled.add(new EffectReceipt(event.id(),outcome));
        }
        if(!settled.isEmpty() || CircuitChanges.pending(infrastructure.level)) {
            var afterEffects=capture.get();
            if(!afterEffects.blockers().isEmpty())
                throw new IllegalStateException("Cannot verify topology after protection effects: "+afterEffects.blockers());
            var blocked = afterEffects.recipients().blockers();
            if (!blocked.isEmpty()) {
                for (var device : historical.devices()) {
                    var reasons = blocked.get(device.id());
                    if (reasons != null && !reasons.isEmpty())
                        throw new IllegalStateException("Cannot verify protected device " + device.id() + ": " + reasons);
                }
            }
            var remaining=afterEffects.branches().stream().map(Branch::id).collect(java.util.stream.Collectors.toSet());
            destroyed.accept(beforeEvents.stream().map(Branch::id).filter(id->!remaining.contains(id)).sorted().toList(),afterEffects);
        }
        infrastructure.setDirty();return new DeliveryReceipt(observations.accepted().revision(),observations.accepted().end(),settled);
    }
    private EffectOutcome deliverEffect(UUID session, ProtectionEvent event, SimulationCoordinator.Frame historical,
                                        Set<UUID> currentBranches, Map<UUID,InWorldNodeConnection> wiresByBranch,
                                        Map<UUID,SimulatedDevice> devicesByBranch) {
        if (currentBranches.contains(event.branch()) && trains.owns(event.branch()))
            return trains.deliver(event) ? EffectOutcome.DELIVERED : EffectOutcome.RETIRED;
        var staged=deferredEffects.settle(infrastructure,session,event,historical.recipients(),inputs);
        if (staged!=null) return staged;
        if(!currentBranches.contains(event.branch())){return EffectOutcome.RETIRED;}
        var wire=wiresByBranch.get(event.branch());var device=devicesByBranch.get(event.branch());
        if(historical.recipients().branches().containsKey(event.branch())
                && (device==null || !DeviceProtection.ownsBlock(infrastructure,device))) {
            return EffectOutcome.RETIRED;
        }
        if(event.action()!=EventAction.DAMAGE) {
            if(!(device instanceof com.george_vi.electroenergetics.content.relay.RelayDevice relay))throw new IllegalStateException("Missing relay event consumer");
            DeviceProtection.switchRelay(infrastructure,relay,event);
        }
        else if(wire!=null) {
            var target=historical.recipients().wires().get(event.branch());
            if(NativeConductors.stillOwns(infrastructure,wire,event.branch(),target.catenary())) {
                if(target.catenary())infrastructure.removeCatenary(wire.node1().sourcePos(),wire.node2().sourcePos());
                else infrastructure.removeConnection(wire);
            } else {return EffectOutcome.RETIRED;}
        }
        else if(panels.owns(event.branch())) {
            if(!panels.destroy(event.branch())){return EffectOutcome.RETIRED;}
        }
        else if(device!=null && infrastructure.deviceSD.getDevice(device.pos)==device) {
            if(DeviceProtection.appliesToPart(device)) {
                if(!DeviceProtection.apply(infrastructure,device,event)){return EffectOutcome.RETIRED;}
            }
            else DeviceProtection.destroy(infrastructure,device);
        }
        else {return EffectOutcome.RETIRED;}
        return EffectOutcome.DELIVERED;
    }

    void restoreEvents(ListTag events) {
        var restored=new HashMap<EventKey,Confirmation>();
        for(var value:events) {
            var tag=(CompoundTag)value;
            var key=new EventKey(tag.getUUID("Session"),tag.getUUID("Event"));
            var outcome=tag.contains("Outcome") ? EffectOutcome.valueOf(tag.getString("Outcome")) : EffectOutcome.LEGACY_SETTLED;
            Revision revision=null;
            if (tag.contains("Topology")) {
                if (!tag.contains("Parameters") || !tag.contains("Sequence") || !tag.contains("Time"))
                    throw new IllegalArgumentException("Incomplete saved protection boundary");
                revision=new Revision(key.session(),tag.getLong("Topology"),tag.getLong("Parameters"),tag.getLong("Sequence"));
            }
            if (restored.putIfAbsent(key,new Confirmation(revision,tag.getDouble("Time"),outcome))!=null) throw new IllegalArgumentException("Duplicate saved protection receipt");
        }
        confirmedEvents.clear();confirmedEvents.putAll(restored);
    }
    void retainPendingEvents(FaultDomainManager domains,Set<UUID> quarantined) {
        if(confirmedEvents.isEmpty())return;
        var pending=domains.pendingEvents();
        confirmedEvents.keySet().removeIf(key->!quarantined.contains(key.session()) && !pending.getOrDefault(key.session(),Set.of()).contains(key.event()));
    }
    ListTag saveEvents() {
        var events=new ListTag();
        confirmedEvents.forEach((key,receipt)->{
            var event=new CompoundTag();
            event.putString("Outcome",receipt.outcome().name());
            event.putUUID("Session",key.session());
            event.putUUID("Event",key.event());
            if (receipt.revision()!=null) {
                event.putLong("Topology",receipt.revision().topology());
                event.putLong("Parameters",receipt.revision().parameters());
                event.putLong("Sequence",receipt.revision().sequence());
                event.putDouble("Time",receipt.time());
            }
            events.add(event);
        });
        return events;
    }
}
