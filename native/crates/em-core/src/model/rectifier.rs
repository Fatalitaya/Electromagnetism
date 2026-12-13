//! The forward junction follows the Shockley equation. Reverse breakdown and junction losses couple
//! to a thermal body.
use super::{Evaluation, ResidualUnit, element::rejected, thermal::ThermalResistor};
use em_protocol::contract::Diagnostic;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rectifier {
    pub knee_volts: f64,
    pub slope_ohms: f64,
    pub watts: f64,
    pub damage: bool,
}

impl Rectifier {
    pub(crate) const FORWARD_THERMAL_VOLTS: f64 = 0.05;
    pub(crate) const FORWARD_SATURATION_AMPERES: f64 = 1e-9;

    const BREAKDOWN_WIDTH_VOLTS: f64 = 0.04;

    // Predictor only. Require both leakage and differential conductance to
    // be negligible. The original stage residual checks the complete law.
    pub(crate) fn reverse_predictor(self, u: f64, allow_approximation: bool) -> bool {
        let cutoff = super::catalog::EXP_UNDERFLOW;
        if u / Self::FORWARD_THERMAL_VOLTS <= cutoff
            && -u - self.knee_volts <= cutoff * Self::BREAKDOWN_WIDTH_VOLTS
        {
            return true;
        }
        if !allow_approximation || u > -32. * Self::FORWARD_THERMAL_VOLTS {
            return false;
        }
        let (amps, slope) = self.characteristic(u);
        const MAX_ERROR_AMPS: f64 = 1e-18;
        const MAX_SLOPE_SIEMENS: f64 = 1e-18;
        (amps + Self::FORWARD_SATURATION_AMPERES).abs() < MAX_ERROR_AMPS
            && slope.abs() < MAX_SLOPE_SIEMENS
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
        if [self.knee_volts, self.slope_ohms, self.watts]
            .iter()
            .any(|v| !v.is_finite() || *v <= 0.0)
        {
            return Err(rejected("Invalid rectifier rating"));
        }
        self.thermal().validate()
    }

    pub(crate) fn characteristic(self, u: f64) -> (f64, f64) {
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

    /// Linearized junction used only to predict a bridge Newton iterate.
    #[cfg(feature = "pwl-rectifier")]
    pub(crate) fn segment(self, u: f64) -> (f64, f64) {
        let (forward, _, conductance) =
            super::catalog::rectifier_segment(u / Self::FORWARD_THERMAL_VOLTS);
        let width = Self::BREAKDOWN_WIDTH_VOLTS;
        let overdrive = -u - self.knee_volts;
        let (reverse, gain) = if overdrive >= width {
            (overdrive, 1.0)
        } else {
            let (_, value, gain) = super::catalog::rectifier_segment(overdrive / width - 1.0);
            (width * value, gain)
        };
        let zero = super::catalog::coefficients!(
            [self.knee_volts],
            width * super::catalog::rectifier_segment(-self.knee_volts / width - 1.0).1,
            1,
            f64
        );
        (
            Self::FORWARD_SATURATION_AMPERES * forward - (reverse - zero) / self.slope_ohms,
            Self::FORWARD_SATURATION_AMPERES * conductance / Self::FORWARD_THERMAL_VOLTS
                + gain / self.slope_ohms,
        )
    }

    pub(crate) fn balance(self, x: &[f64]) -> Result<super::thermal::ThermalBalance, Diagnostic> {
        self.validate()?;
        if x.len() != 4 || x.iter().any(|value| !value.is_finite()) {
            return Err(rejected("Invalid rectifier local values"));
        }
        let u = x[0] - x[1];
        let (amps, slope) = self.characteristic(u);
        let thermal = self.thermal();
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
            return Err(rejected("Non-finite rectifier candidate"));
        }
        Ok(super::thermal::ThermalBalance {
            residual,
            jacobian: jac,
            heat_joules: heat,
            cooling_watts: cooling,
        })
    }

    pub fn evaluate(self, x: &[f64]) -> Result<Evaluation, Diagnostic> {
        let balance = self.balance(x)?;
        let mut qjac = super::zero_jacobian(16);
        qjac[15] = self.thermal().heat_capacity_joules_per_kelvin;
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
}
