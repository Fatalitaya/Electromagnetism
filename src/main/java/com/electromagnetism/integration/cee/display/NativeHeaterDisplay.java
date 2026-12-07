package com.electromagnetism.integration.cee.display;
import com.electromagnetism.simulation.SimulationProtocol.Reading;
public interface NativeHeaterDisplay {
    void electromagnetism$acceptHeat(Reading reading);
    void electromagnetism$heatUnavailable();
}
