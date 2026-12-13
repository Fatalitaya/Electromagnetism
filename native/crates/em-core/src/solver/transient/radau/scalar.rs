//! Scalar rows of a fixed collocation matrix. Parameter edits rebuild the
//! owning StageDevices, while phase and storage increments remain trial-local.
use super::*;
use crate::model::ResidualUnit::{Ampere, Volt};
use crate::solver::newton::residual_tolerance;

#[derive(Clone, Copy)]
enum Law {
    Ohms(f64),
    Farads(f64),
    Henries(f64),
    Volts(f64),
    Alternating,
}

pub(super) struct Scalar {
    a: Option<usize>,
    b: Option<usize>,
    current: usize,
    temperature: Option<usize>,
    law: Law,
}

impl Scalar {
    pub(super) fn compile(element: &Element, map: &[Option<usize>]) -> Option<Self> {
        let law = match *element {
            Element::Resistor { ohms } => Law::Ohms(ohms),
            Element::ThermalResistor(m) if m.coefficient_per_kelvin == 0.0 => {
                Law::Ohms(m.ambient_ohms)
            }
            Element::Capacitor { farads } => Law::Farads(farads),
            Element::Inductor { henries } => Law::Henries(henries),
            Element::DcVoltageSource { volts } => Law::Volts(volts),
            Element::AcShaft { .. } | Element::SineVoltageSource { .. } => Law::Alternating,
            _ => return None,
        };
        Some(Self {
            a: map[0],
            b: map[1],
            current: map[2]?,
            temperature: map.get(3).copied().flatten(),
            law,
        })
    }

    #[inline(always)]
    pub(super) fn stamp(
        &self,
        x: &[f64],
        increments: &[f64],
        at_anchor: bool,
        weights: [[f64; 2]; 2],
        residual: &mut [f64],
        tolerance: &mut [f64],
        before: &dc::BranchOperatingPoint,
        initial: impl Fn() -> Option<f64>,
        forcing: impl Fn() -> Option<[[f64; 2]; 2]>,
        source: impl Fn(usize) -> Result<f64, SolveError>,
    ) -> Result<(), SolveError> {
        let n = x.len() / 2;
        let drop = |v: &[f64], offset: usize| {
            self.a.map_or(0.0, |r| v[offset + r]) - self.b.map_or(0.0, |r| v[offset + r])
        };
        let storage = matches!(self.law, Law::Farads(_) | Law::Henries(_));
        let changes = if at_anchor {
            [0.0; 2]
        } else {
            [0, n].map(|offset| match self.law {
                Law::Farads(c) => -c * drop(increments, offset),
                Law::Henries(l) => -l * increments[offset + self.current],
                _ => 0.0,
            })
        };
        let mut constraint = 0.0;
        for (s, offset) in [0, n].into_iter().enumerate() {
            let row = offset + self.current;
            let amps = x[row];
            if s == 0 || !at_anchor || matches!(self.law, Law::Alternating) {
                constraint = match self.law {
                    Law::Ohms(r) => drop(x, offset) - r * amps,
                    Law::Farads(_) => amps,
                    Law::Henries(_) => drop(x, offset),
                    Law::Volts(v) => drop(x, offset) - v,
                    Law::Alternating => drop(x, offset) - source(s)?,
                };
                if !constraint.is_finite() || !amps.is_finite() {
                    return Err(rejected("Non-finite scalar stage").into());
                }
            }
            if let Some(r) = self.temperature {
                residual[offset + r] += x[offset + r] - before.local_values[3];
                if at_anchor {
                    tolerance[offset + r] = 1e-8;
                }
            }
            for (pin, current) in [(self.a, amps), (self.b, -amps)] {
                if let Some(r) = pin {
                    residual[offset + r] += current;
                    if at_anchor {
                        tolerance[offset + r] = residual_tolerance(&Ampere);
                    }
                }
            }
            residual[row] += constraint;
            if at_anchor {
                tolerance[row] = residual_tolerance(if matches!(self.law, Law::Farads(_)) {
                    &Ampere
                } else {
                    &Volt
                });
            }
            if storage {
                if let Some(value) = initial() {
                    residual[row] += [0.5, -1.0][s] * value;
                }
                if let Some(terms) = forcing() {
                    residual[row] += terms[s][0];
                }
                if !at_anchor {
                    for j in 0..2 {
                        residual[row] += weights[s][j] * changes[j];
                    }
                }
            }
        }
        Ok(())
    }
}

// With affine storage the stage equations use only increments. The
// cutset condition still depends on the magnitude of the accepted flux.
pub(super) struct AffineStorage(Vec<usize>);

impl AffineStorage {
    pub(super) fn compile(branches: &[DcBranch]) -> Option<Self> {
        if branches.len() > 256 {
            return None;
        }
        let mut magnetic = Vec::new();
        for (i, b) in branches.iter().enumerate() {
            match b.element {
                Element::Inductor { .. } | Element::Windings(_) => magnetic.push(i),
                Element::ThermalResistor(_)
                | Element::Rectifier(_)
                | Element::Capacitor { .. }
                | Element::DcVoltageSource { .. }
                | Element::SineVoltageSource { .. }
                | Element::AcShaft { .. }
                | Element::Meter { .. }
                | Element::Diode { .. }
                | Element::Mixer { .. }
                | Element::ControlledGain { .. }
                | Element::AntennaPair { .. }
                | Element::Resistor { .. } => {}
                _ => return None,
            }
        }
        Some(Self(magnetic))
    }

    pub(super) fn stiff(&self, seed: &AcceptedState, branches: &[DcBranch], h: f64) -> bool {
        let stiff = |flux: f64| StorageHistory::stiff_flux(flux, h);
        self.0.iter().any(|&i| {
            let point = &seed.operating_point.branches[i];
            match branches[i].element {
                Element::Inductor { henries } => stiff(henries * point.current),
                Element::Windings(m) => {
                    let x = &point.local_values;
                    let (p, s) = m.fluxes(x[2], x[4]);
                    stiff(p) || stiff(s)
                }
                _ => unreachable!(),
            }
        })
    }
}
