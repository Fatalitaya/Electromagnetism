package com.electromagnetism.integration.cee.device;

import com.electromagnetism.content.acoustics.bell.ElectricBellDevice;
import com.electromagnetism.content.electronics.PowerChokeDevice;
import com.electromagnetism.content.electronics.bjt.TransistorDevice;
import com.electromagnetism.content.electronics.mosfet.MosfetDevice;
import com.electromagnetism.content.instruments.OscilloscopeDevice;
import com.electromagnetism.content.thermal.heater.HeatingCoilDevice;
import com.electromagnetism.registry.ModDeviceTypes;
import com.electromagnetism.simulation.*;
import com.george_vi.electroenergetics.content.accumulator.AccumulatorDevice;
import com.george_vi.electroenergetics.content.bulb.BulbDevice;
import com.george_vi.electroenergetics.content.bundled_wire.BundledWireTerminationDevice;
import com.george_vi.electroenergetics.content.buzzer.BuzzerDevice;
import com.george_vi.electroenergetics.content.connector.ConnectorDevice;
import com.george_vi.electroenergetics.content.connector.DoubleConnectorDevice;
import com.george_vi.electroenergetics.content.connector.InsulatorDevice;
import com.george_vi.electroenergetics.content.creative_battery.CreativeBatteryDevice;
import com.george_vi.electroenergetics.content.cut_off_switch.CutOffSwitchDevice;
import com.george_vi.electroenergetics.content.electronic_components.capacitor.CapacitorDevice;
import com.george_vi.electroenergetics.content.electronic_components.diode.DiodeDevice;
import com.george_vi.electroenergetics.content.electronic_components.inductor.InductorDevice;
import com.george_vi.electroenergetics.content.electronic_components.resistor.ResistorDevice;
import com.george_vi.electroenergetics.content.energy_meter.EnergyMeterDevice;
import com.george_vi.electroenergetics.content.energy_meter.TriPolarEnergyMeterDevice;
import com.george_vi.electroenergetics.content.frequency_meter.FrequencyMeterDevice;
import com.george_vi.electroenergetics.content.fuse.FuseDevice;
import com.george_vi.electroenergetics.content.gauge.GaugeDevice;
import com.george_vi.electroenergetics.content.ground_rod.GroundRodDevice;
import com.george_vi.electroenergetics.content.indicator_bulb.IndicatorBulbDevice;
import com.george_vi.electroenergetics.content.potentiometer.PotentiometerDevice;
import com.george_vi.electroenergetics.content.relay.RelayDevice;
import com.george_vi.electroenergetics.content.resistive_heater.ResistiveHeaterDevice;
import com.george_vi.electroenergetics.content.synchroscope.SynchroscopeDevice;
import com.george_vi.electroenergetics.content.transmission_distribution.hv_capacitor.HVCapacitorDevice;
import com.george_vi.electroenergetics.content.variac.VariacDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import com.george_vi.electroenergetics.foundation.nodes.*;
import com.george_vi.electroenergetics.simulation.infrastructure.*;
import java.util.*;
import java.util.function.BooleanSupplier;
import static com.electromagnetism.simulation.SimulationProtocol.*;


public final class NativeDeviceCapture {
    private static final List<NativeDeviceAdapter> ADAPTERS=List.of(
            new NativeMachineAdapter(),new NativeInstrumentAdapter(),new NativeConnectionAdapter(),
            new NativeStorageAdapter(),new NativeElectronicAdapter(),new NativeSwitchAdapter(),new NativeLoadAdapter());
    private final NativeCaptureContext context;
    public NativeDeviceCapture(NativeCaptureContext context) {this.context=context;}
    // These adapters obtain all inputs from dimension-owned CEE records and configuration.
    public static boolean canRunDetached(SimulatedDevice device) {
        return NativeInstrumentAdapter.isDormantRadio(device)
                || canCacheModel(device)
                || device instanceof HVCapacitorDevice
                || (device.getClass()==CutOffSwitchDevice.class)
                || device instanceof NativeFuseHolder
                || device instanceof NativeLamp
                || device instanceof HeatingCoilDevice
                || device instanceof BulbDevice
                || device instanceof GroundRodDevice
                || device instanceof VariacDevice
                || device instanceof PotentiometerDevice
                || device instanceof GaugeDevice
                || device instanceof IndicatorBulbDevice
                || device instanceof EnergyMeterDevice
                || device instanceof TriPolarEnergyMeterDevice;
    }

    public static boolean canCacheModel(SimulatedDevice device) {
        if (device instanceof HVCapacitorDevice
                || device.type.id().getNamespace().equals("simurail")
                || device.type == ModDeviceTypes.AC_MOTOR_TERMINALS.get()
                || NativeAlternators.isBrushDevice(device)) return false;
        return device instanceof CreativeBatteryDevice
                || device instanceof ResistorDevice
                || device instanceof CapacitorDevice
                || device instanceof InductorDevice
                || device instanceof DiodeDevice
                || device instanceof FuseDevice
                || device instanceof ConnectorDevice
                || device instanceof DoubleConnectorDevice
                || device instanceof InsulatorDevice
                || device instanceof BundledWireTerminationDevice
                || device instanceof RelayDevice
                || device instanceof AccumulatorDevice
                || device instanceof FrequencyMeterDevice
                || device instanceof SynchroscopeDevice
                || device instanceof BuzzerDevice
                || device instanceof ResistiveHeaterDevice
                || device instanceof OscilloscopeDevice
                || device instanceof ElectricBellDevice
                || device instanceof TransistorDevice
                || device instanceof MosfetDevice
                || device instanceof com.electromagnetism.content.electronics.ThreePhaseRectifierDevice
                || device instanceof PowerChokeDevice;
    }

    // CEE also writes these public settings directly from UI callbacks.
    public static BooleanSupplier watchSettings(SimulatedDevice device) {
        if (device instanceof CreativeBatteryDevice source) {
            double volts = source.voltage, hz = source.acFrequency, phase = source.phaseOffset;
            return () -> volts == source.voltage && hz == source.acFrequency && phase == source.phaseOffset;
        }
        if (device instanceof ResistorDevice resistor) {
            double ohms = resistor.properties.resistance;
            return () -> resistor.properties != null && ohms == resistor.properties.resistance;
        }
        if (device instanceof CapacitorDevice capacitor) {
            double farads = capacitor.capacitance, volts = capacitor.maxVoltage.getAsDouble();
            return () -> farads == capacitor.capacitance && volts == capacitor.maxVoltage.getAsDouble();
        }
        if (device instanceof InductorDevice inductor) {
            double henries = inductor.inductance, volts = inductor.maxVoltage.getAsDouble();
            return () -> henries == inductor.inductance && volts == inductor.maxVoltage.getAsDouble();
        }
        if (device instanceof FuseDevice fuse) {
            double amperes = fuse.setAmperage;
            boolean broken = fuse.isBroken;
            return () -> amperes == fuse.setAmperage && broken == fuse.isBroken;
        }
        if (device instanceof RelayDevice relay) {
            boolean inverted=relay.inverted, active=relay.closed;
            return () -> inverted==relay.inverted && active==relay.closed;
        }
        if (device instanceof AccumulatorDevice accumulator) {
            boolean doubleCell=accumulator.isDoubleCell;
            return () -> doubleCell==accumulator.isDoubleCell;
        }
        if (device instanceof TransistorDevice transistor) {
            double beta=transistor.beta, volts=transistor.vbeOn, amperes=transistor.icMax;
            boolean pnp=transistor.pnp;
            return () -> beta==transistor.beta && volts==transistor.vbeOn && amperes==transistor.icMax && pnp==transistor.pnp;
        }
        if (device instanceof MosfetDevice mosfet) {
            double threshold=mosfet.vth, ohms=mosfet.rdsOn, amperes=mosfet.idMax;
            boolean pChannel=mosfet.pChannel;
            return () -> threshold==mosfet.vth && ohms==mosfet.rdsOn && amperes==mosfet.idMax && pChannel==mosfet.pChannel;
        }
        return null;
    }

    public void capture(SimulatedDevice device,DeviceId id) {
        for(var adapter:ADAPTERS)if(adapter.capture(context,device,id))return;
        throw new IllegalArgumentException("Missing capture adapter: "+device.type.id());
    }
}
