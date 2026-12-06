//! Differential RF components. Each port current is positive into the component.
use super::{Evaluation, ResidualUnit};

struct Stamp {
    n: usize,
    residual: Vec<f64>,
    jacobian: Vec<f64>,
    units: Vec<ResidualUnit>,
}

impl Stamp {
    fn new(x: &[f64]) -> Self {
        let n = x.len();
        let mut stamp = Self {
            n,
            residual: vec![0.0; n],
            jacobian: super::zero_jacobian(n * n),
            units: vec![ResidualUnit::Ampere; n],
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
    fn finish(self, watts: f64) -> Evaluation {
        Evaluation {
            residual_units: self.units,
            residual: self.residual,
            residual_jacobian: self.jacobian,
            charge: vec![0.0; self.n],
            charge_jacobian: super::zero_jacobian(self.n * self.n),
            stored_joules: 0.0,
            dissipated_watts: watts,
        }
    }
}

// Pairs are supply, output, then high-impedance control. The ideal converter exchanges
// equal and opposite power with its supply. Source and output resistances live in the circuit.
pub(super) fn controlled_gain(x: &[f64], full_scale: f64, bias: f64, span: f64) -> Evaluation {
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
    s.finish(0.0)
}

// The symmetric pair admittance has eigenvalues g*(1 +/- coupling), both positive.
pub(super) fn antenna_pair(x: &[f64], g: f64, coupling: f64) -> Evaluation {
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
    s.finish(0.5 * g * ((1.0 - coupling) * (a + b).powi(2) + (1.0 + coupling) * (a - b).powi(2)))
}
