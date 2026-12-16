package com.electromagnetism.content.electronics;

import com.electromagnetism.content.electronics.ComponentRatings.Passive;
import com.george_vi.electroenergetics.CEENodeConfigurations;
import com.george_vi.electroenergetics.CEEShapes;
import com.george_vi.electroenergetics.devices.device.SimulatedDeviceType;
import com.george_vi.electroenergetics.foundation.base.DirectionalRolledDeviceBlock;
import com.george_vi.electroenergetics.foundation.nodes.NodeConfigurator;
import java.util.Map;
import java.util.function.Supplier;
import net.minecraft.core.BlockPos;
import net.minecraft.world.level.BlockGetter;
import net.minecraft.world.level.Level;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.phys.Vec3;
import net.minecraft.world.phys.shapes.CollisionContext;
import net.minecraft.world.phys.shapes.VoxelShape;

public final class RatedPassiveBlock extends DirectionalRolledDeviceBlock<RatedPassiveDevice> {
    public final Passive rating;
    private final Supplier<SimulatedDeviceType<RatedPassiveDevice>> deviceType;

    public RatedPassiveBlock(Properties properties, Passive rating, Supplier<SimulatedDeviceType<RatedPassiveDevice>> deviceType) {
        super(properties);
        this.rating = rating;
        this.deviceType = deviceType;
    }

    @Override
    public SimulatedDeviceType<RatedPassiveDevice> getDevice() {
        return deviceType.get();
    }

    private static NodeConfigurator nodes(BlockState state) {
        return state.getValue(ROLL) ? CEENodeConfigurations.ELECTRONIC_10.rotate(new Vec3(0, -90, 0))
                : CEENodeConfigurations.ELECTRONIC_10;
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
    public float getNodeSize(Level level, BlockPos pos, BlockState state, int id) {
        return 0.125f;
    }

    @Override
    protected VoxelShape getShape(BlockState state, BlockGetter level, BlockPos pos, CollisionContext context) {
        var shape = switch (rating) {
            case ComponentRatings.Resistor resistor -> state.getValue(ROLL) ? CEEShapes.ELECTRONIC_10_ROLL : CEEShapes.ELECTRONIC_10;
            case ComponentRatings.Capacitor capacitor -> CEEShapes.CAPACITOR;
            case ComponentRatings.Inductor inductor -> CEEShapes.INDUCTOR;
        };
        return shape.get(state.getValue(FACING));
    }
}
