package com.electromagnetism.integration.cee.device;

import com.electromagnetism.core.signal.SignalGenerator;
import com.electromagnetism.simulation.SimulationProtocol.*;
import java.util.*;
import java.util.function.Function;

public final class GeneratorCircuit {
    private GeneratorCircuit() {}

    public static void emit(SignalGenerator settings, DeviceId id, Function<String, UUID> branchId,
                            List<DeviceInput> descriptors, List<Branch> branches) {
        var p0 = new PortId(id, 0);
        var p1 = new PortId(id, 1);
        var main = branchId.apply("main");
        boolean ac=settings.enabled() && settings.wave()!=SignalGenerator.Wave.DC;
        int harmonics=ac && settings.wave()!=SignalGenerator.Wave.SINE?8:1;
        var declared=new ArrayList<PortId>(List.of(p0,p1));
        for(int j=0;j<harmonics;j++)declared.add(new PortId(id,j+2));
        descriptors.add(new DeviceInput(id,"ports",declared,Map.of()));
        for(int j=0;j<harmonics;j++) {
            var output=declared.get(j+2);var input=j==harmonics-1?p1:declared.get(j+3);
            int harmonic=2*j+1;
            if(ac) {
                double weight=switch(settings.wave()) {
                    case SINE -> 1.0;
                    case SQUARE -> 4.0/(Math.PI*harmonic)*(1.0-harmonic/16.0)/0.9603637867004527;
                    case TRIANGLE -> 8.0/(Math.PI*Math.PI*harmonic*harmonic)/0.974702508054903;
                    case DC -> throw new IllegalStateException("DC in periodic source");
                };
                // Finite Fourier synthesis uses Fejér weights for square waves and odd
                // harmonics for triangle waves. Rust advances each harmonic's phase.
                double phase=settings.wave()==SignalGenerator.Wave.TRIANGLE && j%2==1?Math.PI:0;
                branches.add(new Branch(branchId.apply("generator/"+settings.wave()+"/"+harmonic),output,input,"sine_voltage_source",Map.of("offsetVolts",j==0?settings.offset():0.0,"peakVolts",settings.amplitude()*weight,"frequencyHz",settings.frequency()*harmonic,"phaseRadians",phase)));
            } else branches.add(new Branch(branchId.apply("generator/dc"),output,input,"dc_voltage_source",Map.of("voltageVolts",settings.enabled()?settings.offset()+settings.amplitude():0.0)));
        }
        branches.add(new Branch(main,p0,declared.get(2),"resistor",Map.of("resistanceOhms",50.0)));
    }
}
