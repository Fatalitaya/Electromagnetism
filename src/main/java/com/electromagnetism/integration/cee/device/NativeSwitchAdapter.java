package com.electromagnetism.integration.cee.device;

import com.electromagnetism.integration.cee.BranchIds;
import com.electromagnetism.integration.cee.CeeDeviceIdentity;
import com.electromagnetism.content.electrical.switching.ReversingSwitchDevice;
import com.george_vi.electroenergetics.content.cut_off_switch.CutOffSwitchBlock;

import com.electromagnetism.simulation.*;
import com.electromagnetism.config.ModConfigs;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.*;
import com.george_vi.electroenergetics.simulation.infrastructure.*;
import java.util.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

import static com.electromagnetism.integration.cee.BranchIds.branchId;

import static com.electromagnetism.integration.cee.device.NativeModelParameters.*;

final class NativeSwitchAdapter implements NativeDeviceAdapter {
    @Override public boolean capture(NativeCaptureContext context,SimulatedDevice device,DeviceId id) {
        var infrastructure=context.infrastructure();
        var devicesByBranch=context.devicesByBranch();
        var damageAssemblies=context.damageAssemblies();
        var protectiveFuses=context.protectiveFuses();
        var descriptors=context.descriptors();
        var branches=context.branches();
        var ports=context.ports();
        UUID main=branchId(device,"main");
        var p0=new PortId(id,0);var p1=new PortId(id,1);var internal=new PortId(id,2);
        if(device instanceof com.george_vi.electroenergetics.content.transmission_distribution.hv_switch.HVSwitchDevice hv) {
            descriptors.add(new DeviceInput(id,"ports",List.of(p0),Map.of()));ports.put(new InWorldNode(0,device.pos),p0);
            if(hv.target!=null) {
                var target=infrastructure.deviceSD.getDevice(hv.target,com.george_vi.electroenergetics.content.connector.ConnectorDevice.class);
                if(target==null || !target.isHVSwitchTarget)throw new IllegalArgumentException("High voltage switch target missing or invalid");
                var otherId=((CeeDeviceIdentity)target).electromagnetism$nativeIdentity();
                if(!Float.isFinite(hv.progress)||hv.progress<0||hv.progress>1)throw new IllegalArgumentException("Invalid high voltage switch position");
                double gap=Math.max(0.01,(1-hv.progress)*device.pos.getCenter().distanceTo(hv.target.getCenter()));
                branches.add(new Branch(main,p0,new PortId(otherId,0),"air_gap",NativeAirGap.parameters(hv.progress>=0.9,Math.max(1,50000*(1-hv.progress)),gap)));
                devicesByBranch.put(main,device);
            }
            return true;
        } else         if(device instanceof com.george_vi.electroenergetics.content.relay.RelayDevice relay) {
            var terminals=java.util.stream.IntStream.range(0,4).mapToObj(n->new PortId(id,n)).toList();
            var coil=new PortId(id,4);
            var declared=new ArrayList<>(terminals);declared.add(coil);
            descriptors.add(new DeviceInput(id,"ports",declared,Map.of()));
            for(int n=0;n<4;n++)ports.put(new InWorldNode(n,device.pos),terminals.get(n));
            branches.add(new Branch(main,coil,p1,"relay",Map.of("coilOhms",1000.0,"closedOhms",0.001,"openOhms",0.0,"pickupVolts",4.0,"dropoutVolts",3.0,"inverted",relay.inverted?1.0:0.0,"initialActive",relay.closed?1.0:0.0),List.of(terminals.get(2),terminals.get(3))));
            branches.add(new Branch(branchId(device,"relay/flux"),p0,coil,"inductor",Map.of("inductanceHenries",0.05)));
            devicesByBranch.put(main,device);return true;
        } else if (device instanceof ReversingSwitchDevice) {
            var terminals = new ArrayList<PortId>();
            for (int pin = 0; pin < ReversingSwitchDevice.TERMINALS; pin++) {
                var port = new PortId(id, pin);
                terminals.add(port);
                ports.put(new InWorldNode(pin, device.pos), port);
            }
            descriptors.add(new DeviceInput(id, "ports", terminals, Map.of()));
            boolean turned = infrastructure.level.getBlockState(device.pos).getValue(CutOffSwitchBlock.CLOSED);
            double resistance = ModConfigs.server().reversingSwitchResistance.getF();
            for (int pole = 0; pole < 2; pole++) {
                int start = ReversingSwitchDevice.contactStart(turned, pole);
                var contact = branchId(device, "pole/" + pole);
                branches.add(new Branch(contact, terminals.get(start), terminals.get(start + 2),
                        "resistor", Map.of("resistanceOhms", resistance)));
                devicesByBranch.put(contact, device);
            }
            return true;
        } else         if(device instanceof com.george_vi.electroenergetics.content.transmission_distribution.sf6_breaker.SF6BreakerDevice breaker) {
            descriptors.add(new DeviceInput(id,"ports",breaker.base ? List.of(p0, internal) : List.of(p0),Map.of()));
            ports.put(new InWorldNode(0,device.pos),p0);
            var state=infrastructure.level.getBlockState(device.pos);
            if(!(state.getBlock() instanceof com.george_vi.electroenergetics.content.transmission_distribution.sf6_breaker.SF6BreakerBlock)
                    || state.getValue(com.george_vi.electroenergetics.content.transmission_distribution.sf6_breaker.SF6BreakerBlock.BASE)!=breaker.base)
                throw new IllegalArgumentException("SF6 breaker world/base ownership mismatch at "+device.pos);
            var otherPos=breaker.base?device.pos.above():device.pos.below();
            if(!(infrastructure.deviceSD.getDevice(otherPos) instanceof com.george_vi.electroenergetics.content.transmission_distribution.sf6_breaker.SF6BreakerDevice other) || other.base==breaker.base)
                throw new IllegalArgumentException("SF6 breaker requires its complementary half at "+otherPos);
            var otherState=infrastructure.level.getBlockState(otherPos);
            if(otherState.getBlock()!=state.getBlock()
                    || otherState.getValue(com.george_vi.electroenergetics.content.transmission_distribution.sf6_breaker.SF6BreakerBlock.BASE)!=other.base)
                throw new IllegalArgumentException("SF6 complementary world owner mismatch at "+otherPos);
            damageAssemblies.put(device,List.of(device,other));
            if(breaker.base) {
                boolean closed=!breaker.powered && !other.powered;
                // Redstone supplies contact commands. The native contact model handles current,
                // heating and protective interruption.
                for(int depth=1;depth<=2;depth++) {
                    if(!(infrastructure.deviceSD.getDevice(device.pos.below(depth)) instanceof com.george_vi.electroenergetics.content.connector.InsulatorDevice insulator))break;
                    closed &= !insulator.powered;
                }
                var otherId=((CeeDeviceIdentity)other).electromagnetism$nativeIdentity();
                double rating=ModConfigs.server().nativeSwitchRatedAmperes.getF(),cooling=rating*rating*0.01/100;
                branches.add(new Branch(main,p0,closed ? new PortId(otherId,0) : internal,"thermal_fuse",thermal(0.01,cooling,cooling,393.15)));
                devicesByBranch.put(main,device);
            }
            return true;
        } else         if(device instanceof com.george_vi.electroenergetics.content.cut_off_switch.CutOffSwitchDevice contact) {
            int lines=contact.type==com.george_vi.electroenergetics.CEESimulatedDevices.DOUBLE_SWITCH.get()?2:1;
            // The last ports are private free ends. Keeping each branch ID lets Rust
            // transfer contact temperature and apply cutset losses on opening.
            var terminals = java.util.stream.IntStream.range(0, lines * 3)
                    .mapToObj(n -> new PortId(id, n)).toList();
            descriptors.add(new DeviceInput(id, "ports", terminals, Map.of()));
            for (int n = 0; n < lines * 2; n++)
                ports.put(new InWorldNode(n, device.pos), terminals.get(n));
            for (int line = 0; line < lines; line++) {
                UUID branch = line == 0 ? main : branchId(device, "contact/" + line);
                devicesByBranch.put(branch, device);
                var end = terminals.get((contact.isClosed ? lines : 2 * lines) + line);
                branches.add(new Branch(branch, terminals.get(line), end, "thermal_fuse", switchContact()));
            }
        } else         if(device instanceof com.george_vi.electroenergetics.content.cut_off_switch.MomentarySwitchDevice contact) {
            if(contact.closedTicks < -1 || contact.closedTicks > 5)throw new IllegalArgumentException("Momentary switch hold must be -1..5 game ticks at "+device.pos);
            descriptors.add(new DeviceInput(id,"ports",List.of(p0,p1,internal),Map.of()));
            boolean pressed=infrastructure.level.getBlockState(device.pos).getValue(com.george_vi.electroenergetics.content.cut_off_switch.MomentarySwitchBlock.CLOSED);
            branches.add(new Branch(main, p0, pressed ? p1 : internal, "thermal_fuse", switchContact()));
        } else         if(device instanceof com.george_vi.electroenergetics.content.redstone_relay.RedstoneRelayDevice) {
            var state=infrastructure.level.getBlockState(device.pos);
            if(!com.george_vi.electroenergetics.CEEBlocks.REDSTONE_RELAY.has(state))throw new IllegalArgumentException("Missing redstone relay world state at "+device.pos);
            boolean closed=state.getValue(com.george_vi.electroenergetics.content.redstone_relay.RedstoneRelayBlock.POWERED)^state.getValue(com.george_vi.electroenergetics.content.redstone_relay.RedstoneRelayBlock.INVERTED);
            descriptors.add(new DeviceInput(id,"ports",List.of(p0,p1,internal),Map.of()));
            branches.add(new Branch(main, p0, closed ? p1 : internal, "thermal_fuse", switchContact()));
        } else         if(device instanceof NativeFuseHolder holder) {
            var terminals = new ArrayList<PortId>();
            for (int n = 0; n < 4; n++) terminals.add(new PortId(id, n));
            for(int n=0;n<4;n++)ports.put(new InWorldNode(n,device.pos),terminals.get(n));
            for(var slot:holder.electromagnetism$slots()) {
                UUID branch=BranchIds.fuseSlot(device, slot.identity());
                Map<String,Double> parameters=switch(slot.kind()) {
                    case "fuse" -> FuseParameters.forRating(slot.amperes());
                    case "switch" -> switchContact();
                    case "copper" -> thermal(0.1,20,0.2,393.15);
                    case "indicator" -> NativeProtection.indicator();
                    default -> throw new IllegalArgumentException("Unknown fuse holder attachment "+slot.kind());
                };
                if(slot.kind().equals("fuse"))protectiveFuses.add(branch);
                if(!slot.broken()) {
                    var end = terminals.get(slot.negative());
                    if (slot.kind().equals("switch") && !slot.closed()) {
                        end = new PortId(id, terminals.size());
                        terminals.add(end);
                    }
                    branches.add(new Branch(branch, terminals.get(slot.positive()), end, "thermal_fuse", parameters));
                    devicesByBranch.put(branch,device);
                }
            }
            descriptors.add(new DeviceInput(id, "ports", List.copyOf(terminals), Map.of()));
        } else         if(device instanceof com.george_vi.electroenergetics.content.fuse.FuseDevice fuse) {
            descriptors.add(new DeviceInput(id,"ports",List.of(p0,p1),Map.of()));
            if(!fuse.isBroken)branches.add(new Branch(main,p0,p1,"thermal_fuse",FuseParameters.forRating(fuse.setAmperage)));
        } else {return false;}
        context.ports().put(new InWorldNode(0,device.pos),p0);context.ports().put(new InWorldNode(1,device.pos),p1);
        context.devicesByBranch().put(main,device);
        return true;
    }
}
