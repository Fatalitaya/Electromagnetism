package com.electromagnetism.integration.cee.device;

import com.electromagnetism.integration.cee.CeeMechanicalSource;
public interface NativeMotorBoundary extends CeeMechanicalSource {
    void electromagnetism$motor(double meanTorque,double meanVolts,double activeWatts,boolean available);
}
