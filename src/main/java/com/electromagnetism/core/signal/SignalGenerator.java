package com.electromagnetism.core.signal;

/** Generator amplitude is peak voltage in volts. */
public record SignalGenerator(Wave wave, double frequency, double amplitude, double offset, boolean enabled) {
    public enum Wave { SINE, SQUARE, TRIANGLE, DC }
    public SignalGenerator {
        if (wave == null) wave = Wave.SINE;
        frequency = bound(frequency, 0.1, 100, 2);
        amplitude = bound(amplitude, 0, 10, 1);
        offset = bound(offset, -10, 10, 0);
    }
    public SignalGenerator adjusted(int action) {
        var s = this;
        return switch(action) {
            case 0 -> new SignalGenerator(SignalGenerator.Wave.values()[(s.wave().ordinal()+1)%4],s.frequency(),s.amplitude(),s.offset(),s.enabled());
            case 1,2 -> new SignalGenerator(s.wave(),s.frequency()*(action==1?2:0.5),s.amplitude(),s.offset(),s.enabled());
            case 3,4 -> new SignalGenerator(s.wave(),s.frequency(),s.amplitude()+(action==3?0.25:-0.25),s.offset(),s.enabled());
            case 5,6 -> new SignalGenerator(s.wave(),s.frequency(),s.amplitude(),s.offset()+(action==5?0.25:-0.25),s.enabled());
            case 8,9 -> new SignalGenerator(s.wave(),action==8?50:60,s.amplitude(),s.offset(),s.enabled());
            case 7 -> new SignalGenerator(s.wave(),s.frequency(),s.amplitude(),s.offset(),!s.enabled());
            default -> s;
        };
    }

    private static double bound(double v, double min, double max, double fallback) {
        return Double.isFinite(v) ? Math.clamp(v, min, max) : fallback;
    }


}
