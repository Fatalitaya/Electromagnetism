package com.electromagnetism.content.electronics;

/** Nameplate values used by item tooltips and electrical model calibration. */
public final class ComponentRatings {
    private ComponentRatings() {}

    public record Rectifier(double peakReverseVolts, double continuousForwardAmperes) {}

    public static final Rectifier DIODE = new Rectifier(100, 5);
    public static final Rectifier BRIDGE_LEG = new Rectifier(4000, 10);
    public static final Rectifier HIGH_VOLTAGE_RECTIFIER = new Rectifier(4000, 25);
    public static final double STUD_THRESHOLD_VOLTS = 1.0;
    public static final double STUD_FORWARD_OHMS = 0.020;

    public static final double DETECTOR_AMPERES = 0.020;

    public static final double ZENER_VOLTS = 56;
    public static final double ZENER_TEST_AMPERES = 0.020;
    public static final double ZENER_DYNAMIC_OHMS = 2;
    public static final double ZENER_CONTINUOUS_WATTS = 5;

    public sealed interface Passive permits Resistor, Storage {
        String id();
    }

    public record Resistor(String id, double ohms, double continuousWatts, double thermalSeconds) implements Passive {}

    // The current rating applies to RMS ripple in a capacitor and RMS winding current in an inductor.
    public record SeriesLoss(double ohms, double rmsAmperes, double thermalSeconds) {
        public double watts() {
            return rmsAmperes * rmsAmperes * ohms;
        }
    }

    public sealed interface Storage extends Passive permits Capacitor, Inductor {
        double insulationVolts();
        SeriesLoss loss();
    }

    public record Capacitor(String id, double farads, double insulationVolts, SeriesLoss loss) implements Storage {}
    public record Inductor(String id, double henries, double insulationVolts, SeriesLoss loss) implements Storage {}

    public static final Resistor POWER_RESISTOR = new Resistor("power_resistor", 10, 1000, 60);
    public static final Capacitor DC_LINK_CAPACITOR = new Capacitor("dc_link_capacitor", 4.7e-3, 450,
            new SeriesLoss(0.019, 20.7, 600));
    public static final Inductor POWER_CHOKE = new Inductor("power_choke", 2.5e-3, 500,
            new SeriesLoss(0.047, 10, 100));

    public static final Resistor SIGNAL_RESISTOR = new Resistor("signal_resistor", 1000, 0.25, 10);
    public static final Capacitor SIGNAL_CAPACITOR = new Capacitor("signal_capacitor", 1e-6, 50,
            new SeriesLoss(0.2, 0.5, 30));
    public static final Inductor SIGNAL_INDUCTOR = new Inductor("signal_inductor", 1e-3, 50,
            new SeriesLoss(5, 0.1, 20));
}
