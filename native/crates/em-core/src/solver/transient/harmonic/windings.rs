//! Coupled winding transients at fixed shaft speeds.
use super::*;

impl Plan {
    pub(super) fn winding_ready(&self, c: &TransientCircuit) -> bool {
        self.winding_blocker(c).is_none()
    }

    pub(super) fn winding_blocker(&self, c: &TransientCircuit) -> Option<&'static str> {
        if radau::reference_replay() {
            return Some("reference-replay");
        }
        if !c.accepted.sampler.channels.is_empty() {
            return Some("sampled-winding");
        }
        if !self.reference.linear_electrical_storage {
            return Some("nonlinear-winding-network");
        }
        if c.accepted.time_seconds < *self.retry_after.lock().unwrap() {
            return Some("winding-retry-delay");
        }
        let Some(plan) = c.linear_plan.get().and_then(Option::as_ref) else {
            return Some("no-winding-forcing-plan");
        };
        if !plan.supports_winding_forcing() && !c.cold_winding_window() {
            return Some("no-winding-forcing-plan");
        }
        None
    }

    pub(super) async fn winding_window(
        &self,
        c: &TransientCircuit,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Option<Trial>, SolveError> {
        let start = c.accepted.time_seconds;
        let h = end - start;
        // A newly opened winding can drive its leakage path at a much shorter
        // L/R time than the supply period. Refine the initial interval on a
        // geometric mesh, then double every interval for the independent replay.
        let mut knots = vec![0.0];
        let phase = (self.reference.direction
            * c.accepted.source_phases[&c.branches[self.reference.source].clock_id()])
            .sin_cos();
        // Select the forcing representation by the homogeneous magnetic energy.
        // Both representations start with all captured currents and use the
        // same endpoint, energy and observation checks on independent grids.
        let near_periodic = c
            .branches
            .iter()
            .zip(&self.reference.waves)
            .zip(&c.accepted.operating_point.branches)
            .all(|((branch, wave), p)| {
                if matches!(branch.element, Element::Inductor { .. }) {
                    return wave.local[2].matches_at(p.current, phase);
                }
                let Element::Windings(m) = branch.element else {
                    return true;
                };
                let residual = m.energy(
                    p.current - wave.local[2].at(phase),
                    p.local_values[4] - wave.local[4].at(phase),
                );
                let primary = wave.local[2].peak();
                let secondary = wave.local[4].peak();
                let peak = m
                    .energy(primary, secondary)
                    .max(m.energy(primary, -secondary));
                // A disconnected phase has zero phasor energy. Its stage solution
                // can still carry roundoff current; keep that current in the
                // homogeneous solution when selecting the forced representation.
                residual <= 0.006_f64.powi(2) * peak
                    || [2, 4]
                        .into_iter()
                        .all(|j| wave.local[j].matches_at(p.local_values[j], phase))
            });
        let transformer = c.single_transformer();
        let winding_forcing = c
            .linear_plan
            .get()
            .and_then(Option::as_ref)
            .is_some_and(|plan| plan.supports_winding_forcing());
        let steps_per_cycle = if transformer && near_periodic {
            8.0
        } else if near_periodic {
            16.0
        } else {
            32.0
        };
        let count = (steps_per_cycle * h * self.reference.omega / TAU).ceil() as usize;
        if count == 0 || count > 96 {
            return Ok(None);
        }
        let period_step = h / count as f64;
        if !near_periodic && winding_forcing {
            // Resolve the steepest part at the initial boundary with dyadic
            // intervals. Grow by four in the tail before the regular grid.
            // Each refinement subdivides both the boundary layer and the tail.
            for level in [14, 13, 12, 11, 10, 9, 8, 6, 4, 2] {
                knots.push(period_step * 0.5_f64.powi(level));
            }
        }
        knots.extend((1..=count).map(|j| h * j as f64 / count as f64));
        // The general linear descriptor uses ordinary Radau stages. Only the
        // winding-specific descriptor can lift a phase-corrected forcing term.
        // For a single sine source the particular response is known even
        // during startup. The homogeneous state still starts from the measured
        // flux and keeps the boundary mesh and transient work quadrature.
        let forced = (near_periodic || transformer) && winding_forcing;
        let trajectory = async |substeps: usize| -> Result<Option<AcceptedState>, SolveError> {
            let mut state = c.accepted.clone();
            for interval in knots.windows(2) {
                for j in 1..=substeps {
                    let offset = if j == substeps {
                        interval[1]
                    } else {
                        interval[0] + (interval[1] - interval[0]) * j as f64 / substeps as f64
                    };
                    let t = if offset == h { end } else { start + offset };
                    if !(state.time_seconds < state.time_seconds + (t - state.time_seconds) / 3.0) {
                        return Ok(None);
                    }
                    // A uniform mesh divides the captured duration, not a
                    // difference of two rounded absolute world timestamps.
                    let duration = if near_periodic && forced {
                        period_step / substeps as f64
                    } else {
                        t - state.time_seconds
                    };
                    let Some((mut next, first_watts)) = c
                        .winding_substep(&state, t, duration, forced, t == end)
                        .await?
                    else {
                        return Ok(None);
                    };
                    self.correct_work_split(
                        c,
                        &state,
                        &mut next,
                        &first_watts,
                        duration,
                        near_periodic && forced,
                    )?;
                    state = next;
                }
            }
            Ok(Some(state))
        };
        let initial_refinement = if near_periodic { 1 } else { 2 };
        // The first pair starts at the same immutable boundary. The JNI
        // scheduler only overlaps these solves when it has a spare worker.
        let (Some(mut coarse), mut first) = crate::solver::cooperative::trajectories(
            true,
            trajectory(initial_refinement),
            trajectory(initial_refinement * 2),
        )
        .await?
        else {
            return Ok(None);
        };
        for multiple in [2, 4, 8] {
            let refined = if multiple == 2 {
                first.take()
            } else {
                trajectory(initial_refinement * multiple).await?
            };
            let Some(fine) = refined else {
                return Ok(None);
            };
            let error = c
                .refinement_error(&c.accepted, &coarse, &fine, accuracy, true, h)
                .await?;
            if error <= 1.0 && self.trajectories_agree(c, &coarse, &fine, accuracy.energy) {
                return Ok(Some(Trial::single(fine, error)));
            }
            coarse = fine;
        }
        Ok(None)
    }

    // The net Radau work is conserved. Integrate the periodic part of the
    // smaller directional transfer exactly across all its interior zeros.
    // The homogeneous transient contributes through the original stage samples.
    fn correct_work_split(
        &self,
        c: &TransientCircuit,
        old: &AcceptedState,
        next: &mut AcceptedState,
        first_watts: &[f64],
        h: f64,
        near_periodic: bool,
    ) -> Result<(), SolveError> {
        let reference = &self.reference;
        let a = reference.direction * old.source_phases[&c.branches[reference.source].clock_id()];
        let window = PhaseWindow::new(a, a + reference.omega * h);
        let phases = [a + reference.omega * h / 3.0, a + reference.omega * h]
            .map(|phase| (2.0 * phase).sin_cos());
        for (i, (wave, m)) in reference
            .waves
            .iter()
            .zip(&mut next.measurements.branches)
            .enumerate()
        {
            if !matches!(
                c.branches[i].element,
                Element::FieldShaft { .. }
                    | Element::Windings(_)
                    | Element::SineVoltageSource { .. }
                    | Element::AcShaft { .. }
                    | Element::Meter { .. }
            ) {
                continue;
            }
            let previous = &old.measurements.branches[i];
            let absorbed = m.absorbed_joules - previous.absorbed_joules;
            let returned = m.returned_joules - previous.returned_joules;
            let sign = if absorbed >= returned { -1.0 } else { 1.0 };
            let correction = if near_periodic {
                let power = if matches!(c.branches[i].element, Element::Meter { .. }) {
                    Power::product(wave.voltage, wave.local[2])
                } else {
                    wave.power
                };
                let (positive, negative) = power.positive_negative(&window, reference.omega);
                let exact = if sign < 0.0 { negative } else { positive };
                let [first, last] = phases.map(|(sin, cos)| {
                    (sign * (power.dc + power.cos * cos + power.sin * sin)).max(0.0)
                });
                exact - h * (0.75 * first + 0.25 * last)
            } else {
                let values = [
                    old.operating_point.branches[i].observed_watts,
                    first_watts[i],
                    next.operating_point.branches[i].observed_watts,
                ]
                .map(|p| sign * p);
                h * positive_quadratic_mean(values) - absorbed.min(returned)
            };
            if !correction.is_finite() {
                return Err(rejected("Non-finite directional winding work").into());
            }
            let correction = correction.max(-absorbed.min(returned));
            m.absorbed_joules += correction;
            m.returned_joules += correction;
            m.total_absorbed_joules += correction;
            m.total_returned_joules += correction;
            if matches!(
                c.branches[i].element,
                Element::SineVoltageSource { .. }
                    | Element::FieldShaft { .. }
                    | Element::AcShaft { .. }
            ) {
                next.energy.source_supplied_joules += correction;
                next.energy.source_absorbed_joules += correction;
            }
        }
        Ok(())
    }
}

// Positive part of a Radau interpolant over normalized time [0, 1].
fn positive_quadratic_mean([start, first, end]: [f64; 3]) -> f64 {
    let quadratic = 1.5 * (end - start) - 4.5 * (first - start);
    let linear = end - start - quadratic;
    let mut cuts = [0.0, 1.0, 1.0, 1.0];
    let discriminant = linear * linear - 4.0 * quadratic * start;
    if quadratic == 0.0 && linear != 0.0 {
        cuts[1] = (-start / linear).clamp(0.0, 1.0);
    } else if quadratic != 0.0 && discriminant > 0.0 {
        let q = -0.5 * (linear + discriminant.sqrt().copysign(linear));
        let a = (q / quadratic).clamp(0.0, 1.0);
        let b = (start / q).clamp(0.0, 1.0);
        cuts[1] = a.min(b);
        cuts[2] = a.max(b);
    }
    cuts.windows(2)
        .map(|interval| {
            let width = interval[1] - interval[0];
            let mid = (interval[0] + interval[1]) * 0.5;
            width
                * (start + mid * (linear + mid * quadratic) + quadratic * width * width / 12.0)
                    .max(0.0)
        })
        .sum()
}
