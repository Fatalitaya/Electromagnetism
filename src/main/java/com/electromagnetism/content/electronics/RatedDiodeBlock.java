package com.electromagnetism.content.electronics;

import com.george_vi.electroenergetics.content.electronic_components.diode.DiodeBlock;
import com.george_vi.electroenergetics.content.electronic_components.diode.DiodeDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDeviceType;
import java.util.Map;
import java.util.function.Supplier;
import net.minecraft.core.BlockPos;
import net.minecraft.world.level.BlockGetter;
import net.minecraft.world.level.Level;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.phys.Vec3;
import net.minecraft.world.phys.shapes.CollisionContext;
import net.minecraft.world.phys.shapes.VoxelShape;

/** Rated diodes use CEE's placement orientation and polarity convention. */
public final class RatedDiodeBlock extends DiodeBlock {
    private final ComponentPackage housing;
    private final Supplier<SimulatedDeviceType<DiodeDevice>> deviceType;

    public RatedDiodeBlock(Properties properties, ComponentPackage housing,
                           Supplier<SimulatedDeviceType<DiodeDevice>> deviceType) {
        super(properties);
        this.housing = housing;
        this.deviceType = deviceType;
    }

    @Override
    protected VoxelShape getShape(BlockState state, BlockGetter level, BlockPos pos, CollisionContext context) {
        return housing.shape(state);
    }

    @Override
    public Map<Integer, Vec3> getNodePositions(Level level, BlockPos pos, BlockState state) {
        return housing.nodes(state, state.getValue(FLIP)).getNodes(state.getValue(FACING));
    }

    @Override
    public Vec3 getNodePosition(Level level, BlockPos pos, BlockState state, int id) {
        return housing.nodes(state, state.getValue(FLIP)).getNodePos(state.getValue(FACING), id);
    }

    @Override
    public SimulatedDeviceType<DiodeDevice> getDevice() {
        return deviceType.get();
    }
}
