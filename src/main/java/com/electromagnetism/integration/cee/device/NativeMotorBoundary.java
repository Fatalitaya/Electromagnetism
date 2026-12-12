package com.electromagnetism.integration.cee.device;

import com.electromagnetism.integration.cee.CeeMechanicalSource;
public interface NativeMotorBoundary extends CeeMechanicalSource {
    double electromagnetism$driveGain();
    void electromagnetism$motor(double meanTorque,double availableTorque,double meanVolts,double activeWatts,boolean available);
}
