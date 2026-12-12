package com.electromagnetism.integration.cee.world;

import com.electromagnetism.simulation.ShaftExchange;
import java.util.WeakHashMap;
import net.minecraft.world.level.Level;

/** Server-thread counters at the capture and Create delivery call sites. */
public final class CircuitMetrics {
    private static final WeakHashMap<Level,CircuitMetrics> worlds=new WeakHashMap<>();
    private long capturedDevices,fullWireCaptures,rebuiltWires,rotationUpdates,capacityUpdates,stressUpdates;
    private ShaftExchange lastShaft = new ShaftExchange(0, 0);
    public static CircuitMetrics of(Level level){return worlds.computeIfAbsent(level,key->new CircuitMetrics());}

    void capturedDevice(){capturedDevices++;}
    void capturedWires(int count,boolean full){rebuiltWires+=count;if(full)fullWireCaptures++;}
    public void shaft(ShaftExchange value){lastShaft=value;}
    public void rotationUpdated(){rotationUpdates++;}
    public void capacityUpdated(){capacityUpdates++;}
    public void stressUpdated(){stressUpdates++;}

    public record Snapshot(long capturedDevices,long fullWireCaptures,long rebuiltWires,double lastTorqueNewtonMetres,
                           long rotationUpdates,long capacityUpdates,long stressUpdates,double lastMechanicalPowerWatts) {}
    public Snapshot snapshot(){return new Snapshot(capturedDevices,fullWireCaptures,rebuiltWires,lastShaft.torqueNewtonMetres(),
            rotationUpdates,capacityUpdates,stressUpdates,lastShaft.mechanicalPowerWatts());}
}
