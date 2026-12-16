//! Full-excitation torque available at a prescribed shaft speed. The transient
//! circuit separately integrates the torque actually exerted during the tick.
use std::f64::consts::TAU;

/// Exact free rotor update with constant accepted mean torque and viscous friction.
/// Order: shaft speed (rad/s), electromagnetic torque (N m), interval (s).
pub fn free_rotor_speed(omega: f64, torque_nm: f64, seconds: f64) -> f64 {
    const INERTIA_KG_M2: f64 = 1.0;
    const DRAG_NM_S_PER_RAD: f64 = 0.01;
    if !omega.is_finite() || !torque_nm.is_finite() || !seconds.is_finite() || seconds <= 0.0 {
        return omega;
    }
    let response = -(-DRAG_NM_S_PER_RAD * seconds / INERTIA_KG_M2).exp_m1();
    omega + (torque_nm - DRAG_NM_S_PER_RAD * omega) * (response / DRAG_NM_S_PER_RAD)
}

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
#[derive(Clone, Copy)]
struct Sequence {
    conductance: f64,
    susceptance: f64,
    torque_per_volt_squared: f64,
}

// These two slip responses are independent of terminal amplitudes and rotor
// loading. The same pair serves every iterate of the passive load search.
#[derive(Clone, Copy)]
struct Slip {
    direction: f64,
    reactance_ohms: f64,
    coupling: f64,
}

impl Slip {
    fn at(self, w: f64, r: f64, l: f64, rotor_ohms: f64) -> Sequence {
        let rotor_norm = rotor_ohms * rotor_ohms + self.reactance_ohms * self.reactance_ohms;
        let coupling = self.coupling / rotor_norm;
        let real = r + w * coupling * rotor_ohms;
        let imag = w * (l - coupling * self.reactance_ohms);
        let norm = real * real + imag * imag;
        Sequence {
            conductance: real / norm,
            susceptance: -imag / norm,
            torque_per_volt_squared: -self.direction * coupling * rotor_ohms / norm,
        }
    }
}

#[derive(Clone, Copy)]
struct Machine {
    slips: [Slip; 2],
    full_load: [Sequence; 2],
}

impl Machine {
    fn compile(w: f64, omega: f64, r: f64, l: f64, m: f64) -> Self {
        let slips = [1., -1.].map(|direction| {
            let slip = w + direction * omega;
            Slip {
                direction,
                reactance_ohms: slip * l,
                coupling: slip * m * m,
            }
        });
        Self {
            slips,
            full_load: slips.map(|s| s.at(w, r, l, r)),
        }
    }
}

enum Supply {
    Capacitor { volts: f64, xc: f64 },
    ThreePhase([f64; 2]),
}

// Transform the actual terminal phasors once per request. Only machine
// constants and normalized full-load coefficients are shared across domains.
struct OperatingPoint {
    w: f64,
    r: f64,
    l: f64,
    machine: Machine,
    supply: Supply,
}

impl OperatingPoint {
    fn new(
        supply: &[f64],
        hz: f64,
        omega: f64,
        r: f64,
        l: f64,
        m: f64,
        farads: f64,
    ) -> Option<Self> {
        let w = TAU * hz;
        if !(w > 0. && r > 0. && l > m && m > 0.) {
            return None;
        }
        let supply = match supply {
            [volts, _] if farads > 0. => Supply::Capacitor {
                volts: *volts,
                xc: 0.5 / (w * farads),
            },
            [_, _, _, _, _, _] => Supply::ThreePhase([1., -1.].map(|sign| {
                let mut re = 0.0;
                let mut im = 0.0;
                for (axis, pair) in supply.chunks_exact(2).enumerate() {
                    let (sin, cos) = (pair[1] - sign * TAU * axis as f64 / 3.0).sin_cos();
                    re += pair[0] * cos;
                    im += pair[0] * sin;
                }
                (re * re + im * im) / 3.0
            })),
            _ => return None,
        };
        let machine = super::catalog::coefficients!(
            [w, omega, r, l, m],
            Machine::compile(w, omega, r, l, m),
            5,
            Machine
        );
        Some(Self {
            w,
            r,
            l,
            machine,
            supply,
        })
    }

    fn torque(&self, rotor_ohms: f64) -> f64 {
        if !(rotor_ohms > 0.) {
            return 0.;
        }
        let [positive, negative] = if rotor_ohms == self.r {
            self.machine.full_load
        } else {
            self.machine
                .slips
                .map(|s| s.at(self.w, self.r, self.l, rotor_ohms))
        };
        let [forward, reverse] = match self.supply {
            Supply::ThreePhase(modes) => modes,
            Supply::Capacitor { volts, xc } => {
                // Vaux = Vmain - Zc * Iaux. Refer both counter-rotating
                // admittances to the stationary axes before applying Zc.
                let nr = 1.0 - xc * (positive.conductance - negative.conductance);
                let ni = -xc * (positive.susceptance - negative.susceptance);
                let dr = 1.0 + xc * (positive.susceptance + negative.susceptance);
                let di = -xc * (positive.conductance + negative.conductance);
                let norm = dr * dr + di * di;
                let aux_real = (nr * dr + ni * di) / norm;
                let aux_imag = (ni * dr - nr * di) / norm;
                [1., -1.].map(|sign| {
                    0.5 * volts * volts * ((1.0 + sign * aux_imag).powi(2) + aux_real.powi(2))
                })
            }
        };
        let torque =
            positive.torque_per_volt_squared * forward + negative.torque_per_volt_squared * reverse;
        if torque.is_finite() { torque } else { 0.0 }
    }
}

/// Mechanical omega in rad/s becomes electrical omega via pole_pairs. Multiply the
/// resulting torque by the same factor to preserve shaft power.
/// Terminal readings are ordered (RMS volts, phase radians) by supply axis.
/// A single supply feeds a second stator axis through its permanent capacitor.
pub fn induction_torque(
    supply: &[f64],
    hz: f64,
    omega: f64,
    pole_pairs: f64,
    r: f64,
    rotor_ohms: f64,
    l: f64,
    m: f64,
    farads: f64,
) -> f64 {
    OperatingPoint::new(supply, hz, pole_pairs * omega, r, l, m, farads)
        .map_or(0., |point| pole_pairs * point.torque(rotor_ohms))
}

/// Select a passive rotor resistance at fixed slip. Stator magnetizing current
/// still flows at idle. The finite idle resistance avoids opening stored flux.
pub fn rotor_resistance(
    supply: &[f64],
    hz: f64,
    omega: f64,
    pole_pairs: f64,
    r: f64,
    l: f64,
    m: f64,
    farads: f64,
    load: f64,
) -> f64 {
    if !(0.0..1.0).contains(&load) || omega == 0.0 {
        return r;
    }
    let Some(point) = OperatingPoint::new(supply, hz, pole_pairs * omega, r, l, m, farads) else {
        return r;
    };
    let torque = |rotor| pole_pairs * point.torque(rotor) * omega.signum();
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
