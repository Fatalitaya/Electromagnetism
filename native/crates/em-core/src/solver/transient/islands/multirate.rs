//! Advance independent units to a common delivery or protection boundary.
use super::*;
use crate::solver::transient::{GameStepPolicy, reduced_step};

impl TransientCircuit {
    pub(crate) fn multirate_ready(&self) -> bool {
        self.plans.get().is_some_and(|p| {
            p.independent_game_units
                && p.islands.len() > 1
                && !p.islands.iter().all(|i| i.rc.is_some())
                && self.accepted.sampler.channels.iter().all(|probe| {
                    p.islands.iter().any(|i| {
                        i.layout.rows.contains_key(&probe.channel.positive)
                            && i.layout.rows.contains_key(&probe.channel.negative)
                    })
                })
        })
    }

    pub(in crate::solver::transient) async fn prepare_game_units(&self) -> Result<(), SolveError> {
        if self.plans.get().is_none() {
            let _ = self.plans.set(Plans::compile(self).await?);
        }
        Ok(())
    }

    async fn advance_unit(
        mut self,
        end: f64,
        accuracy: Accuracy,
        prefix: &mut std::collections::VecDeque<AcceptedState>,
        keep_prefix: bool,
        policy: &mut GameStepPolicy,
    ) -> Result<AcceptedState, SolveError> {
        // Checkpoints include the complete local measurement, energy and sampler prefix.
        prefix.retain(|p| p.time_seconds <= end);
        if let Some(point) = prefix.back() {
            self.accepted = point.clone();
            if self.accepted.time_seconds == end {
                return Ok(self.accepted);
            }
        }
        // Unit seeds have local ledgers. Only a complete candidate or a
        // verified crossing may truncate the shared domain clock.
        if prefix.is_empty() && !policy.backward_euler() && self.port_window_ready() {
            let seed = self.trial_seed(None);
            let mut local_policy = *policy;
            match seed
                .local_region_window(end, accuracy, &mut local_policy)
                .await
            {
                Ok(t)
                    if t.error <= 1. && t.end.time_seconds == end && t.intermediate.is_empty() =>
                {
                    let mut point = t.end;
                    point
                        .measurements
                        .prepend_window(&self.accepted.measurements)?;
                    *policy = local_policy;
                    return Ok(point);
                }
                Err(e) if !e.retryable() => return Err(e),
                _ => {}
            }
        }
        let mut suggested = end - self.accepted.time_seconds;
        if !self.dc_equilibrium()
            && !self.sampled_broadcast()
            && self.envelope_frequency().is_none()
        {
            suggested = suggested.min(self.storage_step_limit(accuracy, 0.01));
        }
        while self.accepted.time_seconds < end {
            checkpoint().await;
            let start = self.accepted.time_seconds;
            let seed = self.trial_seed(None);
            let envelope = seed.envelope_frequency().filter(|hz| suggested * hz >= 4.0);
            let analytic = seed.dc_equilibrium() || seed.electrically_idle();
            let sampled_radio = seed.sampled_broadcast();
            let limit = if analytic || sampled_radio || envelope.is_some() {
                suggested
            } else {
                suggested.min(seed.source_step_limit())
            };
            let mut next = (start + limit).min(end);
            if !policy.backward_euler()
                && !analytic
                && !sampled_radio
                && envelope.is_none()
                && !super::super::reference_replay()
            {
                next = next.min(start + seed.choke_step_limit(next - start, accuracy));
            }
            if !sampled_radio && seed.has_radio() {
                next = next.min(seed.next_audio_boundary());
            }
            if policy.backward_euler() || !sampled_radio && !analytic && !seed.supports_game_stage()
            {
                next = next.min(seed.accepted.sampler.next_time());
            }
            let step = next - start;
            // Adding the minimum duration to a nonzero world clock can round up.
            // Compare endpoints so retrying at the floor cannot repeat the same trial.
            let at_floor = next <= (start + accuracy.minimum_step).max(start.next_up());
            if step <= 0.0 {
                return Err(crate::solver::permanent(
                    "Unrepresentable fault-domain unit step",
                ));
            }
            let trial = if policy.backward_euler() {
                seed.backward_euler_trial(next, accuracy, false).await
            } else if sampled_radio {
                seed.broadcast_window(next, accuracy).await
            } else if analytic {
                seed.constant_trial(next, accuracy.gameplay()).await
            } else if let Some(hz) = envelope {
                seed.envelope_window(next, hz, accuracy, policy).await
            } else if at_floor && next <= seed.accepted.sampler.next_time() {
                seed.refine_step_floor(next, accuracy).await
            } else {
                seed.refine_local(next, accuracy, false, true).await
            };
            if let Some(retry_end) = policy.retry_end(start, next, trial.as_ref()) {
                suggested = retry_end - start;
                continue;
            }
            let trial = match trial {
                Ok(t) if t.error <= 1.0 => t,
                Err(error) if !error.retryable() => return Err(error),
                Ok(_) | Err(_) => {
                    if !at_floor
                        && let Some(shorter) =
                            reduced_step(start, next, step * 0.5, accuracy.minimum_step)
                    {
                        suggested = shorter;
                        continue;
                    }
                    let reason = crate::solver::progress::accuracy_failure(
                        "Unit cannot reduce the failed trial endpoint",
                        &self.branches,
                    );
                    return Err(crate::solver::permanent(&reason));
                }
            };
            let growth = if trial.error == 0.0 {
                2.0
            } else {
                (0.9 / trial.error.sqrt()).clamp(0.5, 2.0)
            };
            suggested = (step * growth).max(accuracy.minimum_step);
            let crossed = |p: &AcceptedState| {
                self.region_plan()
                    .protection_branches
                    .iter()
                    .any(|&i| self.protection_triggered(i, &p.operating_point.branches[i]))
            };
            let mut point = trial
                .intermediate
                .into_iter()
                .find(&crossed)
                .unwrap_or(trial.end);
            let event = crossed(&point);
            if point.time_seconds <= start || point.time_seconds > next {
                return Err(crate::solver::permanent(
                    "Invalid fault-domain unit boundary",
                ));
            }
            point
                .measurements
                .prepend_window(&self.accepted.measurements)?;
            self.commit_owned_candidate(point);
            if keep_prefix {
                if prefix.len() == 4 {
                    prefix.pop_front();
                }
                prefix.push_back(self.accepted.clone());
            }
            if event {
                break;
            }
        }
        Ok(self.accepted)
    }

    pub(in crate::solver::transient) async fn multirate_window(
        &self,
        mut end: f64,
        accuracy: Accuracy,
        policies: &mut Vec<GameStepPolicy>,
    ) -> Result<Trial, SolveError> {
        let plans = self.plans.get().unwrap();
        policies.resize(plans.islands.len(), GameStepPolicy::default());
        let mut prefixes = vec![std::collections::VecDeque::new(); plans.islands.len()];
        loop {
            let mut result = self.accepted.clone();
            // Domain-wide carrier history cannot be indexed by a local layout.
            result.envelope = None;
            result.energy.stored_joules = 0.0;
            std::sync::Arc::make_mut(&mut result.operating_point).power_balance_watts = 0.0;
            let mut boundary = end;
            let mut representative: Option<(&Island, AcceptedState, bool)> = None;
            for ((island, prefix), policy) in
                plans.islands.iter().zip(&mut prefixes).zip(&mut *policies)
            {
                if let Some((previous, state, backward_euler)) = &representative
                    && *backward_euler == policy.backward_euler()
                    && island.same_equations_as_previous
                    && self.accepted.sampler.channels.is_empty()
                    && previous.same_inputs(island, &self.accepted)
                {
                    island.copy_trajectory(previous, state, &mut result);
                    island.copy_budget(state, &mut result);
                    accumulate(&mut result, state);
                    continue;
                }
                let mut unit = Self::island_seed(island, &self.accepted);
                unit.game_interval = true;
                unit.solve_budget.boundary_until = self.solve_budget.boundary_until;
                unit.solve_budget.update_at = self.solve_budget.update_at;
                unit.accepted.sampler = self.accepted.sampler.candidate();
                unit.accepted
                    .sampler
                    .channels
                    .retain(|c| island.layout.rows.contains_key(&c.channel.positive));
                let started = crate::solver::experiment::options()
                    .diagnostics
                    .then(std::time::Instant::now);
                let state = if let Some(rc) = &island.rc {
                    let curves = unit
                        .accepted
                        .sampler
                        .channels
                        .iter()
                        .map(|p| {
                            Ok::<_, em_protocol::contract::Diagnostic>((
                                crate::observation::waveform::probe(
                                    &p.channel,
                                    &unit.accepted.operating_point,
                                )?,
                                crate::observation::waveform::probe(&p.channel, &rc.equilibrium)?,
                                rc.tau_seconds(),
                            ))
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    unit.accepted
                        .sampler
                        .analytic_interval(unit.accepted.time_seconds, end, &curves)
                        .await?;
                    rc.advance(unit, end).await?
                } else if !policy.backward_euler()
                    && let Some(response) = &island.two_state
                    && let Some(state) = response
                        .advance(
                            &unit,
                            end,
                            Accuracy {
                                energy: accuracy.energy / plans.islands.len() as f64,
                                ..accuracy
                            },
                        )
                        .await
                {
                    state
                } else {
                    unit.advance_unit(end, accuracy, prefix, plans.protected > 0, policy)
                        .await?
                };
                if let Some(started) = started {
                    eprintln!(
                        "region unit branches={} unknowns={} wall_us={} boundary_s={}",
                        island.indices.len(),
                        island.layout.size,
                        started.elapsed().as_micros(),
                        state.time_seconds
                    );
                }
                if state.time_seconds < end {
                    boundary = state.time_seconds;
                    break;
                }
                accumulate(&mut result, &state);
                island.copy_budget(&state, &mut result);
                if !state.sampler.channels.is_empty() {
                    result.sampler.next_index = state.sampler.next_index;
                    for channel in &state.sampler.channels {
                        let slot = result
                            .sampler
                            .channels
                            .iter_mut()
                            .find(|c| c.channel == channel.channel)
                            .unwrap();
                        slot.clone_from(channel);
                    }
                }
                let output = std::sync::Arc::make_mut(&mut result.operating_point);
                output.voltages.extend(&state.operating_point.voltages);
                result.source_phases.extend(&state.source_phases);
                for ((&i, p), m) in island
                    .indices
                    .iter()
                    .zip(&state.operating_point.branches)
                    .zip(&state.measurements.branches)
                {
                    output.branches[i].clone_from(p);
                    result.measurements.branches[i].clone_from(m);
                }
                representative = Some((island, state, policy.backward_euler()));
            }
            if boundary < end {
                end = boundary;
                continue;
            }
            if !result.energy.is_finite() || !result.operating_point.power_balance_watts.is_finite()
            {
                return Err(
                    crate::model::element::rejected("Non-finite multirate domain result").into(),
                );
            }
            result.time_seconds = end;
            return Ok(Trial::single(result, 0.0));
        }
    }
}
