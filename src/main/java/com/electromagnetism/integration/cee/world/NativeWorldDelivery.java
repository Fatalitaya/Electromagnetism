package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.CeeDeviceIdentity;
import com.electromagnetism.integration.cee.CeeSimulationAccess;
import com.electromagnetism.integration.cee.CeeWaveformConsumer;
import com.electromagnetism.integration.cee.NativeEnergyMeter;
import com.electromagnetism.integration.cee.device.NativeAlternators;
import com.electromagnetism.integration.cee.device.NativeConverterBoundary;
import com.electromagnetism.integration.cee.device.NativeCoreCooling;
import com.electromagnetism.integration.cee.device.NativeFluidPump;
import com.electromagnetism.integration.cee.device.NativeFuseHolder;
import com.electromagnetism.integration.cee.device.NativeInductionMotor;
import com.electromagnetism.integration.cee.device.NativeLamp;
import com.electromagnetism.integration.cee.device.NativeMotorBoundary;
import com.electromagnetism.integration.cee.device.NativePanels;
import com.electromagnetism.integration.cee.device.NativePumpBoundary;
import com.electromagnetism.integration.cee.device.NativeRotorBoundary;
import com.electromagnetism.integration.cee.device.NativeTransformerGeometry;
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
import com.electromagnetism.integration.cee.display.NativeThreePhaseReading;
import com.electromagnetism.integration.cee.display.NativeTransformerDisplay;
import com.electromagnetism.integration.cee.train.NativeTrains;
import com.electromagnetism.integration.cee.wire.NativeConductors;

import com.electromagnetism.simulation.*;
import com.electromagnetism.integration.cee.display.RmsDisplayWindow;
import com.electromagnetism.config.ModConfigs;
import com.electromagnetism.content.electromechanics.AcMotorBlockEntity;
import com.electromagnetism.content.thermal.heater.HeatingCoilDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.*;
import com.george_vi.electroenergetics.simulation.infrastructure.*;
import net.minecraft.nbt.*;
import java.util.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

import static com.electromagnetism.integration.cee.BranchIds.branchId;
import static com.electromagnetism.integration.cee.BranchIds.meterBranchId;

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
        trains.invalidate(infrastructure,faulted,revokeMechanical);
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
                || !frame.recipients().equals(latest.recipients())) {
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
        for(var channel:historical.waveforms())if(channel.voltmeter())meterReadings.remove(channel);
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
        for(var event:observations.events())if(!confirmedEvents.containsKey(new EventKey(observations.accepted().revision().session(),event.id()))) {
            if(!currentBranches.contains(event.branch()))continue; // The recipient bound at capture has been explicitly retired.
            var owner=devicesByBranch.get(event.branch());
            if(owner==null && historical.recipients().branches().containsKey(event.branch()))continue; // The original instance was removed. Never deliver its effect to a replacement at the same position.
            if(event.action()!=EventAction.DAMAGE && !(owner instanceof com.george_vi.electroenergetics.content.relay.RelayDevice))
                throw new IllegalStateException("Missing relay event consumer: "+event.branch());
            if(event.action()==EventAction.DAMAGE && owner==null && !wiresByBranch.containsKey(event.branch()) && !panels.owns(event.branch()))
                throw new IllegalStateException("Missing protection event consumer: "+event.branch());
        }
        var effects=new HashMap<>(historical.recipients().effects());
        effects.entrySet().removeIf(entry->!entry.getValue().equals(live.recipients().effects().get(entry.getKey())));
        environment.apply(infrastructure,observations,effects);
        devicesByBranch.values().removeIf(device->infrastructure.deviceSD.getDevice(device.pos)!=device);

        if(observations.accepted().end()>observations.accepted().start()) {
            historical.branches().forEach(b->readings.remove(b.id()));for(var reading:observations.readings()) {
                if(reading.source()==ReadingSource.TERMINAL_DIFFERENCE) {
                    live.waveforms().stream().filter(c -> c.voltmeter() && c.channel().equals(reading.branch())
                            && historical.waveforms().contains(c)).findFirst().ifPresent(c -> meterReadings.put(c,reading));
                    continue;
                }
                if(!currentBranches.contains(reading.branch()))continue;
                panels.accept(reading,this::displaySample);
                if(wiresByBranch.containsKey(reading.branch()))displaySample(reading);
                readings.put(reading.branch(),reading);
                var owner=devicesByBranch.get(reading.branch());
                if(owner instanceof com.george_vi.electroenergetics.content.transmission_distribution.hv_switch.HVSwitchDevice
                        && infrastructure.level.getBlockEntity(owner.pos) instanceof NativeHvDisplay hv)hv.electromagnetism$arc(reading.temperatureKelvin().orElse(0),reading.temperatureKelvin().isPresent());
                if(owner instanceof com.george_vi.electroenergetics.content.frequency_meter.FrequencyMeterDevice && infrastructure.level.getBlockEntity(owner.pos) instanceof NativeFrequencyDisplay frequency)frequency.electromagnetism$frequency(reading.frequency());
                if(owner instanceof com.george_vi.electroenergetics.content.transmission_distribution.sf6_breaker.SF6BreakerDevice breaker) {
                    boolean closed=historical.branches().stream().filter(branch->branch.id().equals(reading.branch())).findFirst().orElseThrow().parameters().get("ambientOhms")<1;
                    if(breaker.closed!=closed)com.george_vi.electroenergetics.CEESoundEvents.playOnServer(infrastructure.level,breaker.pos,com.george_vi.electroenergetics.CEESoundEvents.SF6_TRIP.get(),1,1);
                    breaker.closed=closed;
                    for(var member:damageAssemblies.getOrDefault(breaker,List.of())) {
                        if(member!=breaker && member instanceof com.george_vi.electroenergetics.content.transmission_distribution.sf6_breaker.SF6BreakerDevice other
                                && infrastructure.deviceSD.getDevice(other.pos)==other)other.closed=closed;
                    }
                }
                if(owner instanceof NativeFuseHolder holder)for(var slot:holder.electromagnetism$slots()) {
                    if(reading.branch().equals(branchId(owner,"fuse-holder/"+slot.identity())))holder.electromagnetism$slotReading(slot.identity(),reading);
                }
                if(owner instanceof com.george_vi.electroenergetics.content.buzzer.BuzzerDevice && infrastructure.level.getBlockEntity(owner.pos) instanceof NativeBuzzerDisplay buzzer)buzzer.electromagnetism$buzzer(reading.rmsVoltage(),true);
                if(owner instanceof com.george_vi.electroenergetics.content.bulb.BulbDevice bulb && infrastructure.level.getBlockEntity(owner.pos) instanceof NativeBulbDisplay display)
                    display.electromagnetism$setNativeLight((reading.temperatureKelvin().orElse(293.15)-293.15)/300,!bulb.destroyed && reading.temperatureKelvin().isPresent());
                if(owner instanceof com.george_vi.electroenergetics.content.resistive_heater.ResistiveHeaterDevice
                        && infrastructure.level.getBlockEntity(owner.pos) instanceof NativeHeaterDisplay heater)heater.electromagnetism$acceptHeat(reading);
                if(owner instanceof com.electromagnetism.content.acoustics.bell.ElectricBellDevice && reading.branch().equals(branchId(owner,"main"))
                        && infrastructure.level.getBlockEntity(owner.pos) instanceof com.electromagnetism.content.acoustics.bell.ElectricBellBlockEntity bell)bell.acceptNative(reading);
                if(devicesByBranch.get(reading.branch()) instanceof NativeLamp lamp)lamp.acceptNative(reading);
                else if(devicesByBranch.get(reading.branch()) instanceof HeatingCoilDevice heater)heater.acceptNative(reading);
                if(devicesByBranch.get(reading.branch()) instanceof com.george_vi.electroenergetics.content.gauge.GaugeDevice gauge
                        && infrastructure.level.getBlockEntity(gauge.pos) instanceof NativeGauge consumer)consumer.electromagnetism$acceptGauge(reading,displaySample(reading));
            }
        }
        for(var device:new HashSet<>(devicesByBranch.values())) {
            if(infrastructure.deviceSD.getDevice(device.pos)!=device)continue;
            if(device instanceof com.george_vi.electroenergetics.content.converter.ConverterDevice converter
                    && infrastructure.level.getBlockEntity(device.pos) instanceof NativeConverterBoundary display) {
                display.electromagnetism$displayPower(converterPower(converter));
            }
            if(device instanceof com.george_vi.electroenergetics.content.electric_pump.ElectricPumpDevice
                    && infrastructure.level.getBlockEntity(device.pos) instanceof NativePumpBoundary display) {
                display.electromagnetism$displayPower(NativeFluidPump.inputPower(device,readings));
            }
            if(device instanceof com.george_vi.electroenergetics.content.transmission_distribution.voltage_regulator.VoltageRegulatorDevice regulator && regulator.bottom
                    && infrastructure.level.getBlockEntity(device.pos) instanceof NativeRegulatorDisplay display) {
                var input=readings.get(branchId(device,"regulator/input-voltage"));
                var output=readings.get(branchId(device,"regulator/output-voltage"));
                var transfer=readings.get(branchId(device,"regulator/input-power"));
                if(input==null || output==null || transfer==null)display.electromagnetism$displayRegulator(0,0,0);
                else {
                    var in=displaySample(input);var out=displaySample(output);var power=displaySample(transfer);
                    if(in!=null && out!=null && power!=null && in.end()==input.windowEnd() && out.end()==in.end() && power.end()==in.end())
                        display.electromagnetism$displayRegulator(in.voltage(),out.voltage(),Math.abs(power.activePower()));
                }
            }
            if(device instanceof com.electromagnetism.content.electromechanics.excitation.ExcitationStatorDevice && infrastructure.level.getBlockEntity(device.pos) instanceof com.electromagnetism.content.electromechanics.excitation.ExcitationStatorBlockEntity field) {
                var coil=readings.get(branchId(device,"main"));if(coil!=null)field.acceptNative(coil);else field.nativeUnavailable();
            }
            if(device instanceof com.george_vi.electroenergetics.content.synchroscope.SynchroscopeDevice && infrastructure.level.getBlockEntity(device.pos) instanceof NativeSynchroscopeDisplay display) {
                var probes=java.util.stream.IntStream.range(0,6).mapToObj(n->readings.get(branchId(device,"sync/"+n))).toList();
                var result=NativeThreePhaseReading.from(probes);display.electromagnetism$synchroscope(result.degrees(),result.correctOrder());
            }
            if(device instanceof com.george_vi.electroenergetics.content.indicator_bulb.IndicatorBulbDevice indicator && infrastructure.level.getBlockEntity(device.pos) instanceof NativeIndicatorDisplay display) {
                var first=readings.get(branchId(device,"main"));var second=readings.get(branchId(device,"indicator/1"));
                boolean valid=(indicator.side==1 || first!=null) && (indicator.side==0 || second!=null);
                display.electromagnetism$indicators(first==null?0:first.rmsVoltage()/70,second==null?0:second.rmsVoltage()/70,valid);
            }
            if((device instanceof com.george_vi.electroenergetics.content.transmission_distribution.transformer.TransformerDevice
                    || device instanceof com.george_vi.electroenergetics.content.transmission_distribution.transformer.TransformerCoreDevice)
                    && infrastructure.level.getBlockEntity(device.pos) instanceof NativeTransformerDisplay display) {
                var primary=readings.get(branchId(device,"primary-meter"));var secondary=readings.get(branchId(device,"secondary-meter"));var voltage=readings.get(branchId(device,"secondary-voltage"));
                if(primary==null || secondary==null || voltage==null)display.electromagnetism$transformerUnavailable();
                else {
                    var in=displaySample(primary);var out=displaySample(voltage);var power=displaySample(secondary);
                    if(in==null || out==null || power==null || in.end()!=primary.windowEnd() || out.end()!=in.end() || power.end()!=in.end())continue;
                    if(device instanceof com.george_vi.electroenergetics.content.transmission_distribution.transformer.TransformerCoreDevice) {
                        double dissipation=2*100*NativeTransformerGeometry.coolingPerWinding(infrastructure.level,device.pos);
                        if(display instanceof NativeCoreCooling cooling)cooling.electromagnetism$coolingLimit(dissipation);
                        for(var partner:damageAssemblies.getOrDefault(device,List.of())) {
                            if(partner==device || infrastructure.deviceSD.getDevice(partner.pos)!=partner
                                    || !(infrastructure.level.getBlockEntity(partner.pos) instanceof NativeTransformerDisplay other))continue;
                            if(other instanceof NativeCoreCooling cooling)cooling.electromagnetism$coolingLimit(dissipation);
                            other.electromagnetism$acceptTransformer(in.voltage(),out.voltage(),Math.abs(power.activePower()));
                        }
                    }
                    display.electromagnetism$acceptTransformer(in.voltage(),out.voltage(),Math.abs(power.activePower()));
                }
            }
            if(device instanceof NativeEnergyMeter && infrastructure.level.getBlockEntity(device.pos) instanceof NativeEnergyDisplay display) {
                int count=device instanceof com.george_vi.electroenergetics.content.energy_meter.TriPolarEnergyMeterDevice?2:1;
                double watts=0,joules=0;boolean valid=true;
                for(int leg=0;leg<count;leg++) {var reading=readings.get(meterBranchId(device,leg));if(reading==null){valid=false;break;}watts+=reading.activePower();joules+=reading.totalAbsorbedEnergy()-reading.totalReturnedEnergy();}
                if(valid)display.electromagnetism$acceptEnergy(watts,joules);else display.electromagnetism$energyUnavailable();
            }
        }
        for(var device:new HashSet<>(devicesByBranch.values())) {
            if(infrastructure.deviceSD.getDevice(device.pos)!=device)continue;
            if (observations.accepted().end() > observations.accepted().start()
                    && device.type == com.electromagnetism.registry.ModDeviceTypes.AC_MOTOR_TERMINALS.get()
                    && infrastructure.level.getBlockEntity(device.pos) instanceof AcMotorBlockEntity motor)
                NativeInductionMotor.deliver(device, motor, live, historical, readings);
            if(observations.accepted().end() > observations.accepted().start()
                    && device instanceof com.george_vi.electroenergetics.content.electric_motor.ElectricMotorDevice
                    && infrastructure.level.getBlockEntity(device.pos) instanceof NativeMotorBoundary motor
                    && SimulationCoordinator.currentMechanicalBranch(live,historical,branchId(device,"main"))) {
                var driveId = branchId(device,"motor/drive");
                if (!SimulationCoordinator.currentMechanicalBranch(live,historical,driveId)) continue;
                var drive = readings.get(driveId);
                var exchange = ShaftExchange.from(historical, List.of(branchId(device,"main")), readings);
                var input = readings.get(branchId(device,"motor/input"));
                if (drive == null || exchange.isEmpty() || input == null) {
                    motor.electromagnetism$motor(0,0,0,0,false);
                } else {
                    var shaft = exchange.get();
                    CircuitMetrics.of(infrastructure.level).shaft(shaft);
                    var k = ModConfigs.server().nativeMotorTorqueConstant.getF();
                    var ohms = ModConfigs.server().nativeMotorWindingOhms.getF();
                    double available = NativeLinearBridge.dcTorqueCapacity(drive.meanVoltage(), shaft.radiansPerSecond(), k, ohms);
                    motor.electromagnetism$motor(shaft.torqueNewtonMetres(), available, drive.meanVoltage(), input.activePower(), true);
                }
            }
            if(device instanceof com.george_vi.electroenergetics.content.accumulator.AccumulatorDevice accumulator
                    && infrastructure.level.getBlockEntity(device.pos) instanceof NativeCellDisplay display) {
                double full=ModConfigs.server().nativeCellFullVolts.getF(),capacitance=ModConfigs.server().nativeCellCapacityCoulombs.getF()/full;
                for(int cell=0;cell<(accumulator.isDoubleCell?2:1);cell++) {
                    var observation=readings.get(branchId(device,"cell/"+cell+"/charge"));
                    if(observation==null){display.electromagnetism$cellsUnavailable();break;}
                    display.electromagnetism$cell(cell,observation.endVoltage()/full,0.5*capacitance*observation.endVoltage()*observation.endVoltage());
                }
            }
        }
        if (observations.accepted().end() > observations.accepted().start())
            alternators.apply(infrastructure,historical,live,readings);
        var mechanicalReadings=new HashMap<UUID,Reading>();observations.readings().stream().filter(r -> r.source()==ReadingSource.BRANCH).forEach(r->mechanicalReadings.put(r.branch(),r));
        mechanicalReadings.entrySet().removeIf(e->e.getValue().torqueNewtonMetres().isPresent() && !SimulationCoordinator.currentMechanicalBranch(live,historical,e.getKey()));
        trains.apply(infrastructure,mechanicalReadings,observations.accepted());
        for(var waveform:observations.waveforms()) {
            for(var device:devicesByBranch.values()) {
                if((device instanceof com.electromagnetism.content.instruments.OscilloscopeDevice || device instanceof com.electromagnetism.content.instruments.SignalGeneratorDevice /*|| device instanceof com.electromagnetism.content.instruments.RadioDevice*/)
                        && ((CeeDeviceIdentity)device).electromagnetism$nativeIdentity().equals(waveform.positive().device())
                        && infrastructure.level.getBlockEntity(device.pos) instanceof CeeWaveformConsumer consumer) {
                    consumer.electromagnetism$publishWaveform(waveform);break;
                }
            }
        }
        for (var event : observations.events()) {
            var key = new EventKey(observations.accepted().revision().session(),event.id());
            var receipt = confirmedEvents.get(key);
            var boundary=observations.accepted();
            if (receipt == null) {
                var result=deliverEffect(key.session(),event,historical,currentBranches,wiresByBranch,devicesByBranch);
                receipt=new Confirmation(boundary.revision(),boundary.end(),result);
                confirmedEvents.put(key,receipt);
                tickEvents.add(new CeeSimulationAccess.ProtectionDelivery(key.session(),event,boundary.end(),result));
                infrastructure.setDirty();
            } else if (receipt.revision()!=null && (!receipt.revision().equals(boundary.revision()) || receipt.time()!=boundary.end())) {
                throw new IllegalStateException("Saved world effect belongs to a different accepted boundary");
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
            var remaining=afterEffects.branches().stream().map(Branch::id).collect(java.util.stream.Collectors.toSet());
            destroyed.accept(beforeEvents.stream().map(Branch::id).filter(id->!remaining.contains(id)).sorted().toList(),afterEffects);
        }
        infrastructure.setDirty();return new DeliveryReceipt(observations.accepted().revision(),observations.accepted().end(),settled);
    }
    private EffectOutcome deliverEffect(UUID session, ProtectionEvent event, SimulationCoordinator.Frame historical,
                                        Set<UUID> currentBranches, Map<UUID,InWorldNodeConnection> wiresByBranch,
                                        Map<UUID,SimulatedDevice> devicesByBranch) {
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

    private double converterPower(com.george_vi.electroenergetics.content.converter.ConverterDevice converter) {
        var roles=converter.isSource ? List.of("main","output-copper","buffer-gate","fe-buffer")
                : List.of("main","rectifier/1","rectifier/2","rectifier/3","buffer-gate","fe-buffer");
        // CEE uses positive values for power flowing from FE into the circuit.
        double watts=Math.max(0,converter.isSource ? -electricalPower(converter,roles) : electricalPower(converter,roles));
        return converter.isSource ? watts : -watts;
    }
    private double electricalPower(SimulatedDevice device,List<String> roles) {
        double watts=0;
        for(String role:roles) {
            var reading=readings.get(branchId(device,role));
            if(reading==null)return 0;
            watts+=reading.activePower();
        }
        return watts;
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
