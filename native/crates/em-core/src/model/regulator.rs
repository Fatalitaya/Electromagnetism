//! The common-return regulator adjusts a lossless ratio using a finite-response RMS detector.
//! Winding inductance and copper loss occupy separate branches.
use super::{Evaluation, ResidualUnit, element::rejected};
use em_protocol::contract::Diagnostic;
pub(super) const DETECTOR_ROW: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Regulator {
    pub target: f64,
    pub seconds: f64,
    pub minimum: f64,
    pub maximum: f64,
}
impl Regulator {
    pub fn validate(self) -> Result<(), Diagnostic> {
        if [self.target, self.seconds, self.minimum, self.maximum]
            .iter()
            .any(|v| !v.is_finite() || *v <= 0.0)
            || self.maximum <= self.minimum
        {
            Err(rejected("Invalid regulator parameters"))
        } else {
            Ok(())
        }
    }
    pub(crate) fn gain_bounds(self) -> (f64, f64) {
        super::catalog::coefficients!(
            [self.target, self.minimum, self.maximum],
            (
                (self.target / self.maximum).powi(2),
                (self.target / self.minimum).powi(2)
            ),
            3,
            (f64, f64)
        )
    }

    pub(crate) fn gain(self, detector: f64) -> (f64, f64) {
        self.gain_in_bands(detector, self.gain_bounds())
    }

    // Detector state and both clamp thresholds are squared RMS volts.
    pub(crate) fn gain_in_bands(self, detector: f64, (lower, upper): (f64, f64)) -> (f64, f64) {
        let sensed = detector.max(1e-12);
        if sensed < lower {
            return (self.maximum, 0.0);
        }
        if sensed > upper {
            return (self.minimum, 0.0);
        }
        let requested = self.target / sensed.sqrt();
        let gain = requested.clamp(self.minimum, self.maximum);
        let derivative = if requested > self.minimum && requested < self.maximum && detector > 1e-12
        {
            -0.5 * gain / sensed
        } else {
            0.0
        };
        (gain, derivative)
    }

    pub fn evaluate(self, x: &[f64]) -> Result<Evaluation, Diagnostic> {
        self.validate()?;
        if x.len() != 6 || x.iter().any(|v| !v.is_finite()) {
            return Err(rejected("Invalid regulator candidate"));
        }
        let input = x[0] - x[1];
        let output = x[3] - x[1];
        let (gain, dg) = self.gain(x[DETECTOR_ROW]);
        let mut jac = super::zero_jacobian(36);
        jac[2] = 1.0;
        jac[8] = -1.0;
        jac[10] = -1.0;
        jac[12] = -gain;
        jac[13] = gain - 1.0;
        jac[15] = 1.0;
        jac[17] = -dg * input;
        jac[22] = 1.0;
        jac[26] = 1.0;
        jac[28] = gain;
        jac[29] = dg * x[4];
        jac[30] = -2.0 * input;
        jac[31] = 2.0 * input;
        jac[35] = 1.0;
        let mut q = vec![0.0; 6];
        q[DETECTOR_ROW] = self.seconds * x[DETECTOR_ROW];
        let mut qjac = super::zero_jacobian(36);
        qjac[35] = self.seconds;
        let mut units = vec![ResidualUnit::Ampere; 6];
        units[2] = ResidualUnit::Volt;
        units[DETECTOR_ROW] = ResidualUnit::VoltSquared;
        Ok(Evaluation {
            residual_units: units,
            residual: vec![
                x[2],
                -x[2] - x[4],
                output - gain * input,
                x[4],
                x[2] + gain * x[4],
                x[DETECTOR_ROW] - input * input,
            ],
            residual_jacobian: jac,
            charge: q,
            charge_jacobian: qjac,
            stored_joules: 0.0,
            dissipated_watts: 0.0,
        })
    }
}
