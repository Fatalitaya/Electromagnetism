package com.electromagnetism.content.electrical.switching;

import com.electromagnetism.registry.ModBlockEntityTypes;
import com.electromagnetism.registry.ModDeviceTypes;
import com.george_vi.electroenergetics.content.cut_off_switch.CutOffSwitchBlock;
import com.george_vi.electroenergetics.devices.device.SimulatedDeviceType;
import com.george_vi.electroenergetics.foundation.ProperOilAndWaterloggedBlock;
import com.george_vi.electroenergetics.foundation.base.DirectionalKineticElectricBlock;
import com.george_vi.electroenergetics.foundation.base.DirectionalRolledDeviceBlock;
import com.george_vi.electroenergetics.foundation.nodes.NodeConfigurator;
import com.simibubi.create.foundation.block.IBE;
import net.createmod.catnip.math.VoxelShaper;
import net.minecraft.core.BlockPos;
import net.minecraft.core.Direction;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.network.chat.Component;
import net.minecraft.network.chat.MutableComponent;
import net.minecraft.world.item.context.BlockPlaceContext;
import net.minecraft.world.level.BlockGetter;
import net.minecraft.world.level.Level;
import net.minecraft.world.level.LevelAccessor;
import net.minecraft.world.level.LevelReader;
import net.minecraft.world.level.block.Block;
import net.minecraft.world.level.block.Rotation;
import net.minecraft.world.level.block.entity.BlockEntityType;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.level.block.state.StateDefinition;
import net.minecraft.world.level.block.state.properties.BooleanProperty;
import net.minecraft.world.level.material.FluidState;
import net.minecraft.world.phys.Vec3;
import net.minecraft.world.phys.shapes.CollisionContext;
import net.minecraft.world.phys.shapes.Shapes;
import net.minecraft.world.phys.shapes.VoxelShape;
import org.jetbrains.annotations.NotNull;

import java.util.Map;

public class ReversingSwitchBlock extends DirectionalKineticElectricBlock<ReversingSwitchDevice>
        implements IBE<ReversingSwitchBlockEntity>, ProperOilAndWaterloggedBlock {
    public static final BooleanProperty ROLL = DirectionalRolledDeviceBlock.ROLL;

    // Each side is ordered bottom to top. Opposite posts at the same height form a contact.
    private static final NodeConfigurator POSTS = new NodeConfigurator.Builder()
            .add(8, 4.5f, 0.75f).add(8, 8.5f, 0.75f)
            .add(8, 4.5f, 15.25f).add(8, 8.5f, 15.25f)
            .add(15.25f, 4.5f, 8).add(15.25f, 8.5f, 8)
            .add(0.75f, 4.5f, 8).add(0.75f, 8.5f, 8)
            .simple(Direction.UP);
    private static final NodeConfigurator ROLLED_POSTS = POSTS.rotate(new Vec3(0, 90, 0));
    private static final VoxelShaper SHAPE = VoxelShaper.forDirectional(Shapes.or(
            box(2, 0, 2, 14, 2, 14), box(2, 12.5, 2, 14, 14.25, 14),
            box(2, 2, 2, 4, 15, 4), box(12, 2, 2, 14, 15, 4),
            box(2, 2, 12, 4, 15, 14), box(12, 2, 12, 14, 15, 14),
            box(4, 2, 4, 12, 11, 12), box(6, 11, 6, 10, 16, 10),
            box(3, 2.5, 5.5, 13, 10.5, 10.5), box(5.5, 2.5, 3, 10.5, 10.5, 13),
            box(0, 3, 6.5, 16, 6, 9.5), box(6.5, 3, 0, 9.5, 6, 16),
            box(0, 7, 6.5, 16, 10, 9.5), box(6.5, 7, 0, 9.5, 10, 16)), Direction.UP);

    public ReversingSwitchBlock(Properties properties) {
        super(properties);
        registerDefaultState(defaultBlockState().setValue(FACING, Direction.UP).setValue(ROLL, false)
                .setValue(LOGGED_STATE, LoggedState.DRY).setValue(CutOffSwitchBlock.CLOSED, false));
    }

    @Override
    public SimulatedDeviceType<ReversingSwitchDevice> getDevice() {
        return ModDeviceTypes.REVERSING_SWITCH.get();
    }

    /** Initialize contact state from the block state on placement or device reconstruction. */
    @Override
    public CompoundTag getDefaultDeviceData(Level level, BlockPos pos, BlockState state) {
        CompoundTag tag = new CompoundTag();
        tag.putBoolean("Closed", state.getValue(CutOffSwitchBlock.CLOSED));
        return tag;
    }

    @Override
    protected void createBlockStateDefinition(StateDefinition.Builder<Block, BlockState> builder) {
        super.createBlockStateDefinition(builder);
        builder.add(ROLL, LOGGED_STATE, CutOffSwitchBlock.CLOSED);
    }

    @Override
    public BlockState getStateForPlacement(BlockPlaceContext context) {
        Direction facing = getPreferredFacing(context);
        if (facing == null || context.isSecondaryUseActive()) facing = context.getClickedFace();
        boolean roll = facing.getAxis().isVertical() && context.getHorizontalDirection().getAxis() == Direction.Axis.X;
        return withWater(defaultBlockState().setValue(FACING, facing).setValue(ROLL, roll), context);
    }

    @Override
    public BlockState getRotatedBlockState(BlockState state, Direction face) {
        if (face.getAxis() == getRotationAxis(state)) return state.cycle(ROLL);
        return super.getRotatedBlockState(state, face);
    }

    @Override
    public BlockState rotate(BlockState state, Rotation rotation) {
        if (getRotationAxis(state).isVertical() && (rotation == Rotation.CLOCKWISE_90
                || rotation == Rotation.COUNTERCLOCKWISE_90)) return state.cycle(ROLL);
        return super.rotate(state, rotation);
    }

    @Override
    protected FluidState getFluidState(BlockState state) {
        return fluidState(state);
    }

    @Override
    protected BlockState updateShape(BlockState state, Direction face, BlockState neighbor, LevelAccessor level,
                                     BlockPos pos, BlockPos neighborPos) {
        updateWater(level, state, pos);
        return super.updateShape(state, face, neighbor, level, pos, neighborPos);
    }

    @Override
    public Direction.Axis getRotationAxis(BlockState state) {
        return state.getValue(FACING).getAxis();
    }

    @Override
    public boolean hasShaftTowards(LevelReader level, BlockPos pos, BlockState state, Direction face) {
        return face == state.getValue(FACING);
    }

    @Override
    public Class<ReversingSwitchBlockEntity> getBlockEntityClass() {
        return ReversingSwitchBlockEntity.class;
    }

    @Override
    public BlockEntityType<? extends ReversingSwitchBlockEntity> getBlockEntityType() {
        return ModBlockEntityTypes.REVERSING_SWITCH.get();
    }

    @Override
    protected VoxelShape getShape(BlockState state, BlockGetter level, BlockPos pos, CollisionContext context) {
        return SHAPE.get(state.getValue(FACING));
    }

    @Override
    public Map<Integer, Vec3> getNodePositions(Level level, BlockPos pos, BlockState state) {
        return nodes(state).getNodes(state.getValue(FACING));
    }

    @Override
    public Vec3 getNodePosition(Level level, BlockPos pos, BlockState state, int id) {
        return nodes(state).getNodePos(state.getValue(FACING), id);
    }

    private static NodeConfigurator nodes(BlockState state) {
        return state.getValue(ROLL) ? ROLLED_POSTS : POSTS;
    }

    @Override
    public float getNodeSize(Level level, BlockPos pos, BlockState state, int id) {
        return 0.125f;
    }

    @Override
    public MutableComponent getNodeLabel(Level level, BlockPos pos, BlockState state, int id) {
        return Component.literal((id < 4 ? "A" : "B") + (id % 2 + 1) + (id % 4 < 2 ? "" : "′"));
    }

    @Override
    protected @NotNull VoxelShape getOcclusionShape(BlockState state, BlockGetter level, BlockPos pos) {
        return Shapes.empty();
    }
}
