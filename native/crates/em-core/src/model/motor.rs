//! Full-excitation torque available at a prescribed shaft speed. The transient
//! circuit separately integrates the torque actually exerted during the tick.
use std::f64::consts::TAU;

pub fn dc_capacity(volts: f64, omega: f64, k: f64, ohms: f64) -> f64 {
    let torque = k * (volts - k * omega) * volts.signum() / ohms;
    if volts != 0.0 && k > 0.0 && ohms > 0.0 && torque.is_finite() {
        torque.max(0.0)
    } else {
        0.0
    }
}

// For either rotating field, Z = R + jwL + w * slip * M² / (R + j*slip*L).
// The real and imaginary parts below use RMS phasors with exp(+jwt).
struct Sequence {
    conductance: f64,
    susceptance: f64,
    torque_per_volt_squared: f64,
}

fn sequence(
    w: f64,
    omega: f64,
    direction: f64,
    r: f64,
    rotor_ohms: f64,
    l: f64,
    m: f64,
) -> Sequence {
    let slip = w + direction * omega;
    let rotor_reactance = slip * l;
    let rotor_norm = rotor_ohms * rotor_ohms + rotor_reactance * rotor_reactance;
    let coupling = slip * m * m / rotor_norm;
    let real = r + w * coupling * rotor_ohms;
    let imag = w * (l - coupling * rotor_reactance);
    let norm = real * real + imag * imag;
    Sequence {
        conductance: real / norm,
        susceptance: -imag / norm,
        torque_per_volt_squared: -direction * coupling * rotor_ohms / norm,
    }
}

/// Terminal readings are ordered (RMS volts, phase radians) by supply axis.
/// A single supply feeds a second stator axis through its permanent capacitor.
pub fn induction_torque(
    supply: &[f64],
    hz: f64,
    omega: f64,
    r: f64,
    rotor_ohms: f64,
    l: f64,
    m: f64,
    farads: f64,
) -> f64 {
    let w = TAU * hz;
    if !(w > 0.0 && r > 0.0 && rotor_ohms > 0.0 && l > m && m > 0.0) {
        return 0.0;
    }
    let positive = sequence(w, omega, 1.0, r, rotor_ohms, l, m);
    let negative = sequence(w, omega, -1.0, r, rotor_ohms, l, m);
    let torque = match supply {
        [volts, _] if farads > 0.0 => {
            // Vaux = Vmain - Zc * Iaux. Refer both counter-rotating admittances
            // to the two stationary stator axes before applying the capacitor.
            let xc = 0.5 / (w * farads);
            let nr = 1.0 - xc * (positive.conductance - negative.conductance);
            let ni = -xc * (positive.susceptance - negative.susceptance);
            let dr = 1.0 + xc * (positive.susceptance + negative.susceptance);
            let di = -xc * (positive.conductance + negative.conductance);
            let norm = dr * dr + di * di;
            let aux_real = (nr * dr + ni * di) / norm;
            let aux_imag = (ni * dr - nr * di) / norm;
            let mode_volts_squared = |sign: f64| {
                0.5 * volts * volts * ((1.0 + sign * aux_imag).powi(2) + aux_real.powi(2))
            };
            positive.torque_per_volt_squared * mode_volts_squared(1.0)
                + negative.torque_per_volt_squared * mode_volts_squared(-1.0)
        }
        [_, _, _, _, _, _] => {
            let mode_volts_squared = |sign: f64| {
                let mut re = 0.0;
                let mut im = 0.0;
                for (axis, pair) in supply.chunks_exact(2).enumerate() {
                    let (sin, cos) = (pair[1] - sign * TAU * axis as f64 / 3.0).sin_cos();
                    re += pair[0] * cos;
                    im += pair[0] * sin;
                }
                (re * re + im * im) / 3.0
            };
            positive.torque_per_volt_squared * mode_volts_squared(1.0)
                + negative.torque_per_volt_squared * mode_volts_squared(-1.0)
        }
        _ => 0.0,
    };
    if torque.is_finite() { torque } else { 0.0 }
}

/// Select a passive rotor resistance at fixed slip. Stator magnetizing current
/// still flows at idle. The finite idle resistance avoids opening stored flux.
pub fn rotor_resistance(
    supply: &[f64],
    hz: f64,
    omega: f64,
    r: f64,
    l: f64,
    m: f64,
    farads: f64,
    load: f64,
) -> f64 {
    if !(0.0..1.0).contains(&load) || omega == 0.0 {
        return r;
    }
    let torque =
        |rotor| induction_torque(supply, hz, omega, r, rotor, l, m, farads) * omega.signum();
    let available = torque(r);
    if available <= 0.0 {
        return r;
    } // Regeneration uses the physical shorted rotor.
    // Bound the residual idle torque in N·m while retaining a finite winding resistance.
    let idle_torque = (1e-6 + 1e-4 * available).min(available);
    let target = (load * available).max(idle_torque);
    let mut low = r;
    let mut high = r;
    for _ in 0..48 {
        high *= 2.0;
        if torque(high) <= target {
            break;
        }
        low = high;
    }
    for _ in 0..20 {
        let middle = (low + high) * 0.5;
        if torque(middle) > target {
            low = middle;
        } else {
            high = middle;
        }
    }
    high
}
