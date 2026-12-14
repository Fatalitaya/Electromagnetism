package com.electromagnetism.content.instruments;

import com.electromagnetism.registry.ModBlockEntityTypes;
import com.electromagnetism.registry.ModDeviceTypes;
import com.george_vi.electroenergetics.devices.device.SimulatedDeviceType;
import com.george_vi.electroenergetics.foundation.base.SimpleElectricalDeviceBlock;
import com.george_vi.electroenergetics.foundation.nodes.NodeConfigurator;
import com.simibubi.create.foundation.block.IBE;
import net.createmod.catnip.math.VoxelShaper;
import net.minecraft.core.BlockPos;
import net.minecraft.core.Direction;
import net.minecraft.network.chat.Component;
import net.minecraft.network.chat.MutableComponent;
import net.minecraft.world.item.context.BlockPlaceContext;
import net.minecraft.world.level.BlockGetter;
import net.minecraft.world.level.Level;
import net.minecraft.world.level.block.Block;
import net.minecraft.world.level.block.entity.BlockEntityType;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.level.block.state.properties.BlockStateProperties;
import net.minecraft.world.level.block.state.properties.DirectionProperty;
import net.minecraft.world.phys.Vec3;
import net.minecraft.world.phys.shapes.CollisionContext;
import net.minecraft.world.phys.shapes.Shapes;
import net.minecraft.world.phys.shapes.VoxelShape;

import java.util.Map;

public class AntennaBlock extends SimpleElectricalDeviceBlock<AntennaDevice> implements IBE<InstrumentBlockEntity> {
    public static final DirectionProperty HORIZONTAL_FACING = BlockStateProperties.HORIZONTAL_FACING;

    private static final VoxelShaper SHAPE = VoxelShaper.forHorizontal(
            Shapes.or(Block.box(4,0,4,12,3,12),Block.box(7,3,7,9,16,9)), Direction.SOUTH);

    private static final NodeConfigurator NODES = new NodeConfigurator.Builder()
            .add(5f, 3f, 8f)
            .add(11f, 3f, 8f)
            .simple(Direction.SOUTH);

    private final VoxelShaper shape;
    private final NodeConfigurator nodes;

    public AntennaBlock(Properties properties) {
        this(properties, SHAPE, NODES);
    }

    private AntennaBlock(Properties properties, VoxelShaper shape, NodeConfigurator nodes) {
        super(properties);
        this.shape = shape;
        this.nodes = nodes;
        registerDefaultState(defaultBlockState().setValue(HORIZONTAL_FACING, Direction.NORTH));
    }

    public static AntennaBlock yagi(Properties properties) {
        // The unrotated model points east. Give the flat elements a thin selectable surface.
        var shape = VoxelShaper.forHorizontal(Shapes.or(
                Block.box(0, 4, 0, 1, 6, 16), Block.box(0, 10, 0, 1, 12, 16),
                Block.box(0, 6, 6, 1, 10, 10), Block.box(1, 7.5, 7.5, 16, 8.5, 8.5),
                Block.box(2, 7.75, 2, 3, 8.25, 8), Block.box(2, 7.75, 10, 3, 8.25, 14),
                Block.box(3, 7.75, 1, 5, 8.25, 2), Block.box(3, 7.75, 14, 5, 8.25, 15),
                Block.box(5, 7.75, 2, 6, 8.25, 14), Block.box(8, 7.75, 2, 9, 8.25, 14),
                Block.box(11, 7.75, 2, 12, 8.25, 14), Block.box(13, 7.75, 2, 14, 8.25, 14)
        ), Direction.EAST);
        var nodes = new NodeConfigurator.Builder()
                .add(2.5f, 8f, 7.5f)
                .add(2.5f, 8f, 10.5f)
                .simple(Direction.EAST);
        return new AntennaBlock(properties, shape, nodes);
    }

    @Override
    protected void createBlockStateDefinition(net.minecraft.world.level.block.state.StateDefinition.Builder<Block, BlockState> builder) {
        builder.add(HORIZONTAL_FACING);
    }

    @Override
    public BlockState getStateForPlacement(BlockPlaceContext ctx) {
        /* Radio disabled.
        Direction face = ctx.getClickedFace();
        Direction facing = face.getAxis().isHorizontal() ? face : ctx.getHorizontalDirection().getOpposite();
        return defaultBlockState().setValue(HORIZONTAL_FACING, facing);
        */
        return null; // Keep existing blocks readable, but prevent new placements.
    }

    @Override
    protected VoxelShape getShape(BlockState state, BlockGetter level, BlockPos pos, CollisionContext context) {
        return shape.get(state.getValue(HORIZONTAL_FACING));
    }

    @Override
    public SimulatedDeviceType<AntennaDevice> getDevice() {
        return ModDeviceTypes.ANTENNA.get();
    }

    @Override
    public Map<Integer, Vec3> getNodePositions(Level level, BlockPos pos, BlockState state) {
        return nodes.getNodes(state.getValue(HORIZONTAL_FACING));
    }

    @Override
    public Vec3 getNodePosition(Level level, BlockPos pos, BlockState state, int id) {
        return nodes.getNodePos(state.getValue(HORIZONTAL_FACING), id);
    }

    @Override
    public MutableComponent getNodeLabel(Level level, BlockPos pos, BlockState state, int id) {
        return Component.translatable("electromagnetism.nodes.antenna_terminal");
    }

    @Override
    public float getNodeSize(Level level, BlockPos pos, BlockState state, int id) {
        return 2 / 16f;
    }

    @Override protected net.minecraft.world.InteractionResult useWithoutItem(BlockState state,Level level,BlockPos pos,
            net.minecraft.world.entity.player.Player player,net.minecraft.world.phys.BlockHitResult hit) {
        /* Radio disabled.
        if(!player.getMainHandItem().isEmpty()||!player.getOffhandItem().isEmpty())return net.minecraft.world.InteractionResult.PASS;
        if(!level.isClientSide&&level instanceof net.minecraft.server.level.ServerLevel server) {
            var device=com.george_vi.electroenergetics.devices.device.DevicesSavedData.load(server).getDevice(pos);
            if(device instanceof AntennaDevice antenna) {
                if(player.isShiftKeyDown())antenna.couplingCapacitance=antenna.couplingCapacitance>=1e-3?1e-6:antenna.couplingCapacitance*10;
                player.displayClientMessage(Component.translatable("electromagnetism.antenna.settings",antenna.radiationResistance,antenna.couplingCapacitance),true);
            }
        }
        return net.minecraft.world.InteractionResult.sidedSuccess(level.isClientSide);
        */
        return net.minecraft.world.InteractionResult.PASS;
    }
    @Override
    public Class<InstrumentBlockEntity> getBlockEntityClass() {
        return InstrumentBlockEntity.class;
    }

    @Override
    public BlockEntityType<? extends InstrumentBlockEntity> getBlockEntityType() {
        return ModBlockEntityTypes.INSTRUMENT.get();
    }
}
