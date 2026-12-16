package com.electromagnetism.content.electronics;

import com.george_vi.electroenergetics.foundation.nodes.NodeConfigurator;
import com.simibubi.create.AllShapes;
import net.createmod.catnip.math.VoxelShaper;
import net.minecraft.core.Direction;
import net.minecraft.world.level.block.Block;
import net.minecraft.world.level.block.state.BlockState;
import net.minecraft.world.phys.Vec3;
import net.minecraft.world.phys.shapes.Shapes;
import net.minecraft.world.phys.shapes.VoxelShape;

import static com.george_vi.electroenergetics.foundation.base.DirectionalRolledDeviceBlock.FACING;
import static com.george_vi.electroenergetics.foundation.base.DirectionalRolledDeviceBlock.ROLL;

/** Model coordinates in sixteenths. Node zero is the first pin, or the cathode for diodes. */
public enum ComponentPackage {
    SIGNAL_RESISTOR(2, 2, box(4, 1, 7, 12, 3, 9), leads(.5)),
    SIGNAL_INDUCTOR(2, 2, box(5, .5, 6.5, 11, 3.5, 9.5), leads(.5)),
    SIGNAL_CAPACITOR(2, 2, box(5.5, 1, 7, 10.5, 5, 9), leads(.5)),
    POWER_RESISTOR(2, 3, box(3, 0, 3, 13, 1, 13), box(3, 1, 5, 13, 5.5, 11),
            box(1, 1, 7, 15, 3, 9)),
    POWER_CHOKE(2, 4, box(2, 0, 2, 14, 1, 14), box(2, 1, 5, 14, 13.5, 11),
            box(4, 3, 3, 12, 11, 13), box(1, 1, 7, 15, 4, 9)),
    DC_LINK(5, 15, box(2, 0, 3, 14, 1, 13), box(2.75, 1, 4.5, 13.25, 13, 11.5),
            box(4.5, 1, 2.75, 11.5, 13, 13.25),
            box(3.75, 13, 6.75, 6.25, 15, 9.25), box(9.75, 13, 6.75, 12.25, 15, 9.25)),
    ADJUSTABLE_STORAGE(2, 2, box(5, 1, 5, 11, 8, 11), leads(.75)),
    ADJUSTABLE_RESISTOR(2, 2, box(3, 0, 6, 13, 4, 10), leads(1),
            box(3, 0, 4, 3.5, 4, 12), box(12.5, 0, 4, 13, 4, 12)),
    DETECTOR(3, 2, true, box(7, 1, 5, 9, 3, 11), box(7.5, 1.5, 2, 8.5, 2.5, 14),
            box(7.5, 0, 2.5, 8.5, 1.5, 3.5), box(7.5, 0, 12.5, 8.5, 1.5, 13.5)),
    ZENER(3, 2, true, box(6, 0, 4, 10, 4, 12), box(7, 1, 2, 9, 3, 14)),
    STUD(3, 5, true, box(3, 0, 4, 13, 3, 12), box(5, 1, 4, 11, 7, 12), box(6.5, 0, 2, 9.5, 5, 14));

    private final VoxelShaper normal;
    private final VoxelShaper rolled;
    private final NodeConfigurator[] pins = new NodeConfigurator[4];

    ComponentPackage(int offset, int height, VoxelShape... parts) {
        this(offset, height, false, parts);
    }

    ComponentPackage(int offset, int height, boolean diode, VoxelShape... parts) {
        VoxelShape shape = Shapes.empty();
        VoxelShape rotated = Shapes.empty();
        for (VoxelShape part : parts) {
            shape = Shapes.or(shape, part);
            for (var b : part.toAabbs())
                rotated = Shapes.or(rotated, Shapes.box(1 - b.maxZ, b.minY, b.minX, 1 - b.minZ, b.maxY, b.maxX));
        }
        normal = new AllShapes.Builder(shape).forDirectional();
        rolled = new AllShapes.Builder(rotated).forDirectional();
        int x = diode ? 8 : offset;
        int z = diode ? offset : 8;
        pins[0] = new NodeConfigurator.Builder().add(x, height, z).add(16 - x, height, 16 - z).simple(Direction.UP);
        for (int i = 1; i < pins.length; i++)
            pins[i] = pins[0].rotate(new Vec3(0, (diode ? 90 : -90) * i, 0));
    }

    private static VoxelShape leads(double r) {
        return Shapes.or(box(1, 2-r, 8-r, 15, 2+r, 8+r),
                box(2-r, 0, 8-r, 2+r, 2-r, 8+r), box(14-r, 0, 8-r, 14+r, 2-r, 8+r));
    }

    private static VoxelShape box(double x, double y, double z, double endX, double endY, double endZ) {
        return Block.box(x, y, z, endX, endY, endZ);
    }

    NodeConfigurator nodes(BlockState state, boolean flip) {
        return pins[(state.getValue(ROLL) ? 1 : 0) + (flip ? 2 : 0)];
    }

    public VoxelShape shape(BlockState state) {
        return (state.getValue(ROLL) ? rolled : normal).get(state.getValue(FACING));
    }
}
