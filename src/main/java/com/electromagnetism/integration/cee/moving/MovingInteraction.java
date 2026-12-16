package com.electromagnetism.integration.cee.moving;

import com.electromagnetism.integration.cee.world.CircuitChanges;
import com.george_vi.electroenergetics.CEEItems;
import com.george_vi.electroenergetics.content.cut_off_switch.*;
import com.george_vi.electroenergetics.content.wire_spool.WireSpoolItem;
import com.george_vi.electroenergetics.foundation.device.ElectricalDeviceBlock;
import com.simibubi.create.AllItems;
import com.simibubi.create.AllSoundEvents;
import com.simibubi.create.api.behaviour.interaction.MovingInteractionBehaviour;
import com.simibubi.create.content.contraptions.AbstractContraptionEntity;
import com.simibubi.create.content.contraptions.Contraption;
import net.minecraft.core.BlockPos;
import net.minecraft.core.registries.BuiltInRegistries;
import net.minecraft.server.level.ServerLevel;
import net.minecraft.world.InteractionHand;
import net.minecraft.world.entity.player.Player;
import net.minecraft.world.level.block.Block;
import net.minecraft.world.level.block.state.properties.BooleanProperty;
import net.minecraft.world.level.levelgen.structure.templatesystem.StructureTemplate.StructureBlockInfo;
import net.minecraft.world.phys.Vec3;

public final class MovingInteraction extends MovingInteractionBehaviour {
    private static final MovingInteraction INSTANCE = new MovingInteraction();

    static BooleanProperty toggle(Block block) {
        if (block instanceof CutOffSwitchBlock) return CutOffSwitchBlock.CLOSED;
        if (block instanceof MomentarySwitchBlock) return MomentarySwitchBlock.CLOSED;
        if (block instanceof EmergencyStopBlock) return EmergencyStopBlock.ACTIVATED;
        return null;
    }

    public static void register() {
        for (Block block : BuiltInRegistries.BLOCK) {
            if ((toggle(block) != null || block instanceof ElectricalDeviceBlock<?>)
                    && REGISTRY.get(block) == null) REGISTRY.register(block, INSTANCE);
        }
    }

    // Create serializes an explicit list of interactors. Older carriages lack these entries.
    public static void restore(Contraption body) {
        body.getBlocks().forEach((pos, info) -> {
            if (REGISTRY.get(info.state().getBlock()) == INSTANCE)
                body.getInteractors().putIfAbsent(pos, INSTANCE);
        });
    }

    static boolean inReach(Player player, Vec3 center) {
        double reach = player.blockInteractionRange() + 1;
        return dev.ryanhcode.sable.companion.SableCompanion.INSTANCE
                .distanceSquaredWithSubLevels(player.level(), player.getEyePosition(), center) <= reach * reach;
    }

    @Override
    public boolean handlePlayerInteraction(Player player, InteractionHand hand, BlockPos pos,
                                           AbstractContraptionEntity entity) {
        var held = player.getItemInHand(hand);
        if (player.isSpectator() || AllItems.WRENCH.isIn(held) || held.getItem() instanceof WireSpoolItem
                || CEEItems.EMPTY_SPOOL.isIn(held)) return false;
        var body = entity.getContraption();
        var info = body.getBlocks().get(pos);
        if (info == null || body.getInteractors().get(pos) != this) return false;
        var center = entity.toGlobalVector(Vec3.atCenterOf(pos), 1);
        if (player.level() != entity.level() || !entity.isAlive()
                || !inReach(player, center)) return false;
        var circuit = ((CircuitCarrier) body).electromagnetism$circuit();
        var property = toggle(info.state().getBlock());
        if (property == null) return circuit.inspect(player, entity, pos);
        if (!player.mayBuild()) return false;
        if (entity.level() instanceof ServerLevel level) {
            boolean momentary = info.state().getBlock() instanceof MomentarySwitchBlock;
            boolean value = momentary || !info.state().getValue(property);
            if (momentary) circuit.hold(pos, level.getGameTime() + 5);
            if (value != info.state().getValue(property)) {
                entity.setBlock(pos, new StructureBlockInfo(pos, info.state().setValue(property, value), info.nbt()));
                CircuitChanges.invalidate(level);
                AllSoundEvents.WRENCH_ROTATE.playOnServer(level, BlockPos.containing(center));
            }
        }
        return true;
    }
}
