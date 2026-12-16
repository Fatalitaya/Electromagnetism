package com.electromagnetism.content.instruments;

import com.electromagnetism.integration.cee.CeeSimulationAccess;
import com.electromagnetism.simulation.SimulationProtocol.*;
import com.george_vi.electroenergetics.foundation.device.ElectricalDeviceBlock;
import com.george_vi.electroenergetics.foundation.nodes.InWorldNode;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import net.minecraft.core.BlockPos;
import net.minecraft.core.component.DataComponents;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.network.chat.Component;
import net.minecraft.server.level.ServerLevel;
import net.minecraft.world.InteractionResult;
import net.minecraft.world.entity.Entity;
import net.minecraft.world.entity.player.Player;
import net.minecraft.world.item.Item;
import net.minecraft.world.item.ItemStack;
import net.minecraft.world.item.component.CustomData;
import net.minecraft.world.item.context.UseOnContext;
import net.minecraft.world.level.Level;
import net.minecraft.world.phys.Vec3;
import java.util.*;

public final class DualLeadVoltmeter extends Item {
    public DualLeadVoltmeter(Properties properties) { super(properties.stacksTo(1)); }

    @Override public void appendHoverText(ItemStack stack, TooltipContext context,List<Component> tooltip,
                                          net.minecraft.world.item.TooltipFlag flag) {
        super.appendHoverText(stack,context,tooltip,flag);
        tooltip.add(Component.translatable("electromagnetism.voltmeter.bind").withStyle(net.minecraft.ChatFormatting.GRAY));
        tooltip.add(Component.translatable("electromagnetism.voltmeter.detach").withStyle(net.minecraft.ChatFormatting.GRAY));
    }

    private static CompoundTag data(ItemStack stack) {
        return stack.getOrDefault(DataComponents.CUSTOM_DATA,CustomData.EMPTY).copyTag();
    }

    @Override public InteractionResult onItemUseFirst(ItemStack stack,UseOnContext context) {
        var level=context.getLevel();
        var pos=context.getClickedPos();
        var state=level.getBlockState(pos);
        if(!(state.getBlock() instanceof ElectricalDeviceBlock<?> block))return InteractionResult.PASS;
        if(!(level instanceof ServerLevel server))return InteractionResult.SUCCESS;
        var hit=context.getClickLocation().subtract(Vec3.atLowerCornerOf(pos));
        var nearest=block.getNodePositions(level,pos,state).entrySet().stream()
                .filter(entry->entry.getValue()!=null)
                .min(Comparator.comparingDouble(entry->entry.getValue().distanceToSqr(hit)));
        if(nearest.isEmpty())return InteractionResult.PASS;
        int pin=nearest.get().getKey();
        var access=(CeeSimulationAccess)InfrastructureSavedData.load(server).ticker;
        var port=access.electromagnetism$terminal(new InWorldNode(pin,pos));
        if(port==null)return InteractionResult.PASS;
        var lead=new CompoundTag();
        lead.putString("Dimension",server.dimension().location().toString());
        lead.putLong("Position",pos.asLong());
        lead.putInt("Pin",pin);
        lead.putUUID("Device",port.device().instance());
        lead.putLong("Generation",port.device().generation());
        lead.putInt("Terminal",port.terminal());
        var tag=data(stack);
        if(lead.equals(tag.get("Positive")))tag.remove("Positive");
        else if(lead.equals(tag.get("Negative")))tag.remove("Negative");
        else if(!tag.contains("Positive"))tag.put("Positive",lead);
        else tag.put("Negative",lead);
        if (!tag.hasUUID("Meter")) tag.putUUID("Meter",UUID.randomUUID());
        stack.set(DataComponents.CUSTOM_DATA,CustomData.of(tag));
        return InteractionResult.CONSUME;
    }

    private static PortId resolve(ServerLevel level,CompoundTag lead,Map<InWorldNode,PortId> ports) {
        if(!lead.hasUUID("Device") || !lead.getString("Dimension").equals(level.dimension().location().toString()))return null;
        var pos=BlockPos.of(lead.getLong("Position"));
        if(!level.isLoaded(pos))return null;
        var port=ports.get(new InWorldNode(lead.getInt("Pin"),pos));
        return port!=null && port.device().instance().equals(lead.getUUID("Device"))
                && port.device().generation()==lead.getLong("Generation") && port.terminal()==lead.getInt("Terminal")?port:null;
    }

    public static WaveformChannel channel(ItemStack stack,ServerLevel level,Map<InWorldNode,PortId> ports) {
        var tag=data(stack);
        if(!tag.hasUUID("Meter"))return null;
        var positive=resolve(level,tag.getCompound("Positive"),ports);
        var negative=resolve(level,tag.getCompound("Negative"),ports);
        return positive==null || negative==null || positive.equals(negative)?null:
                new WaveformChannel(tag.getUUID("Meter"),positive,negative,ChannelPurpose.TERMINAL_DIFFERENCE);
    }

    @Override public void inventoryTick(ItemStack stack, Level level, Entity entity, int slot, boolean selected) {
        if(!(level instanceof ServerLevel server) || !(entity instanceof Player player)
                || (!selected && player.getOffhandItem()!=stack))return;
        var access=(CeeSimulationAccess)InfrastructureSavedData.load(server).ticker;
        var reading=access.electromagnetism$meterReading(stack);
        var fresh=reading.filter(r->r.source()==ReadingSource.TERMINAL_DIFFERENCE && r.windowEnd()>=level.getGameTime()*0.05-1e-9);
        player.displayClientMessage(fresh.map(r->Component.translatable("electromagnetism.voltmeter.reading",
                String.format(Locale.ROOT,"%.3f",r.endVoltage()),String.format(Locale.ROOT,"%.3f",r.rmsVoltage())))
                .orElseGet(()->Component.translatable("electromagnetism.voltmeter.unavailable")),true);
    }
}
