//! Update prescribed inputs atomically while retaining compiled topology and observation history.
use super::*;
use crate::model::element::Element;
use em_protocol::contract::{IntervalInputs, IntervalValue};
impl CircuitSession {
    pub fn interval_inputs(&self) -> Option<&IntervalInputs> {
        self.interval.as_ref()
    }

    pub fn set_interval(&mut self, input: IntervalInputs) -> Result<(), Diagnostic> {
        if self.interval.as_ref() == Some(&input) && self.revision == input.revision {
            return Ok(());
        }
        let r = input.revision;
        if r.session != self.revision.session
            || r.topology != self.revision.topology
            || r.parameters != self.revision.parameters
            || self.revision.sequence.checked_add(1) != Some(r.sequence)
            || input.start != self.accepted().time_seconds
            || !input.end.is_finite()
            || input.end <= input.start
            || input.inputs.len() > em_protocol::contract::MAX_BRANCHES
            || !self.pending_events.is_empty()
        {
            return Err(rejected(
                "Interval input revision, time or resource conflict",
            ));
        }
        // A new tick may replace the unaccepted suffix of a failed tick. Check accepted time,
        // revision and pending effects before accepting the input.
        let replacing_unaccepted = self
            .interval
            .as_ref()
            .is_some_and(|old| input.start < old.end);
        // Layout compilation bounds every branch index and rejects duplicate IDs.
        let mut seen = [0u64; em_protocol::contract::MAX_BRANCHES.div_ceil(64)];
        let mut updates = std::collections::HashMap::new();
        let mut ac_shaft_interval = false;
        for b in &input.inputs {
            let i = *self
                .kernel
                .layout
                .branch_indices
                .get(&b.branch)
                .ok_or_else(|| rejected("Unknown interval target"))?;
            let mask = 1u64 << (i % 64);
            if seen[i / 64] & mask != 0 {
                return Err(rejected("Duplicate interval target"));
            }
            seen[i / 64] |= mask;
            let branch = &self.kernel.branches[i];
            if branch.positive.device != b.owner {
                return Err(rejected("Interval target instance mismatch"));
            }
            let mut element = branch.element.clone();
            match (&mut element, &b.value) {
                (
                    Element::Broadcast(crate::model::broadcast::Station {
                        role: crate::model::broadcast::Role::Transmitter { audio, .. },
                        ..
                    })
                    | Element::Audio(audio)
                    | Element::RadioTransmitter { audio, .. },
                    IntervalValue::Audio { start, samples },
                ) => {
                    if !start.is_finite()
                        || *start > input.start
                        || *start < 0.0
                        || input.end > *start + 0.05 + 1e-12
                    {
                        return Err(rejected("Acoustic block does not cover interval"));
                    }
                    audio.start = *start;
                    audio.samples = samples.clone();
                }
                (
                    Element::ShaftBoundary {
                        radians_per_second, ..
                    },
                    IntervalValue::ShaftSpeed(v),
                ) => *radians_per_second = *v,
                (Element::IdealTransformer { gain }, IntervalValue::TurnsGain(v)) => *gain = *v,
                (Element::Windings(m), IntervalValue::SecondaryOhms(v)) if m.tap.is_none() => {
                    m.secondary_ohms = *v
                }
                (
                    Element::AcShaft { omega, .. }
                    | Element::FieldShaft { omega, .. }
                    | Element::FieldAcShaft { omega, .. },
                    IntervalValue::ShaftSpeed(v),
                ) => *omega = *v,
                _ => return Err(rejected("Interval value incompatible with target model")),
            }
            element.validate()?;
            ac_shaft_interval |= matches!(element, Element::AcShaft { .. });
            if element != branch.element {
                updates.insert(i, element);
            }
        }
        // All windings sharing a rotor clock must receive the same speed in one batch.
        // The layout fixes only the pairing. Read both frequencies from
        // this transaction, including windings without an explicit update.
        let frequency = |i: usize| {
            let element = updates.get(&i).unwrap_or(&self.kernel.branches[i].element);
            element.source_clock().expect("rotor clock").0
        };
        for &(a, b) in &self.kernel.layout.shared_rotors {
            if frequency(a) != frequency(b) {
                return Err(rejected("Conflicting prescribed rotor speeds"));
            }
        }
        let shaft_jump = updates.values().any(|e| {
            matches!(
                e,
                Element::Windings(_)
                    | Element::IdealTransformer { .. }
                    | Element::ShaftBoundary { .. }
                    | Element::AcShaft { .. }
                    | Element::FieldShaft { .. }
                    | Element::FieldAcShaft { .. }
            )
        });
        if shaft_jump {
            // Reconcile algebraic voltages on the right of a speed or drive-gain discontinuity.
            // The boundary solve preserves charge, flux, thermal state and filter poles.
            // A running motor can reuse the normal grid after reconciliation.
            // Starts, stops, reversals and large drive changes can produce a
            // short current pulse and must retain the cold boundary grid.
            let branches = &self.kernel.branches;
            let motor = |b: &crate::solver::dc::DcBranch| {
                crate::solver::coefficients::motor_drive(b, branches)
            };
            let mut motor_start = false;
            let mut motor_input = !replacing_unaccepted;
            for (&i, updated) in &updates {
                let branch = &branches[i];
                motor_input &= match (&branch.element, updated) {
                    (
                        Element::IdealTransformer { gain: old },
                        Element::IdealTransformer { gain },
                    ) => (gain - old).abs() <= 0.005 && (0.0..=1.).contains(gain) && motor(branch),
                    (
                        Element::ShaftBoundary {
                            radians_per_second: old,
                            ..
                        },
                        Element::ShaftBoundary {
                            radians_per_second: speed,
                            ..
                        },
                    ) => {
                        let driven = branches.iter().any(|drive| {
                            drive.positive.device == branch.positive.device
                                && drive.negative == branch.negative
                                && motor(drive)
                        });
                        motor_start |= driven && *old == 0. && *speed != 0.;
                        driven && *old != 0. && (speed - old).abs() <= 0.5 * old.abs()
                    }
                    _ => false,
                };
            }
            let mut branches = self.kernel.branches.as_ref().clone();
            for (i, element) in updates {
                branches[i].element = element;
            }
            self.kernel = self.kernel.rebuild_boundary(branches, true, false)?;
            if motor_start {
                self.kernel.solve_budget.motor_start_at = Some(input.start);
            } else if motor_input {
                self.kernel.solve_budget.motor_input_at = Some(input.start);
            }
        } else if !updates.is_empty() {
            // Shaft speed and audio samples only change sources or rows already marked
            // variable in the Newton plan. Materialized islands hold their own branch data.
            self.kernel.update_island_inputs(&updates);
            self.kernel.harmonic = Default::default();
            self.kernel.qualification = Default::default();
            let branches = std::sync::Arc::make_mut(&mut self.kernel.branches);
            for (i, element) in updates {
                branches[i].element = element;
            }
        }
        if shaft_jump || replacing_unaccepted {
            self.reset_step_after_edit();
        }
        self.kernel.game_interval = ac_shaft_interval;
        self.revision = r;
        self.interval = Some(input);
        self.cached = None;
        self.localization = None;
        self.trial = Default::default();
        Ok(())
    }
}
