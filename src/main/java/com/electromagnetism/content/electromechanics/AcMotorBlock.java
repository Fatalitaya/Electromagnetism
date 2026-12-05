package com.electromagnetism.content.electromechanics;

import com.electromagnetism.registry.ModBlockEntityTypes;
import com.electromagnetism.registry.ModDeviceTypes;
import com.george_vi.electroenergetics.CEEBlocks;
import com.george_vi.electroenergetics.CEENodeConfigurations;
import com.george_vi.electroenergetics.CEEShapes;
import com.george_vi.electroenergetics.content.electric_motor.ElectricMotorBlock;
import com.george_vi.electroenergetics.foundation.ProperOilAndWaterloggedBlock;
import com.george_vi.electroenergetics.devices.device.DevicesSavedData;
import com.george_vi.electroenergetics.devices.device.SimulatedDeviceType;
import com.george_vi.electroenergetics.foundation.base.DirectionalKineticElectricBlock;
import com.george_vi.electroenergetics.foundation.device.SimpleNonTickingElectricalDevice;
import com.george_vi.electroenergetics.foundation.nodes.NodeConfigurator;
import com.simibubi.create.foundation.block.IBE;
import net.minecraft.core.BlockPos;
import net.minecraft.core.Direction;
import net.minecraft.network.chat.Component;
import net.minecraft.network.chat.MutableComponent;
import net.minecraft.server.level.ServerLevel;
import net.minecraft.world.item.DyeColor;
import net.minecraft.world.item.context.BlockPlaceContext;
import net.minecraft.world.level.BlockGetter;
import net.minecraft.world.level.LevelAccessor;
import net.minecraft.world.level.LevelReader;
import net.minecraft.world.level.block.Block;
import net.minecraft.world.level.block.Rotation;
import net.minecraft.world.level.Level;
import net.minecraft.world.level.block.entity.BlockEntityType;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.level.block.state.StateDefinition;
import net.minecraft.world.level.material.FluidState;
import net.minecraft.world.phys.Vec3;
import net.minecraft.world.phys.shapes.CollisionContext;
import net.minecraft.world.phys.shapes.VoxelShape;
import java.util.Map;

public class AcMotorBlock extends DirectionalKineticElectricBlock<SimpleNonTickingElectricalDevice> implements IBE<AcMotorBlockEntity>, ProperOilAndWaterloggedBlock {
    private static final NodeConfigurator THREE_PHASE_NODES = new NodeConfigurator.Builder()
            .add(2, 13, 8).add(14, 13, 8).add(8, 13, 14).simple();
    private final NodeConfigurator nodes;

    public AcMotorBlock(Properties properties, boolean threePhase) {
        super(properties);
        nodes = threePhase ? THREE_PHASE_NODES : CEENodeConfigurations.ELECTRIC_MOTOR;
        registerDefaultState(defaultBlockState().setValue(FACING, Direction.NORTH)
                .setValue(ElectricMotorBlock.ROLL, false).setValue(LOGGED_STATE, LoggedState.DRY));
    }

    @Override
    public SimulatedDeviceType<SimpleNonTickingElectricalDevice> getDevice() {
        return ModDeviceTypes.AC_MOTOR_TERMINALS.get();
    }

    @Override
    public Map<Integer, Vec3> getNodePositions(Level level, BlockPos pos, BlockState state) {
        return nodes.getNodes(state.getValue(FACING), state.getValue(ElectricMotorBlock.ROLL));
    }

    @Override
    public Vec3 getNodePosition(Level level, BlockPos pos, BlockState state, int id) {
        return nodes.getNodePos(state.getValue(FACING), state.getValue(ElectricMotorBlock.ROLL), id);
    }

    @Override
    public MutableComponent getNodeLabel(Level level, BlockPos pos, BlockState state, int id) {
        return Component.literal(switch (id) {
            case 0 -> "U";
            case 1 -> "V";
            case 2 -> "W";
            default -> "";
        });
    }

    @Override
    public void ensureNodesExist(ServerLevel level, BlockPos pos, BlockState state) {
        // Motors placed before terminal registration acquire their device on first wiring.
        var devices = DevicesSavedData.load(level);
        if (devices.getDevice(pos) == null)
            devices.addDevice(getDevice(), pos, getDefaultDeviceData(level, pos, state));
        super.ensureNodesExist(level, pos, state);
    }

    @Override
    protected void createBlockStateDefinition(StateDefinition.Builder<Block, BlockState> builder) {
        super.createBlockStateDefinition(builder);
        builder.add(ElectricMotorBlock.ROLL, LOGGED_STATE);
    }

    @Override
    public BlockState getStateForPlacement(BlockPlaceContext context) {
        if (context.getPlayer() == null)
            return withWater(defaultBlockState().setValue(FACING, context.getClickedFace()), context);
        return withPropertiesOf(CEEBlocks.ELECTRIC_MOTORS[DyeColor.RED.ordinal()].get().getStateForPlacement(context));
    }

    @Override
    public BlockState getRotatedBlockState(BlockState state, Direction face) {
        if (face.getAxis() == getRotationAxis(state))
            return state.cycle(ElectricMotorBlock.ROLL);
        return super.getRotatedBlockState(state, face);
    }

    @Override
    public BlockState rotate(BlockState state, Rotation rotation) {
        return CEEBlocks.ELECTRIC_MOTORS[DyeColor.RED.ordinal()].get().rotate(state, rotation);
    }

    @Override
    protected VoxelShape getShape(BlockState state, BlockGetter level, BlockPos pos, CollisionContext context) {
        return CEEShapes.ELECTRIC_MOTOR.get(state.getValue(FACING));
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
        return face.getAxis() == getRotationAxis(state);
    }

    @Override
    public Class<AcMotorBlockEntity> getBlockEntityClass() {
        return AcMotorBlockEntity.class;
    }

    @Override
    public BlockEntityType<? extends AcMotorBlockEntity> getBlockEntityType() {
        return ModBlockEntityTypes.AC_MOTOR.get();
    }
}
