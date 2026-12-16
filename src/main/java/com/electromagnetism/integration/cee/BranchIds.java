package com.electromagnetism.integration.cee;

import com.electromagnetism.content.instruments.AntennaDevice;
import com.electromagnetism.content.instruments.RadioDevice;
import com.george_vi.electroenergetics.devices.device.SimulatedDevice;
import java.nio.charset.StandardCharsets;
import java.util.UUID;

/** Persistent identities of branches emitted by CEE devices. */
public final class BranchIds {
    private BranchIds() {}

    public static UUID branchId(SimulatedDevice device, String role) {
        if (role.equals("main") && device instanceof RadioDevice radio) {
            role += radio.transmitter ? "/transmitter/modulator" : "/receiver/buffer";
        }
        if (role.equals("main") && device instanceof AntennaDevice) {
            role += "/antenna/radiation";
        }
        var id = ((CeeDeviceIdentity) device).electromagnetism$nativeIdentity();
        return branchId(id, role);
    }

    public static UUID branchId(com.electromagnetism.simulation.SimulationProtocol.DeviceId id, String role) {
        return UUID.nameUUIDFromBytes((id.instance() + "/" + id.generation() + "/" + role).getBytes(StandardCharsets.UTF_8));
    }

    public static UUID fuseSlot(SimulatedDevice device, UUID identity) {
        return branchId(device, "fuse-holder/" + identity);
    }

    public static UUID cellCharge(SimulatedDevice device, int cell) {
        return branchId(device, "cell/" + cell + "/charge");
    }

    public static UUID synchroscopeProbe(SimulatedDevice device, int pin) {
        return branchId(device, "sync/" + pin);
    }

    public static UUID indicator(SimulatedDevice device, int side) {
        return branchId(device, side == 0 ? "main" : "indicator/1");
    }

    public static UUID motorDrive(SimulatedDevice device) {
        return branchId(device, "motor/drive");
    }

    public static UUID motorInput(SimulatedDevice device) {
        return branchId(device, "motor/input");
    }

    public static UUID meterBranchId(SimulatedDevice device, int leg) {
        return branchId(device, "counter/" + ((NativeEnergyMeter) device).electromagnetism$counterIdentity() + "/" + leg);
    }
}
