//! Qualify resistively coupled LC paths for phase-preserving integration.
use super::*;
#[derive(Default)]
pub(crate) struct Chokes {
    pub modes: Vec<ChokeMode>,
    pub shunted: Vec<(usize, std::sync::Arc<[usize]>)>,
}

pub(crate) struct ChokeMode {
    pub inductor: usize,
    pub capacitor: usize,
    pub parallel: usize,
    pub lead: usize,
}

impl Chokes {
    /// A shunt-damped choke coupled through a resistive lead to a capacitor can
    /// ring after its drive changes. For a parallel RLC, 2 R > sqrt(L/C)
    /// makes the poles complex. The lead must also be below critical damping.
    pub(crate) fn compile(branches: &[DcBranch]) -> Self {
        let mut incidence = HashMap::<_, usize>::new();
        let mut shunts = HashMap::<_, Vec<usize>>::new();
        let mut leads = HashMap::<_, Vec<(PortId, usize)>>::new();
        let mut capacitor_shunts = HashMap::<_, Vec<usize>>::new();
        let mut capacitors = HashMap::<_, Vec<usize>>::new();
        for (i, b) in branches.iter().enumerate() {
            for pin in b.ports() {
                *incidence.entry(pin).or_default() += 1;
            }
            if matches!(
                b.element,
                Element::Resistor { .. } | Element::ThermalResistor(_)
            ) {
                for (a, z) in [(b.positive, b.negative), (b.negative, b.positive)] {
                    shunts.entry((a, z)).or_default().push(i);
                    leads.entry(a).or_default().push((z, i));
                }
            }
            if matches!(
                b.element,
                Element::Resistor { .. } | Element::ThermalResistor(_) | Element::Rectifier(_)
            ) {
                for key in [(b.positive, b.negative), (b.negative, b.positive)] {
                    capacitor_shunts.entry(key).or_default().push(i);
                }
            }
            if matches!(b.element, Element::Capacitor { .. }) {
                for pin in [b.positive, b.negative] {
                    capacitors.entry(pin).or_default().push(i);
                }
            }
        }
        let mut modes = Vec::new();
        for (i, b) in branches.iter().enumerate() {
            if !matches!(b.element, Element::Inductor { .. }) {
                continue;
            }
            let Some(parallel) = shunts.get(&(b.positive, b.negative)) else {
                continue;
            };
            if parallel.len() != 1 {
                continue;
            }
            for &r in parallel {
                for pin in [b.positive, b.negative] {
                    if incidence.get(&pin) != Some(&3) {
                        continue;
                    }
                    for &(other, lead) in leads.get(&pin).into_iter().flatten() {
                        if lead == r {
                            continue;
                        }
                        if let Some(&[c]) = capacitors.get(&other).map(Vec::as_slice) {
                            modes.push(ChokeMode {
                                inductor: i,
                                capacitor: c,
                                parallel: r,
                                lead,
                            });
                        }
                    }
                }
            }
        }
        if modes.is_empty() {
            return Self::default();
        }
        let capacitor_shunts: HashMap<_, std::sync::Arc<[usize]>> = capacitor_shunts
            .into_iter()
            .map(|(pair, members)| (pair, members.into()))
            .collect();
        let shunted = branches
            .iter()
            .enumerate()
            .filter_map(|(i, b)| {
                if !matches!(b.element, Element::Capacitor { .. }) {
                    return None;
                }
                Some((i, capacitor_shunts.get(&(b.positive, b.negative))?.clone()))
            })
            .collect();
        Self { modes, shunted }
    }
}
