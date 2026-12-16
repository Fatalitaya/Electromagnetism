package com.electromagnetism.content.electronics.bjt;

import java.util.Map;

import com.electromagnetism.registry.ModBlockEntityTypes;
import com.electromagnetism.registry.ModDeviceTypes;
import com.george_vi.electroenergetics.foundation.base.DirectionalRolledDeviceBlock;
import com.george_vi.electroenergetics.foundation.nodes.NodeConfigurator;
import com.george_vi.electroenergetics.devices.device.SimulatedDeviceType;
import com.george_vi.electroenergetics.foundation.device.ElectricalDevice;
import com.simibubi.create.foundation.block.IBE;
import net.createmod.catnip.math.VoxelShaper;
import net.minecraft.core.BlockPos;
import net.minecraft.core.Direction;
import net.minecraft.network.chat.Component;
import net.minecraft.network.chat.MutableComponent;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.util.Mth;
import net.minecraft.world.level.BlockGetter;
import net.minecraft.world.level.Level;
import net.minecraft.world.level.block.entity.BlockEntityType;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.phys.Vec3;
import net.minecraft.world.phys.shapes.CollisionContext;
import net.minecraft.world.phys.shapes.VoxelShape;

/**
 * World BJT terminals are numbered base, collector, emitter. The block variant determines
 * polarity.
 */
public class TransistorBlock extends DirectionalRolledDeviceBlock<TransistorDevice> implements IBE<TransistorBlockEntity> {
    private static final VoxelShaper SHAPE = new com.simibubi.create.AllShapes.Builder(
            net.minecraft.world.phys.shapes.Shapes.box(4.5 / 16d, 0, 6 / 16d, 11.5 / 16d, 8 / 16d, 10 / 16d)).forDirectional();
    private static final VoxelShaper SHAPE_ROLL = new com.simibubi.create.AllShapes.Builder(
            net.minecraft.world.phys.shapes.Shapes.box(6 / 16d, 0, 4.5 / 16d, 10 / 16d, 8 / 16d, 11.5 / 16d)).forDirectional();

    /** Pin centres lie at model x = 5, 8 and 11 pixels. Wire anchors rotate with the model. */
    private static final NodeConfigurator NODES = new NodeConfigurator.Builder()
            .add(5f, 0f, 8f)
            .add(8f, 0f, 8f)
            .add(11f, 0f, 8f)
            .simple(Direction.UP);

    public TransistorBlock(Properties properties) {
        super(properties);
    }

    public boolean isPnp() {
        return false;
    }

    @Override
    public SimulatedDeviceType<TransistorDevice> getDevice() {
        return ModDeviceTypes.NPN_TRANSISTOR.get();
    }

    @Override
    public CompoundTag getDefaultDeviceData(Level level, BlockPos pos, BlockState state) {
        CompoundTag tag = new CompoundTag();
        if (level.getBlockEntity(pos) instanceof TransistorBlockEntity be) {
            tag.putDouble("Beta", be.getBeta());
            tag.putDouble("VbeOn", be.getVbeOn());
            tag.putDouble("IcMax", be.getIcMax());
        }
        return tag;
    }

    @Override
    protected VoxelShape getShape(BlockState state, BlockGetter level, BlockPos pos, CollisionContext context) {
        return (state.getValue(ROLL) ? SHAPE_ROLL : SHAPE).get(state.getValue(FACING));
    }

    @Override
    public Map<Integer, Vec3> getNodePositions(Level level, BlockPos pos, BlockState state) {
        return nodes(state).getNodes(state.getValue(FACING));
    }

    @Override
    public Vec3 getNodePosition(Level level, BlockPos pos, BlockState state, int id) {
        return nodes(state).getNodePos(state.getValue(FACING), id);
    }

    @Override
    public MutableComponent getNodeLabel(Level level, BlockPos pos, BlockState state, int id) {
        return switch (id) {
            case 0 -> Component.translatable("electromagnetism.nodes.base");
            case 1 -> Component.translatable("electromagnetism.nodes.collector");
            default -> Component.translatable("electromagnetism.nodes.emitter");
        };
    }

    @Override
    public float getNodeSize(Level level, BlockPos pos, BlockState state, int id) {
        return 2 / 16f;
    }

    private static NodeConfigurator nodes(BlockState state) {
        return state.getValue(ROLL) ? NODES.rotate(new Vec3(0, -90, 0)) : NODES;
    }

    @Override
    public Class<TransistorBlockEntity> getBlockEntityClass() {
        return TransistorBlockEntity.class;
    }

    @Override
    public BlockEntityType<? extends TransistorBlockEntity> getBlockEntityType() {
        return ModBlockEntityTypes.TRANSISTOR.get();
    }
}
