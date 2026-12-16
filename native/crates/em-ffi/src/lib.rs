#[doc(hidden)]
pub mod allocations;
pub mod bridge;

use jni::{
    JNIEnv,
    objects::{JByteArray, JClass, JDoubleArray},
    sys::jbyteArray,
};

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_electromagnetism_simulation_NativeLinearBridge_freeRotorSpeed(
    _env: JNIEnv,
    _class: JClass,
    omega: f64,
    torque_nm: f64,
    seconds: f64,
) -> f64 {
    em_core::model::motor::free_rotor_speed(omega, torque_nm, seconds)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_electromagnetism_simulation_NativeLinearBridge_dcTorqueCapacity(
    _env: JNIEnv,
    _class: JClass,
    volts: f64,
    omega: f64,
    k: f64,
    ohms: f64,
) -> f64 {
    em_core::model::motor::dc_capacity(volts, omega, k, ohms)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_electromagnetism_simulation_NativeLinearBridge_inductionTorqueCapacity(
    env: JNIEnv,
    _class: JClass,
    supply: JDoubleArray,
    hz: f64,
    omega: f64,
    pole_pairs: f64,
    ohms: f64,
    self_henries: f64,
    mutual_henries: f64,
    farads: f64,
) -> f64 {
    let Ok(len @ (2 | 6)) = env.get_array_length(&supply) else {
        return 0.0;
    };
    let mut values = [0.0; 6];
    let axes = &mut values[..len as usize];
    if env.get_double_array_region(&supply, 0, axes).is_err() {
        return 0.0;
    }
    em_core::model::motor::induction_torque(
        axes,
        hz,
        omega,
        pole_pairs,
        ohms,
        ohms,
        self_henries,
        mutual_henries,
        farads,
    )
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_electromagnetism_simulation_NativeLinearBridge_inductionRotorResistance(
    env: JNIEnv,
    _class: JClass,
    supply: JDoubleArray,
    hz: f64,
    omega: f64,
    pole_pairs: f64,
    ohms: f64,
    self_henries: f64,
    mutual_henries: f64,
    farads: f64,
    load: f64,
) -> f64 {
    let Ok(len @ (2 | 6)) = env.get_array_length(&supply) else {
        return ohms;
    };
    let mut values = [0.0; 6];
    let axes = &mut values[..len as usize];
    if env.get_double_array_region(&supply, 0, axes).is_err() {
        return ohms;
    }
    em_core::model::motor::rotor_resistance(
        axes,
        hz,
        omega,
        pole_pairs,
        ohms,
        self_henries,
        mutual_henries,
        farads,
        load,
    )
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_electromagnetism_simulation_NativeLinearBridge_initializeCatalog(
    _env: JNIEnv,
    _class: JClass,
) {
    em_core::model::catalog::initialize();
}

/// Check length before copying the Java byte array synchronously. JNI references remain local to
/// this call.
// SAFETY: The export name, system ABI and parameters match
// NativeLinearBridge.exchangeBatch(byte[], boolean, long).
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_electromagnetism_simulation_NativeLinearBridge_exchangeBatch(
    mut env: JNIEnv,
    _class: JClass,
    input: JByteArray,
    helper: jni::sys::jboolean,
    remaining_nanos: jni::sys::jlong,
) -> jbyteArray {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || -> jni::errors::Result<jbyteArray> {
            let deadline = std::time::Instant::now().checked_add(std::time::Duration::from_nanos(
                remaining_nanos.max(0) as u64,
            ));
            let length = env.get_array_length(&input)?;
            let response = if length as usize > em_protocol::wire::MAX_BYTES {
                bridge::response(1, "Batch exceeds byte limit", &[])
            } else {
                let bytes = env.convert_byte_array(&input)?;
                em_core::solver::with_helper(helper != 0, || {
                    bridge::dispatch_until(&bytes, deadline)
                })
            };
            Ok(env.byte_array_from_slice(&response)?.into_raw())
        },
    ));
    match result {
        Ok(Ok(array)) => array,
        _ => {
            if !env.exception_check().unwrap_or(true) {
                let _ = env.throw_new(
                    "java/lang/IllegalStateException",
                    "Native JNI conversion failed",
                );
            }
            std::ptr::null_mut()
        }
    }
}

/// Bit 0 advertises the isolated circuit batch capability. The integration layer determines
/// world-device coverage.
// SAFETY: The unique export name and C ABI match electromagnetism_native.h.
#[unsafe(no_mangle)]
pub extern "C" fn em_native_capabilities() -> u64 {
    1
}
