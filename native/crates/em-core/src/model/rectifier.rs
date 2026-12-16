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
    /// Forward line intercept (V) and slope resistance (ohms) for stud packages.
    pub stud_forward: Option<(f64, f64)>,
}

impl Rectifier {
    const FORWARD_VOLTS: f64 = 0.7;
    const DETECTOR_POINTS: [(f64, f64); 4] = [
        (0.1, 6.389056099e-9),
        (0.3, 4.024287935e-7),
        (0.5, 2.202546579e-5),
        (Self::FORWARD_VOLTS, 0.001202603284),
    ];

    fn weak_signal(self) -> bool {
        self.stud_forward.is_none() && self.knee_volts == 120.0
    }

    fn forward_boundary(self) -> f64 {
        match self.stud_forward {
            // Intersect the affine on-state line with finite off-state leakage.
            Some((v, r)) => v / (1.0 - r * Self::OFF_SIEMENS),
            None => Self::FORWARD_VOLTS,
        }
    }

    pub(crate) fn boundaries(self) -> [(&'static str, f64); 3] {
        [
            ("polarity", 0.0),
            ("forward", self.forward_boundary()),
            ("breakdown", -self.breakdown()),
        ]
    }

    /// Main conducting direction. Weak-signal secants inside the blocking
    /// interval still use their own slopes when evaluating the junction.
    pub(crate) fn conduction(self, volts: f64) -> i8 {
        if volts <= -self.breakdown() {
            -1
        } else if volts >= self.forward_boundary() {
            1
        } else {
            0
        }
    }

    pub(crate) fn leakage_only(self, highest_blocked_volts: f64) -> bool {
        !self.weak_signal() || highest_blocked_volts < 0.
    }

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
        if let Some((v, r)) = self.stud_forward
            && (!v.is_finite()
                || v <= 0.0
                || !r.is_finite()
                || r <= 0.0
                || r * Self::OFF_SIEMENS >= 1.0)
        {
            return Err(rejected("Invalid stud forward characteristic"));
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
        if let Some((v, r)) = self.stud_forward {
            if u >= self.forward_boundary() {
                return ((u - v) / r, r.recip());
            }
            return (u * Self::OFF_SIEMENS, Self::OFF_SIEMENS);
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

/// Bilateral dielectric clamp. Below withstand the gap is open.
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
