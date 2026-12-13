package com.electromagnetism.integration.cee.device;

import com.electromagnetism.integration.cee.CeeMechanicalSource;
import java.util.UUID;
public interface NativeRotorBoundary extends CeeMechanicalSource {
    UUID electromagnetism$rotorIdentity();
    String electromagnetism$rotorProblem();
    double electromagnetism$permanentExcitation();
    void electromagnetism$torque(double assemblyTorqueNewtonMetres, int members, boolean available);
}
