//! Device models define port orientation and validate SI parameters here. DC, transient and
//! frequency-domain solvers share their equations.

use em_protocol::contract::Diagnostic;

pub mod bipolar;
pub mod element;
pub mod mosfet;
pub mod motor;
mod parameters;
mod storage;

pub mod catalog;
use catalog::junction_exponent;

/// Unit of F + dQ/dt. Multiply by seconds to obtain the unit of Q.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResidualUnit {
    Ampere,
    Volt,
    VoltSquared,
    Watt,
    Kelvin,
}

/// Physical unit of one solution unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownUnit {
    Volt,
    Ampere,
    Kelvin,
    VoltSquared,
}

impl UnknownUnit {
    pub fn absolute_tolerance(self) -> f64 {
        match self {
            Self::Volt | Self::VoltSquared => 1e-10,
            Self::Ampere => 1e-12,
            Self::Kelvin => 1e-8,
        }
    }
}

/// Solvers share this constitutive evaluation. The Jacobian has unknown_count² entries in row-major
/// order.
pub struct Evaluation {
    pub residual_units: Vec<ResidualUnit>,
    pub charge: Vec<f64>,
    pub residual: Vec<f64>,
    pub charge_jacobian: Vec<f64>,
    pub residual_jacobian: Vec<f64>,
    pub stored_joules: f64,
    pub dissipated_watts: f64,
}

// A two-stage residual evaluation holds four Jacobians concurrently. Workers
// own their buffers even when a cooperative solve suspends on another thread.
thread_local! {
    static JACOBIANS: std::cell::RefCell<Vec<Vec<f64>>> = const {
        std::cell::RefCell::new(Vec::new())
    };
}

fn jacobian_buffer() -> Vec<f64> {
    JACOBIANS.with_borrow_mut(|buffers| buffers.pop().unwrap_or_default())
}

fn zero_jacobian(entries: usize) -> Vec<f64> {
    let mut values = jacobian_buffer();
    values.resize(entries, 0.0);
    values
}

fn jacobian_values(entries: &[f64]) -> Vec<f64> {
    let mut values = jacobian_buffer();
    values.extend_from_slice(entries);
    values
}

impl Evaluation {
    pub(crate) fn into_charge(mut self) -> Vec<f64> {
        std::mem::take(&mut self.charge)
    }
}

type LocalRows = (Vec<f64>, Vec<f64>, Vec<ResidualUnit>);
thread_local! {
    static LOCAL_ROWS: std::cell::RefCell<Vec<LocalRows>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn local_rows() -> LocalRows {
    if crate::solver::experiment::options().workspace {
        return LOCAL_ROWS.with_borrow_mut(|pool| pool.pop().unwrap_or_default());
    }
    LocalRows::default()
}

impl Drop for Evaluation {
    fn drop(&mut self) {
        if self.residual.len() == 3 && crate::solver::experiment::options().workspace {
            let _ = LOCAL_ROWS.try_with(|pool| {
                let mut pool = pool.borrow_mut();
                if pool.len() < 4 {
                    pool.push((
                        std::mem::take(&mut self.residual),
                        std::mem::take(&mut self.charge),
                        std::mem::take(&mut self.residual_units),
                    ));
                }
            });
        }
        let _ = JACOBIANS.try_with(|buffers| {
            let mut buffers = buffers.borrow_mut();
            for matrix in [&mut self.residual_jacobian, &mut self.charge_jacobian] {
                if buffers.len() < 4 && matrix.capacity() != 0 {
                    matrix.clear();
                    buffers.push(std::mem::take(matrix));
                }
            }
        });
    }
}

pub trait DeviceModel {
    fn unknown_count(&self) -> usize;
    /// Candidate evaluation reads history. Energy is committed when the candidate is accepted.
    fn evaluate(&self, values: &[f64], time_seconds: f64) -> Result<Evaluation, Diagnostic>;
}

pub mod windings;

pub mod arc;
pub mod audio;
pub mod broadcast;
pub(crate) mod radio_ports;
pub mod rectifier;
pub mod regulator;
pub mod tapped;
pub mod thermal;
