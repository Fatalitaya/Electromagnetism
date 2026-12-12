use super::*;
use std::collections::BTreeMap;

struct Member {
    branch: usize,
    row: usize,
    sign: f64,
    fraction: f64,
}

struct Group {
    members: Vec<Member>,
    element: Element,
}

pub(super) struct ParallelStorage {
    groups: Vec<Group>,
    by_branch: Vec<Option<usize>>,
    kept: Vec<usize>,
    packed: Vec<usize>,
}

impl ParallelStorage {
    pub(super) fn compile(
        c: &TransientCircuit,
        coordinates: &crate::topology::Coordinates,
    ) -> Option<Self> {
        if !crate::topology::passive::enabled() {
            return None;
        }
        let mut candidates = BTreeMap::<_, Vec<_>>::new();
        for (i, branch) in c.branches.iter().enumerate() {
            let capacitive = match branch.element {
                Element::Capacitor { .. } => true,
                Element::Inductor { .. } => false,
                _ => continue,
            };
            let map = &coordinates.mappings[i];
            if map.len() != 3
                || map[2].is_none()
                || c.layout
                    .series
                    .as_ref()
                    .is_some_and(|p| p.path_for[i].is_some())
            {
                continue;
            }
            let full = &c.layout.mappings[i];
            let (a, z) = (full[0], full[1]);
            if a != z {
                candidates
                    .entry((a.min(z), a.max(z), capacitive))
                    .or_default()
                    .push(i);
            }
        }
        let mut groups = Vec::new();
        let mut by_branch = vec![None; c.branches.len()];
        let mut retained = vec![true; coordinates.size];
        for ((_, _, capacitive), indices) in candidates.into_iter().filter(|(_, v)| v.len() > 1) {
            let weight = |i: usize| match c.branches[i].element {
                Element::Capacitor { farads } => farads,
                Element::Inductor { henries } => henries.recip(),
                _ => unreachable!(),
            };
            let total: f64 = indices.iter().map(|&i| weight(i)).sum();
            if !total.is_finite()
                || (!capacitive && !total.recip().is_normal())
                || indices.iter().any(|&i| !(weight(i) / total).is_normal())
            {
                continue;
            }
            let first = indices[0];
            let mut members = Vec::with_capacity(indices.len());
            for i in indices {
                let sign = if c.layout.mappings[i][0] == c.layout.mappings[first][0] {
                    1.0
                } else {
                    -1.0
                };
                let row = coordinates.mappings[i][2].unwrap();
                members.push(Member {
                    branch: i,
                    row,
                    sign,
                    fraction: weight(i) / total,
                });
                retained[row] = i == first;
                by_branch[i] = Some(groups.len());
            }
            let element = if capacitive {
                Element::Capacitor { farads: total }
            } else {
                Element::Inductor {
                    henries: total.recip(),
                }
            };
            groups.push(Group { members, element });
        }
        if groups.is_empty() {
            return None;
        }
        let kept: Vec<_> = (0..coordinates.size).filter(|&i| retained[i]).collect();
        let mut packed = vec![usize::MAX; coordinates.size];
        for (i, &old) in kept.iter().enumerate() {
            packed[old] = i;
        }
        Some(Self {
            groups,
            by_branch,
            kept,
            packed,
        })
    }

    pub(super) fn stamp_element<'a>(
        &'a self,
        i: usize,
        ordinary: &'a Element,
    ) -> Option<&'a Element> {
        let Some(group) = self.by_branch[i] else {
            return Some(ordinary);
        };
        let group = &self.groups[group];
        (group.members[0].branch == i).then_some(&group.element)
    }

    pub(super) fn size(&self) -> usize {
        self.kept.len()
    }

    pub(super) fn pack_terms(
        &self,
        stamps: &mut [(usize, usize, f64, f64)],
        capacitors: &mut [(usize, f64)],
    ) {
        for (row, col, _, _) in stamps {
            *row = self.packed[*row];
            *col = self.packed[*col];
        }
        for (row, _) in capacitors {
            *row = self.packed[*row];
        }
    }

    pub(super) fn initial(
        &self,
        seed: &AcceptedState,
        initial: &mut [f64],
    ) -> Result<(), SolveError> {
        for group in &self.groups {
            let first = &group.members[0];
            let volts = seed.operating_point.branches[first.branch].voltage;
            let mut amps = 0.0;
            for member in &group.members {
                let old = &seed.operating_point.branches[member.branch];
                if matches!(group.element, Element::Capacitor { .. })
                    && member.sign * old.voltage != volts
                {
                    return Err(
                        rejected("Inconsistent accepted parallel capacitor voltages").into(),
                    );
                }
                amps += member.sign * old.current;
            }
            if !amps.is_finite() {
                return Err(rejected("Nonfinite parallel storage current").into());
            }
            initial[first.row] = amps;
        }
        Ok(())
    }

    pub(super) fn pack_rhs(&self, rhs: &[f64], size: usize) -> Vec<f64> {
        rhs.chunks_exact(size)
            .flat_map(|stage| self.kept.iter().map(move |&row| stage[row]))
            .collect()
    }

    pub(super) fn recover(
        &self,
        packed: &[f64],
        seed: &AcceptedState,
        initial: &[f64],
    ) -> Result<Vec<f64>, SolveError> {
        let mut full = vec![0.0; 2 * initial.len()];
        for (stage, input) in full
            .chunks_exact_mut(initial.len())
            .zip(packed.chunks_exact(self.size()))
        {
            for (&row, &value) in self.kept.iter().zip(input) {
                stage[row] = value;
            }
            for group in &self.groups {
                let first = &group.members[0];
                let total = stage[first.row];
                let mut recovered = 0.0;
                for member in &group.members {
                    let share = member.sign * member.fraction;
                    let amps = if matches!(group.element, Element::Capacitor { .. }) {
                        share * total
                    } else {
                        // Only the change divides in inverse proportion to L.
                        // Retain each branch's accepted circulating current.
                        share.mul_add(
                            total - initial[first.row],
                            seed.operating_point.branches[member.branch].current,
                        )
                    };
                    stage[member.row] = amps;
                    recovered += member.sign * amps;
                }
                if !recovered.is_finite() || (total - recovered).abs() > 1e-12 + 1e-9 * total.abs()
                {
                    return Err(rejected("Parallel storage recovery lost port current").into());
                }
            }
        }
        Ok(full)
    }
}
