//! Differential RF components. Each port current is positive into the component.
use super::{Evaluation, ResidualUnit};

// Two or three differential pairs, with the second terminal as common
// return. Only the local 7x7 or 11x11 prefix is active.
pub(crate) struct Stamp {
    n: usize,
    pub(crate) residual: [f64; 11],
    pub(crate) jacobian: [f64; 121],
    pub(crate) units: [ResidualUnit; 11],
    pub(crate) watts: f64,
}

impl Stamp {
    fn new(x: &[f64]) -> Self {
        let n = x.len();
        let mut stamp = Self {
            n,
            residual: [0.0; 11],
            jacobian: [0.0; 121],
            units: [ResidualUnit::Ampere; 11],
            watts: 0.0,
        };
        // Voltage rows contribute KCL. Terminal 1 is the reference for all local currents.
        for current in (2..n).step_by(2) {
            let node = if current == 2 { 0 } else { current - 1 };
            stamp.residual[node] += x[current];
            stamp.residual[1] -= x[current];
            stamp.derivative(node, current, 1.0);
            stamp.derivative(1, current, -1.0);
        }
        stamp
    }
    fn derivative(&mut self, row: usize, col: usize, value: f64) {
        self.jacobian[row * self.n + col] += value;
    }
    fn equation(&mut self, row: usize, residual: f64, derivatives: &[(usize, f64)]) {
        self.residual[row] = residual;
        for &(col, value) in derivatives {
            self.derivative(row, col, value);
        }
    }
    pub(super) fn finish(self) -> Evaluation {
        Evaluation {
            residual_units: self.units[..self.n].to_vec(),
            residual: self.residual[..self.n].to_vec(),
            residual_jacobian: super::jacobian_values(&self.jacobian[..self.n * self.n]),
            charge: vec![0.0; self.n],
            charge_jacobian: super::zero_jacobian(self.n * self.n),
            stored_joules: 0.0,
            dissipated_watts: self.watts,
        }
    }
}

// Pairs are supply, output, then high-impedance control. The ideal converter exchanges
// equal and opposite power with its supply. Source and output resistances live in the circuit.
pub(crate) fn controlled_gain(x: &[f64], full_scale: f64, bias: f64, span: f64) -> Stamp {
    let supply = x[0] - x[1];
    let control = (x[7] - x[9]) / full_scale;
    let gain = bias + span * control.clamp(-1.0, 1.0);
    let slope = if control.abs() < 1.0 {
        span / full_scale
    } else {
        0.0
    };
    let mut s = Stamp::new(x);
    s.units[2] = ResidualUnit::Volt;
    s.equation(
        2,
        x[3] - x[5] - gain * supply,
        &[
            (3, 1.0),
            (5, -1.0),
            (0, -gain),
            (1, gain),
            (7, -slope * supply),
            (9, slope * supply),
        ],
    );
    s.equation(
        4,
        x[2] + gain * x[4],
        &[(2, 1.0), (4, gain), (7, slope * x[4]), (9, -slope * x[4])],
    );
    s.equation(6, x[4] + x[6], &[(4, 1.0), (6, 1.0)]);
    s.equation(8, x[8], &[(8, 1.0)]);
    s.equation(10, x[10], &[(10, 1.0)]);
    s
}

pub(crate) fn turns(x: &[f64], gain: f64) -> Stamp {
    let mut s = Stamp::new(x);
    s.units[2] = ResidualUnit::Volt;
    s.equation(
        2,
        x[3] - x[5] - gain * (x[0] - x[1]),
        &[(0, -gain), (1, gain), (3, 1.0), (5, -1.0)],
    );
    s.equation(4, x[2] + gain * x[4], &[(2, 1.0), (4, gain)]);
    s.equation(6, x[4] + x[6], &[(4, 1.0), (6, 1.0)]);
    s
}

// The symmetric pair admittance has eigenvalues g*(1 +/- coupling), both positive.
pub(crate) fn antenna_pair(x: &[f64], g: f64, coupling: f64) -> Stamp {
    let a = x[0] - x[1];
    let b = x[3] - x[5];
    let mutual = g * coupling;
    let mut s = Stamp::new(x);
    s.equation(
        2,
        x[2] - g * a + mutual * b,
        &[(2, 1.0), (0, -g), (1, g), (3, mutual), (5, -mutual)],
    );
    s.equation(
        4,
        x[4] - g * b + mutual * a,
        &[(4, 1.0), (3, -g), (5, g), (0, mutual), (1, -mutual)],
    );
    s.equation(6, x[4] + x[6], &[(4, 1.0), (6, 1.0)]);
    s.watts = 0.5 * g * ((1.0 - coupling) * (a + b).powi(2) + (1.0 + coupling) * (a - b).powi(2));
    s
}
