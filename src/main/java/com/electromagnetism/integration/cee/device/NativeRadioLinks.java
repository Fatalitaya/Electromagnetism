package com.electromagnetism.integration.cee.device;

import com.electromagnetism.integration.cee.BranchIds;
import com.electromagnetism.integration.cee.CeeDeviceIdentity;

import com.electromagnetism.content.instruments.AntennaBlock;
import com.electromagnetism.content.instruments.AntennaDevice;
import com.electromagnetism.content.instruments.RadioDevice;
import com.electromagnetism.registry.ModBlocks;
import com.electromagnetism.simulation.SimulationProtocol.*;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.InWorldNode;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import net.minecraft.core.Direction;

import java.util.*;

public final class NativeRadioLinks {
    private static DeviceId identity(SimulatedDevice device) {
        return ((CeeDeviceIdentity) device).electromagnetism$nativeIdentity();
    }

    private static PortId port(SimulatedDevice device, int terminal) {
        return new PortId(identity(device), terminal);
    }

    public static void declare(SimulatedDevice device, List<DeviceInput> devices, Map<InWorldNode, PortId> ports) {
        int external = device instanceof RadioDevice ? 6 : 2;
        int count = device instanceof RadioDevice ? 12 : 5;
        var terminals = new ArrayList<PortId>();
        for (int i = 0; i < count; i++) terminals.add(port(device, i));
        devices.add(new DeviceInput(identity(device), "ports", terminals, Map.of()));
        for (int i = 0; i < external; i++) ports.put(new InWorldNode(i, device.pos), terminals.get(i));
    }

    private record Circuit(SimulatedDevice device, List<Branch> branches) {
        void add(String role, int a, int b, String model, Map<String, Double> parameters, int... others) {
            var extra = Arrays.stream(others).mapToObj(i -> port(device, i)).toList();
            branches.add(new Branch(BranchIds.branchId(device, role), port(device,a), port(device,b),
                    model, parameters, extra));
        }
        void resistor(String role, int a, int b, double ohms) {
            add(role, a, b, "resistor", Map.of("resistanceOhms", ohms));
        }
        void capacitor(String role, int a, int b, double farads) {
            add(role, a, b, "capacitor", Map.of("capacitanceFarads", farads));
        }
        void gain(int out, int outReturn, int control, int controlReturn, double fullScale, double bias, double span) {
            add("main", 0, 1, "voltage_controlled_gain",
                    Map.of("fullScaleVolts", fullScale, "biasRatio", bias, "spanRatio", span),
                    out, outReturn, control, controlReturn);
        }
    }

    static void station(RadioDevice radio, List<Branch> branches, List<WaveformChannel> waveforms) {
        double hz = radio.carrierHz;
        if (!Double.isFinite(hz) || hz < 100 || hz > 20000)
            throw new IllegalArgumentException("AM tuning outside 100–20000 Hz");
        var c = new Circuit(radio, branches);
        c.resistor("standby", 0, 1, 10000);
        if (radio.transmitter) {
            c.resistor("audio/input", 2, 3, 10000);
            c.gain(6, 1, 2, 3, 1, 0.5, 0.5);
            c.add("carrier", 6, 1, "carrier_mixer", Map.of("frequencyHz", hz,
                    "phaseRadians", 0.0, "ratio", 1.0), 7, 5);
            c.resistor("rf/source", 7, 4, 50);
        } else {
            double inductanceHenries = 0.05;
            double tuningFarads = 1 / (Math.pow(2 * Math.PI * hz, 2) * inductanceHenries);
            c.add("rf/coil", 4, 6, "inductor", Map.of("inductanceHenries", inductanceHenries));
            c.capacitor("rf/tuning", 6, 7, tuningFarads);
            c.resistor("rf/bias", 6, 7, 1e9);
            c.resistor("rf/load", 7, 5, 330);
            c.add("detector", 7, 8, "diode", Map.of("saturationAmperes", 1e-8,
                    "thermalVolts", 0.026, "junctionFarads", 1e-11));
            c.resistor("detector/load", 8, 5, 10000);
            c.capacitor("detector/hold", 8, 5, 3.3e-8);
            c.capacitor("audio/dc-block", 8, 9, 1e-6);
            c.resistor("audio/bias", 9, 5, 10000);
            c.gain(10, 3, 9, 5, 6, 0, 1);
            c.resistor("audio/source", 10, 11, 600);
            c.capacitor("audio/filter", 11, 3, 1.3e-7);
            c.resistor("audio/lead", 11, 2, 600);
            c.capacitor("audio/output-filter", 2, 3, 1.3e-7);
            c.resistor("audio/load", 2, 3, 10000);
        }
        waveforms.add(new WaveformChannel(BranchIds.branchId(radio,"scope"), port(radio,2), port(radio,3)));
    }

    private record Aerial(AntennaDevice device, Direction beam) {
        double directivity(double dx, double dz, double distance) {
            if (beam == null) return 1;
            double cosine = (beam.getStepX()*dx + beam.getStepZ()*dz)/distance;
            return 0.25 + 0.75 * Math.max(0, cosine);
        }
    }
    private record Link(int a, int b, double coupling) {}

    public void capture(InfrastructureSavedData sd, List<Branch> branches, List<AntennaDevice> captured) {
        var antennas = captured.stream()
                .sorted(Comparator.comparing(a -> identity(a).instance())).map(a -> {
                    var state = sd.level.getBlockState(a.pos);
                    Direction beam = state.is(ModBlocks.YAGI_ANTENNA.get()) ? state.getValue(AntennaBlock.HORIZONTAL_FACING) : null;
                    return new Aerial(a, beam);
                }).toList();
        var links = new ArrayList<Link>();
        int[] degree = new int[antennas.size()];
        double[] conductance = new double[antennas.size()];
        for (int i = 0; i < antennas.size(); i++) {
            var a = antennas.get(i);
            conductance[i] = 1 / a.device.radiationResistance;
            for (int j = 0; j < i; j++) {
                var b = antennas.get(j);
                double distance = Math.sqrt(a.device.pos.distSqr(b.device.pos));
                if (distance == 0 || distance > 256) continue;
                double dx = b.device.pos.getX() - a.device.pos.getX();
                double dz = b.device.pos.getZ() - a.device.pos.getZ();
                double coupling = 0.95 * a.directivity(dx,dz,distance) * b.directivity(-dx,-dz,distance)
                        / Math.hypot(1, distance / 64);
                links.add(new Link(i, j, coupling));
                degree[i]++;
                degree[j]++;
            }
        }
        double[] remaining = conductance.clone();
        for (var link : links) {
            var a = antennas.get(link.a).device;
            var b = antennas.get(link.b).device;
            double g = 0.95 * Math.min(conductance[link.a]/degree[link.a], conductance[link.b]/degree[link.b]);
            remaining[link.a] -= g;
            remaining[link.b] -= g;
            branches.add(new Branch(BranchIds.branchId(a, "pair/" + identity(b).instance()),
                    port(a,4), port(a,1), "antenna_pair", Map.of("conductanceSiemens", g,
                    "coupling", link.coupling), List.of(port(b,4), port(b,1))));
        }
        for (int i = 0; i < antennas.size(); i++) {
            var a = antennas.get(i).device;
            var c = new Circuit(a, branches);
            c.capacitor("coupling", 0, 4, a.couplingCapacitance);
            c.resistor("bleed", 0, 4, 1e9);
            c.resistor("main", 4, 1, 1 / remaining[i]);
        }
    }
}
