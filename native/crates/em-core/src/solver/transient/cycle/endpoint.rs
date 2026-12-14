//! A change in series resistance at fixed flux changes winding terminal
//! voltages. If the other branch drops can stay fixed, solve only for the
//! common voltage shifts of their connected components.
use super::*;
use crate::solver::{linear::PortSystem, newton::InitialVoltageRow};

pub(super) struct Correction {
    group: Vec<usize>,
    drivers: Vec<usize>,
    cutsets: Vec<InitialVoltageRow>,
    system: PortSystem,
}

impl Correction {
    pub(super) fn compile(c: &TransientCircuit, x: &[f64]) -> Option<Self> {
        let n = c.layout.node_count;
        let mut group: Vec<_> = (0..=n).collect();
        let mut drivers = Vec::new();
        let mut storage = InitialConditions::new();
        for (i, b) in c.branches.iter().enumerate() {
            let pins = &c.layout.mappings[i];
            let other = match b.element {
                Element::Inductor { .. } | Element::Windings(_) => {
                    let values = c.layout.local(i, x);
                    let (state, _, _) = b
                        .element
                        .transfer_storage(Some((&b.element, &values)), false, None)
                        .ok()??;
                    storage.insert(b.id, state);
                    continue;
                }
                Element::ThermalResistor(m) if m.coefficient_per_kelvin > 0. => {
                    drivers.push(i);
                    continue;
                }
                Element::AcShaft { .. } | Element::SineVoltageSource { .. } => {
                    drivers.push(i);
                    continue;
                }
                Element::Resistor { .. } | Element::ThermalResistor(_) | Element::Rectifier(_) => 1,
                Element::Meter { .. } => 3,
                _ => return None,
            };
            let a = group[pins[0].unwrap_or(n)];
            let b = group[pins[other].unwrap_or(n)];
            for slot in &mut group {
                if *slot == b {
                    *slot = a;
                }
            }
        }
        let cutsets = inductor_cutsets::prepare(&c.branches, &c.layout, &storage, false)
            .ok()?
            .voltage_rows;
        let size = drivers.len() + cutsets.len();
        if size == 0 || size > 24 {
            return None;
        }
        let reference = group[n];
        let mut free = Vec::new();
        for slot in &mut group {
            if *slot == reference {
                *slot = size;
            } else if let Some(j) = free.iter().position(|v| *v == *slot) {
                *slot = j;
            } else {
                free.push(*slot);
                *slot = free.len() - 1;
            }
        }
        if free.len() != size {
            return None;
        }
        let mut system = PortSystem::new(size);
        system
            .refactor(&mut vec![0.; size], |a, _| {
                let mut add = |row: usize, node: usize, weight: f64| {
                    if node < n && group[node] < size {
                        a[row * size + group[node]] += weight;
                    }
                };
                for (row, &i) in drivers.iter().enumerate() {
                    let map = &c.layout.mappings[i];
                    add(row, map[0].unwrap_or(n), 1.);
                    add(row, map[1].unwrap_or(n), -1.);
                }
                for (j, cut) in cutsets.iter().enumerate() {
                    for &(col, k) in &cut.coefficients {
                        add(drivers.len() + j, col, k);
                    }
                }
            })
            .ok()?;
        Some(Self {
            group,
            drivers,
            cutsets,
            system,
        })
    }

    pub(super) fn correct(
        &self,
        c: &TransientCircuit,
        x: &[f64],
        phases: &Phases,
    ) -> Option<Vec<f64>> {
        let mut rhs = [0.; 24];
        for (j, &i) in self.drivers.iter().enumerate() {
            let map = &c.layout.mappings[i];
            let read = |p: usize| map[p].map_or(0., |k| x[k]);
            let b = &c.branches[i];
            let target = match b.element {
                Element::ThermalResistor(m) => {
                    m.ambient_ohms * (1. + m.coefficient_per_kelvin * read(3)) * read(2)
                }
                _ => b.element.source_voltage(phases[&b.clock_id()])?,
            };
            rhs[j] = target - (read(0) - read(1));
        }
        for (j, cut) in self.cutsets.iter().enumerate() {
            rhs[self.drivers.len() + j] =
                -cut.coefficients.iter().map(|&(k, w)| x[k] * w).sum::<f64>();
        }
        let offsets = self
            .system
            .solve(&rhs[..self.drivers.len() + self.cutsets.len()])
            .ok()?;
        let mut y = x.to_vec();
        let n = c.layout.node_count;
        for (v, &j) in y[..n].iter_mut().zip(&self.group) {
            if j < offsets.len() {
                *v += offsets[j];
            }
        }
        // Extrapolation must preserve KCL, the original diode region and
        // algebraic drops even on high-impedance measurement paths.
        let mut kcl = vec![(0., 0.); n + 1];
        for (i, b) in c.branches.iter().enumerate() {
            let map = &c.layout.mappings[i];
            let read = |p: usize| map[p].map_or(0., |k| y[k]);
            let mut stamp = |a: usize, b: usize, amps: f64| {
                for (p, v) in [(a, amps), (b, -amps)] {
                    let pair = &mut kcl[map[p].unwrap_or(n)];
                    pair.0 += v;
                    pair.1 += v.abs();
                }
            };
            let amps = read(2);
            let meter = matches!(b.element, Element::Meter { .. });
            let end = if meter { 3 } else { 1 };
            stamp(0, end, amps);
            let volts = read(0) - read(end);
            let resistance = match b.element {
                Element::Rectifier(m) => {
                    let (a, g) = m.characteristic(volts);
                    if (amps - a).abs()
                        > 1e-12 + 1e-9 * (amps.abs() + g * (read(0).abs() + read(1).abs()))
                    {
                        return None;
                    }
                    continue;
                }
                Element::Windings(_) => {
                    stamp(3, 5, read(4));
                    if (read(4) + read(6)).abs() > 1e-12 + 1e-9 * read(4).abs() {
                        return None;
                    }
                    continue;
                }
                Element::Meter { ohms } => {
                    if (amps + read(4)).abs() > 1e-12 + 1e-9 * amps.abs() {
                        return None;
                    }
                    ohms
                }
                Element::ThermalResistor(m) => {
                    m.ambient_ohms * (1. + m.coefficient_per_kelvin * read(3))
                }
                Element::Resistor { ohms } => ohms,
                _ => continue,
            };
            if (volts - resistance * amps).abs()
                > 1e-10 + 1e-12 * resistance + 1e-9 * (read(0).abs() + read(end).abs())
            {
                return None;
            }
        }
        if kcl
            .iter()
            .any(|&(sum, scale)| sum.abs() > 1e-12 + 1e-9 * scale)
        {
            return None;
        }
        Some(y)
    }
}
