package com.electromagnetism.content.electronics;

import com.electromagnetism.content.electronics.ComponentRatings.Passive;
import com.george_vi.electroenergetics.devices.device.SimulatedDeviceType;
import com.george_vi.electroenergetics.foundation.base.DirectionalRolledDeviceBlock;
import com.george_vi.electroenergetics.foundation.nodes.NodeConfigurator;
import java.util.Map;
import java.util.function.Supplier;
import net.minecraft.core.BlockPos;
import net.minecraft.network.chat.Component;
import net.minecraft.network.chat.MutableComponent;
import net.minecraft.world.level.BlockGetter;
import net.minecraft.world.level.Level;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.phys.Vec3;
import net.minecraft.world.phys.shapes.CollisionContext;
import net.minecraft.world.phys.shapes.VoxelShape;

public final class RatedPassiveBlock extends DirectionalRolledDeviceBlock<RatedPassiveDevice> {
    public final Passive rating;
    private final ComponentPackage housing;
    private final Supplier<SimulatedDeviceType<RatedPassiveDevice>> deviceType;

    public RatedPassiveBlock(Properties properties, Passive rating, ComponentPackage housing,
                             Supplier<SimulatedDeviceType<RatedPassiveDevice>> deviceType) {
        super(properties);
        this.rating = rating;
        this.housing = housing;
        this.deviceType = deviceType;
    }

    @Override
    public SimulatedDeviceType<RatedPassiveDevice> getDevice() {
        return deviceType.get();
    }

    private NodeConfigurator nodes(BlockState state) {
        return housing.nodes(state, false);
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
        if (housing == ComponentPackage.DC_LINK) return Component.literal(id == 0 ? "DC +" : "DC -");
        return super.getNodeLabel(level, pos, state, id);
    }

    @Override
    public float getNodeSize(Level level, BlockPos pos, BlockState state, int id) {
        return 0.125f;
    }

    @Override
    protected VoxelShape getShape(BlockState state, BlockGetter level, BlockPos pos, CollisionContext context) {
        return housing.shape(state);
    }
}
