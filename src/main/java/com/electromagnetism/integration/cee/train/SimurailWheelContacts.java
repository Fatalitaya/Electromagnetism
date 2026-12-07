package com.electromagnetism.integration.cee.train;

import com.crystaelix.simurail.content.bogey.PhysicsBogeyBlockEntity;
import com.electromagnetism.simulation.SimulationProtocol.PortId;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;

final class SimurailWheelContacts {
    private SimurailWheelContacts() {}

    static void captureWheels(NativeRunningRails rails, InfrastructureSavedData sd, SimulatedDevice device, PortId frame) {
        if (!(sd.level.getBlockEntity(device.pos) instanceof PhysicsBogeyBlockEntity bogey)) return;
        for (boolean front : new boolean[]{true, false}) {
            var axle = bogey.getAxle(front);
            if (!axle.hasTrack()) continue;
            var point = axle.getTrackPoint();
            var graph = axle.getTrackGraph();
            if (graph != null && point != null)
                rails.axle(graph, point.edge, point.position, "simurail/" + frame.device().instance()
                        + (front ? "/front" : "/back"), frame);
        }
    }
}
