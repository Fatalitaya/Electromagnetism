//! Local values are `[va, vb, i, θ]`, with θ = T−Tambient. Accepted temperature rise is nonnegative. Heat stored relative to ambient is Cth·θ.
use super::{Evaluation, ResidualUnit, element::rejected};
use em_protocol::contract::Diagnostic;
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThermalResistor {
    pub ambient_ohms: f64,
    pub coefficient_per_kelvin: f64,
    pub heat_capacity_joules_per_kelvin: f64,
    pub conductance_watts_per_kelvin: f64,
    pub ambient_kelvin: f64,
    pub trip_kelvin: Option<f64>,
}
pub(crate) struct ThermalBalance {
    pub residual: [f64; 4],
    pub jacobian: [f64; 16],
    pub heat_joules: f64,
    pub cooling_watts: f64,
}

/// The dimensionless interval x = G * dt / C completely determines these
/// coefficients. Keep both exponentials for accuracy at small and large x.
#[derive(Clone, Copy)]
pub(crate) struct ThermalResponse {
    pub decay: f64,
    pub change: f64,
    pub mean_decay: f64,
    pub mean_change: f64,
}

impl ThermalResponse {
    fn calculate(x: f64) -> Self {
        let change = -(-x).exp_m1();
        let mean_decay = if x == 0.0 { 1.0 } else { change / x };
        let mean_change = if x < 1e-4 {
            x * (0.5 - x * (1.0 / 6.0 - x / 24.0))
        } else {
            1.0 - mean_decay
        };
        Self {
            decay: (-x).exp(),
            change,
            mean_decay,
            mean_change,
        }
    }

    pub(crate) fn at(x: f64) -> Self {
        // Direct mapping avoids lock traffic between workers once a family
        // of wire or contact time constants is warm. Collisions only evict.
        type Slot = Option<(u64, ThermalResponse)>;
        thread_local! {
            static LOCAL: [std::cell::Cell<Slot>; 64] =
                const { [const { std::cell::Cell::new(None) }; 64] };
        }
        static SHARED: [std::sync::Mutex<Slot>; 256] = [const { std::sync::Mutex::new(None) }; 256];
        let key = x.to_bits();
        let hash = ((key ^ (key >> 32)).wrapping_mul(0x9e3779b97f4a7c15) >> 56) as usize;
        LOCAL.with(|local| {
            let slot = &local[hash % local.len()];
            if let Some((k, value)) = slot.get()
                && k == key
            {
                return value;
            }
            let value = if let Ok(mut shared) = SHARED[hash].try_lock() {
                match *shared {
                    Some((k, value)) if k == key => value,
                    _ => {
                        let value = Self::calculate(x);
                        *shared = Some((key, value));
                        value
                    }
                }
            } else {
                Self::calculate(x)
            };
            slot.set(Some((key, value)));
            value
        })
    }
}

impl ThermalResistor {
    /// Temperature rise per watt for a constant-power subinterval.
    pub(crate) fn response_kelvin_per_watt(self, seconds: f64) -> f64 {
        let g = self.conductance_watts_per_kelvin;
        let rate = seconds / self.heat_capacity_joules_per_kelvin;
        if g > 0. {
            ThermalResponse::at(rate * g).change / g
        } else {
            rate
        }
    }

    pub(crate) fn temperature_change(self, rise_kelvin: f64, watts: f64, seconds: f64) -> f64 {
        self.response_kelvin_per_watt(seconds)
            * (watts - self.conductance_watts_per_kelvin * rise_kelvin)
    }

    fn base_parameters(self) -> [f64; 5] {
        [
            self.ambient_ohms,
            self.coefficient_per_kelvin,
            self.heat_capacity_joules_per_kelvin,
            self.conductance_watts_per_kelvin,
            self.ambient_kelvin,
        ]
    }
    pub fn parameters(self) -> Vec<f64> {
        let mut parameters = self.base_parameters().to_vec();
        if let Some(trip) = self.trip_kelvin {
            parameters.push(trip);
        }
        parameters
    }
    pub fn validate(self) -> Result<(), Diagnostic> {
        if self.base_parameters().iter().any(|p| !p.is_finite())
            || self.ambient_ohms <= 0.0
            || self.coefficient_per_kelvin < 0.0
            || self.heat_capacity_joules_per_kelvin <= 0.0
            || self.conductance_watts_per_kelvin <= 0.0
            || self.ambient_kelvin <= 0.0
            || self
                .trip_kelvin
                .is_some_and(|t| !t.is_finite() || t <= self.ambient_kelvin)
        {
            return Err(rejected(
                "Thermal resistance requires positive R/C/G/ambient and nonnegative temperature coefficient",
            ));
        }
        Ok(())
    }
    pub(crate) fn balance(self, x: &[f64]) -> Result<ThermalBalance, Diagnostic> {
        self.validate()?;
        if x.len() != 4
            || x.iter().any(|v| !v.is_finite())
            || !(self.ambient_kelvin + x[3]).is_finite()
        {
            return Err(rejected("Thermal candidate must be finite"));
        }
        let dr = self.ambient_ohms * self.coefficient_per_kelvin;
        let resistance = self.ambient_ohms + dr * x[3];
        // Newton iterates may leave the physical temperature range temporarily. Check the
        // converged point, since clipping intermediate values would change both equations and
        // Jacobian.
        if resistance <= 0.0 {
            return Err(rejected(
                "Thermal candidate resistance must remain positive",
            ));
        }
        let current = x[2];
        let cooling = self.conductance_watts_per_kelvin * x[3];
        let heat = self.heat_capacity_joules_per_kelvin * x[3];
        let residual = [
            current,
            -current,
            x[0] - x[1] - resistance * current,
            cooling - resistance * current * current,
        ];
        let jacobian = [
            0.0,
            0.0,
            1.0,
            0.0,
            0.0,
            0.0,
            -1.0,
            0.0,
            1.0,
            -1.0,
            -resistance,
            -dr * current,
            0.0,
            0.0,
            -2.0 * resistance * current,
            self.conductance_watts_per_kelvin - dr * current * current,
        ];
        if residual.iter().chain(&jacobian).any(|v| !v.is_finite()) || !heat.is_finite() {
            return Err(rejected("Non-finite electrothermal candidate"));
        }
        Ok(ThermalBalance {
            residual,
            jacobian,
            heat_joules: heat,
            cooling_watts: cooling,
        })
    }

    pub fn evaluate(self, x: &[f64]) -> Result<Evaluation, Diagnostic> {
        let balance = self.balance(x)?;
        let mut qjac = super::zero_jacobian(16);
        qjac[15] = self.heat_capacity_joules_per_kelvin;
        Ok(Evaluation {
            residual: balance.residual.to_vec(),
            charge: vec![0.0, 0.0, 0.0, balance.heat_joules],
            residual_jacobian: super::jacobian_values(&balance.jacobian),
            charge_jacobian: qjac,
            residual_units: vec![
                ResidualUnit::Ampere,
                ResidualUnit::Ampere,
                ResidualUnit::Volt,
                ResidualUnit::Watt,
            ],
            stored_joules: balance.heat_joules,
            dissipated_watts: balance.cooling_watts,
        })
    }
}
