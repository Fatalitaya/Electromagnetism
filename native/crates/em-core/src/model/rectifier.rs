//! Continuous affine power junctions. Reverse breakdown and junction losses couple
//! to a thermal body.
use super::{Evaluation, ResidualUnit, element::rejected, thermal::ThermalResistor};
use em_protocol::contract::Diagnostic;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rectifier {
    pub knee_volts: f64,
    pub slope_ohms: f64,
    pub watts: f64,
    pub damage: bool,
    pub forward_amperes: f64,
}

impl Rectifier {
    pub(crate) const FORWARD_THERMAL_VOLTS: f64 = 0.05;
    pub(crate) const FORWARD_SATURATION_AMPERES: f64 = 1e-9;

    const FORWARD_VOLTS: f64 = 0.7;
    const DETECTOR_POINTS: [(f64, f64); 4] = [
        (0.1, 6.389056099e-9),
        (0.3, 4.024287935e-7),
        (0.5, 2.202546579e-5),
        (Self::FORWARD_VOLTS, 0.001202603284),
    ];

    fn weak_signal(self) -> bool {
        self.knee_volts == 120.0
    }

    pub(crate) fn boundaries(self) -> [(&'static str, f64); 3] {
        [
            ("polarity", 0.0),
            ("forward", Self::FORWARD_VOLTS),
            ("breakdown", -self.breakdown()),
        ]
    }

    /// Main conducting direction. Weak-signal secants inside the blocking
    /// interval still use their own slopes when evaluating the junction.
    pub(crate) fn conduction(self, volts: f64) -> i8 {
        if volts <= -self.breakdown() {
            -1
        } else if volts >= Self::FORWARD_VOLTS {
            1
        } else {
            0
        }
    }

    pub(crate) fn leakage_only(self, highest_blocked_volts: f64) -> bool {
        !self.weak_signal() || highest_blocked_volts < 0.
    }

    const BREAKDOWN_WIDTH_VOLTS: f64 = 0.04;

    pub(crate) const OFF_SIEMENS: f64 = 2e-8;

    pub(crate) fn breakdown(self) -> f64 {
        self.knee_volts / (1.0 - Self::OFF_SIEMENS * self.slope_ohms)
    }

    /// A bit per affine region, for cycle qualification across commutations.
    pub(crate) fn region(self, volts: f64) -> u8 {
        match self.conduction(volts) {
            -1 => 1,
            1 => 64,
            _ if self.leakage_only(volts) => 2,
            _ => 4 << Self::DETECTOR_POINTS.partition_point(|&(v, _)| v <= volts),
        }
    }

    pub(crate) fn reverse_predictor(self, u: f64) -> bool {
        u < 0.0 && u > -self.breakdown()
    }

    pub fn thermal(self) -> ThermalResistor {
        // Rated power produces a 100 K equilibrium rise with a one-second thermal time constant.
        ThermalResistor {
            ambient_ohms: 1.0,
            coefficient_per_kelvin: 0.0,
            heat_capacity_joules_per_kelvin: self.watts / 100.0,
            conductance_watts_per_kelvin: self.watts / 100.0,
            ambient_kelvin: 293.15,
            trip_kelvin: self.damage.then_some(393.15),
        }
    }

    pub fn validate(self) -> Result<(), Diagnostic> {
        if [
            self.knee_volts,
            self.slope_ohms,
            self.watts,
            self.forward_amperes,
        ]
        .iter()
        .any(|v| !v.is_finite() || *v <= 0.0)
        {
            return Err(rejected("Invalid rectifier rating"));
        }
        if self.forward_amperes < 0.01
            || self.forward_amperes > 1e6
            || self.knee_volts < 0.05
            || self.slope_ohms * Self::OFF_SIEMENS >= 1.0
        {
            return Err(rejected("Unsupported rectifier calibration"));
        }
        self.thermal().validate()
    }

    pub(crate) fn characteristic(self, u: f64) -> (f64, f64) {
        // Finite off resistance keeps floating, interrupted windings
        // determinate. The avalanche line includes the zener test point.
        let knee = self.breakdown();
        if u <= -knee {
            let g = self.slope_ohms.recip();
            return ((u + self.knee_volts) * g, g);
        }
        if u < 0.0 {
            return (u * Self::OFF_SIEMENS, Self::OFF_SIEMENS);
        }
        // Secants of the original 50 mV junction. Retain weak signal
        // detection on the ordinary part and calibrate the last slope at In.
        let rated = self.forward_amperes;
        let mut start = (0.0, 0.0);
        let power = [(Self::FORWARD_VOLTS, Self::FORWARD_VOLTS * Self::OFF_SIEMENS)];
        let points = if self.weak_signal() {
            &Self::DETECTOR_POINTS[..]
        } else {
            &power[..]
        };
        for &(v, i) in points {
            if u < v {
                let g = (i - start.1) / (v - start.0);
                return (start.1 + g * (u - start.0), g);
            }
            start = (v, i);
        }
        let rated_v = super::catalog::coefficients!([rated], 0.05 * (rated / 1e-9).ln_1p(), 1, f64);
        let g = (rated - start.1) / (rated_v - start.0);
        (start.1 + g * (u - start.0), g)
    }

    // Only used to audit the algebraic constraint before migrating a save.
    pub(crate) fn legacy_characteristic(self, u: f64) -> (f64, f64) {
        let width = Self::BREAKDOWN_WIDTH_VOLTS;
        let overdrive = -u - self.knee_volts;
        let (excess, exp) = super::junction_exponent(u / Self::FORWARD_THERMAL_VOLTS);
        // Skip breakdown only when both its gain and the zero-bias offset
        // already round to zero in f64. The slope resistance is positive.
        let cutoff = super::catalog::EXP_UNDERFLOW * width;
        if overdrive <= cutoff && -self.knee_volts <= cutoff {
            return (
                Self::FORWARD_SATURATION_AMPERES * excess,
                Self::FORWARD_SATURATION_AMPERES * exp / Self::FORWARD_THERMAL_VOLTS,
            );
        }
        // Match current and differential conductance where breakdown meets the rated linear slope
        // so small reverse currents remain resolvable with junction capacitance.
        let (reverse_volts, reverse_gain) = if overdrive >= width {
            (overdrive, 1.0)
        } else {
            let gain = (overdrive / width - 1.0).exp();
            (width * gain, gain)
        };
        let zero_bias = super::catalog::coefficients!(
            [self.knee_volts],
            width * (-self.knee_volts / width - 1.0).exp(),
            1,
            f64
        );
        let amps = Self::FORWARD_SATURATION_AMPERES * excess
            - (reverse_volts - zero_bias) / self.slope_ohms;
        let slope = Self::FORWARD_SATURATION_AMPERES * exp / Self::FORWARD_THERMAL_VOLTS
            + reverse_gain / self.slope_ohms;
        (amps, slope)
    }

    pub(crate) fn balance(self, x: &[f64]) -> Result<super::thermal::ThermalBalance, Diagnostic> {
        self.validate()?;
        if x.len() != 4 || x.iter().any(|value| !value.is_finite()) {
            return Err(rejected("Invalid rectifier local values"));
        }
        let u = x[0] - x[1];
        let (amps, slope) = self.characteristic(u);
        junction_balance(self.thermal(), x, amps, slope)
    }

    pub fn evaluate(self, x: &[f64]) -> Result<Evaluation, Diagnostic> {
        let balance = self.balance(x)?;
        junction_evaluation(self.thermal(), balance)
    }
}

/// Bilateral dielectric clamp. Retain the original insulation heat capacity
/// and cooling time across migration. Below withstand the gap is open.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Insulation {
    pub withstand_volts: f64,
    pub dynamic_ohms: f64,
    pub damage: bool,
}

impl Insulation {
    pub(crate) fn conduction(self, volts: f64) -> i8 {
        if volts.abs() <= self.withstand_volts {
            0
        } else {
            volts.signum() as i8
        }
    }

    pub(crate) fn characteristic(self, volts: f64) -> (f64, f64) {
        let excess = volts.abs() - self.withstand_volts;
        if excess <= 0.0 {
            return (0.0, 0.0);
        }
        let gain = self.dynamic_ohms.recip();
        ((gain * excess).copysign(volts), gain)
    }

    pub fn thermal(self) -> ThermalResistor {
        let cooling = self.withstand_volts.powi(2) / 1e11;
        ThermalResistor {
            ambient_ohms: self.dynamic_ohms,
            coefficient_per_kelvin: 0.0,
            heat_capacity_joules_per_kelvin: cooling,
            conductance_watts_per_kelvin: cooling,
            ambient_kelvin: 293.15,
            trip_kelvin: self.damage.then_some(393.15),
        }
    }

    pub fn validate(self) -> Result<(), Diagnostic> {
        if !self.withstand_volts.is_finite() || self.withstand_volts <= 0.0 {
            return Err(rejected("Invalid insulation withstand voltage"));
        }
        self.thermal().validate()
    }

    pub fn evaluate(self, x: &[f64]) -> Result<Evaluation, Diagnostic> {
        junction_evaluation(self.thermal(), self.balance(x)?)
    }

    pub(crate) fn balance(self, x: &[f64]) -> Result<super::thermal::ThermalBalance, Diagnostic> {
        self.validate()?;
        if x.len() != 4 || x.iter().any(|value| !value.is_finite()) {
            return Err(rejected("Invalid dielectric clamp values"));
        }
        let volts = x[0] - x[1];
        let (amps, slope) = self.characteristic(volts);
        let thermal = self.thermal();
        junction_balance(thermal, x, amps, slope)
    }
}

fn junction_balance(
    thermal: ThermalResistor,
    x: &[f64],
    amps: f64,
    slope: f64,
) -> Result<super::thermal::ThermalBalance, Diagnostic> {
    let u = x[0] - x[1];
    let g = thermal.conductance_watts_per_kelvin;
    let c = thermal.heat_capacity_joules_per_kelvin;
    let cooling = g * x[3];
    let heat = c * x[3];
    let power_slope = amps + u * slope;
    let residual = [x[2], -x[2], x[2] - amps, cooling - u * amps];
    let jac = [
        0.0,
        0.0,
        1.0,
        0.0,
        0.0,
        0.0,
        -1.0,
        0.0,
        -slope,
        slope,
        1.0,
        0.0,
        -power_slope,
        power_slope,
        0.0,
        g,
    ];
    if residual.iter().chain(&jac).any(|v| !v.is_finite()) || !heat.is_finite() {
        return Err(rejected("Non-finite junction candidate"));
    }
    Ok(super::thermal::ThermalBalance {
        residual,
        jacobian: jac,
        heat_joules: heat,
        cooling_watts: cooling,
    })
}

fn junction_evaluation(
    thermal: ThermalResistor,
    balance: super::thermal::ThermalBalance,
) -> Result<Evaluation, Diagnostic> {
    let mut qjac = super::zero_jacobian(16);
    qjac[15] = thermal.heat_capacity_joules_per_kelvin;
    Ok(Evaluation {
        residual: balance.residual.to_vec(),
        residual_jacobian: super::jacobian_values(&balance.jacobian),
        charge: vec![0.0, 0.0, 0.0, balance.heat_joules],
        charge_jacobian: qjac,
        residual_units: vec![
            ResidualUnit::Ampere,
            ResidualUnit::Ampere,
            ResidualUnit::Ampere,
            ResidualUnit::Watt,
        ],
        stored_joules: balance.heat_joules,
        dissipated_watts: balance.cooling_watts,
    })
}
