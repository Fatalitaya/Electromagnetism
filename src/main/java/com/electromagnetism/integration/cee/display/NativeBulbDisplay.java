package com.electromagnetism.integration.cee.display;
public interface NativeBulbDisplay {
    void electromagnetism$setNativeLight(double fraction,boolean available);

    static double brightness(com.electromagnetism.simulation.SimulationProtocol.Reading reading) {
        return (reading.temperatureKelvin().orElse(293.15) - 293.15) / 300;
    }
}
