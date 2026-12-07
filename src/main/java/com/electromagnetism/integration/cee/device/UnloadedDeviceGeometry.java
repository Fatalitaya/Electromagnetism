package com.electromagnetism.integration.cee.device;

/** Capture must consult the retained circuit while part of the device geometry is unloaded. */
public final class UnloadedDeviceGeometry extends IllegalStateException {
    UnloadedDeviceGeometry(String message) {
        super(message);
    }
}
