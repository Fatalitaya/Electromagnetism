package com.electromagnetism.integration.cee.nativebridge;

import com.electromagnetism.simulation.SimulationProtocol.PortId;
import com.lycoris.loconautics.trainphysics.state.SableTrainRegistry;
import com.simibubi.create.Create;
import com.simibubi.create.content.trains.entity.TravellingPoint;
import com.simibubi.create.content.trains.graph.TrackGraph;
import dev.ryanhcode.sable.api.sublevel.SubLevelContainer;
import java.util.Map;
import java.util.List;
import net.minecraft.core.BlockPos;
import net.minecraft.server.level.ServerLevel;

final class LoconauticsWheelContacts {
    static void capture(ServerLevel level, Map<BlockPos, List<PortId>> bogeys, NativeRunningRails rails) {
        var container = SubLevelContainer.getContainer(level);
        if (container == null) return;
        for (var train : SableTrainRegistry.all()) {
            if (train.level() != level || train.car() == null) continue;
            var car = train.car();
            var body = container.getSubLevel(car.subLevelId());
            if (body == null) continue;
            var origin = body.getPlot().getCenterBlock();
            for (var bogey : car.bogeys()) {
                var terminals = bogeys.remove(origin.offset(bogey.localPos()));
                var rail = bogey.rail();
                if (terminals == null || train.isDerailed() || train.isBogeyOffTrack(bogey.localPos())
                        || rail == null || rail.railHostMissing()) continue;
                var graph = Create.RAILWAYS.trackNetworks.get(rail.graphId());
                // Loconautics' edgesValid() can rebind its travelling points. Only read the
                // current graph here; the physics owner handles rebinding after a track edit.
                if (graph == null || graph != rail.graph() || !bound(graph, rail.leading())
                        || !bound(graph, rail.trailing())) continue;
                var point = rail.seedPoint();
                if (bound(graph, point))
                    rails.wheelTerminal(graph, point.edge, point.position, terminals);
            }
        }
    }

    private static boolean bound(TrackGraph graph, TravellingPoint point) {
        return point != null && point.edge != null && point.node1 != null && point.node2 != null
                && graph.getConnectionsFrom(point.node1).get(point.node2) == point.edge;
    }
}
