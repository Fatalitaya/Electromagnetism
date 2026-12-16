//! Adaptive trajectory refinement and minimum-step subdivision.
use super::*;

mod error;

impl TransientCircuit {
    pub(super) async fn refine_local(
        self,
        end: f64,
        accuracy: Accuracy,
        heavy: bool,
        world_tick: bool,
    ) -> Result<Trial, crate::solver::SolveError> {
        if self.constant_electrical() {
            return self
                .constant_trial(end, world_tick && accuracy.gameplay())
                .await;
        }
        let start = self.accepted.time_seconds;
        let middle = start + (end - start) * 0.5;
        if middle <= start || middle >= end {
            return Err(crate::solver::permanent(
                "Step cannot be bisected at floating-point resolution",
            ));
        }
        // Small slow domains can use the coupled sparse solve. Large, sample-limited systems use
        // the general path.
        if world_tick && accuracy.gameplay() && self.supports_game_stage() {
            return self.game_stage(end, accuracy).await;
        }
        let open_bridge = self.accepted.sampler.channels.is_empty()
            && self.plans.get().is_some_and(|plans| plans.open_bridge);
        if open_bridge
            && heavy
            && let Some(binding) = self.plans.get().and_then(|p| p.bridge.as_ref())
            && end - start > binding.initial_step_limit(&self).max(accuracy.minimum_step)
        {
            return Err(crate::solver::SolveError::Subdivide(rejected(
                "Resolve initial bridge winding transient",
            )));
        }
        let linear_storage = self.linear_storage_plan().await?.is_some();
        if (linear_storage || heavy && radau::enabled(open_bridge))
            && self.layout.size <= radau::stage_limit()
            && !self.constant_electrical()
            && self.branches.iter().all(|b| {
                !matches!(
                    b.element,
                    Element::Broadcast(_)
                        | Element::Impulse { .. }
                        | Element::Audio(_)
                        | Element::RadioTransmitter { .. }
                        | Element::Arc(_)
                )
            })
        {
            match self.radau_pair(end, middle, accuracy).await {
                Ok(trial) => return Ok(trial),
                Err(e @ crate::solver::SolveError::Subdivide(_)) => return Err(e),
                Err(e) if e.retryable() && (radau::reference_replay() || linear_storage) => {
                    return Err(e);
                }
                Err(e) if e.retryable() => crate::solver::progress::radau_fallback(),
                Err(e) => return Err(e),
            }
        }
        self.backward_euler_trial(end, accuracy, heavy).await
    }

    pub(crate) async fn backward_euler_trial(
        &self,
        end: f64,
        accuracy: Accuracy,
        heavy: bool,
    ) -> Result<Trial, crate::solver::SolveError> {
        let start = self.accepted.time_seconds;
        let middle = start + (end - start) * 0.5;
        if middle <= start
            || middle >= end
            || (accuracy.gameplay() && end <= start + accuracy.minimum_step)
        {
            return self.refine_step_floor(end, accuracy).await;
        }
        let (full, (half, refined)) = crate::solver::cooperative::trajectories(
            heavy,
            async {
                crate::solver::progress::refinement(1);
                self.trial_async(end).await
            },
            async {
                crate::solver::progress::refinement(2);
                let half = self.trial_async(middle).await?;
                crate::solver::progress::refinement(2);
                let refined = self.trial_from(&half, end).await?;
                Ok((half, refined))
            },
        )
        .await?;
        let error = self
            .refinement_error(
                &self.accepted,
                &full,
                &refined,
                accuracy,
                false,
                end - start,
            )
            .await?;
        if error > 1.0 {
            crate::solver::progress::refinement(4);
            // A stiff decaying mode can leave a full backward Euler step far from a settled
            // half-step result. Check four quarter steps before reducing the interval.
            let first = self.accepted.time_seconds + (end - self.accepted.time_seconds) * 0.25;
            let third = middle + (end - middle) * 0.5;
            if first > self.accepted.time_seconds && first < middle && third > middle && third < end
            {
                let (quarter, second, third, finer) =
                    crate::solver::progress::timed_trajectory(2, async {
                        crate::solver::progress::refinement(3);
                        let quarter = self.trial_async(first).await?;
                        crate::solver::progress::refinement(3);
                        let second = self.trial_from(&quarter, middle).await?;
                        crate::solver::progress::refinement(3);
                        let third = self.trial_from(&second, third).await?;
                        crate::solver::progress::refinement(3);
                        let finer = self.trial_from(&third, end).await?;
                        Ok::<_, crate::solver::SolveError>((quarter, second, third, finer))
                    })
                    .await?;
                let finer_error = self
                    .refinement_error(
                        &self.accepted,
                        &refined,
                        &finer,
                        accuracy,
                        false,
                        end - start,
                    )
                    .await?;
                if finer_error <= 1.0 {
                    return Ok(Trial {
                        end: finer,
                        intermediate: vec![quarter, second, third],
                        error: finer_error,
                        recovered_with_quarters: true,
                        retry_boundary: None,
                        game_stage: false,
                    });
                }
            }
        }
        Ok(Trial {
            end: refined,
            intermediate: vec![half],
            error,
            recovered_with_quarters: false,
            retry_boundary: None,
            game_stage: false,
        })
    }

    pub(super) async fn refine_step_floor(
        &self,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Trial, crate::solver::SolveError> {
        let origin = self.accepted.time_seconds;
        let duration = end - origin;
        let sample = self.accepted.sampler.sample_at_end(origin, end)?;
        // A source reconnected to a rectifier's junction capacitance can
        // also have a boundary layer shorter than an absolute clock ulp.
        let observations = &self.layout.game_observations;
        let bridge = observations.sine_rectifier
            || (observations.magnetic_bridge
                && self.branches.iter().all(|b| {
                    matches!(
                        b.element,
                        Element::Windings(_)
                            | Element::AcShaft { .. }
                            | Element::Meter { .. }
                            | Element::Capacitor { .. }
                            | Element::Rectifier(_)
                            | Element::ThermalResistor(_)
                            | Element::Resistor { .. }
                            | Element::Inductor { .. }
                    )
                }));
        // After a protection edit the choke can excite a fast electrical
        // transient even in a network with nonlinear loads. Keep phase-based
        // sources on the local clock. Arcs retain the paired-step path.
        let choke = self
            .layout
            .chokes
            .modes
            .iter()
            .any(|mode| self.underdamped_choke(mode))
            && !self
                .branches
                .iter()
                .any(|b| matches!(b.element, Element::Arc(_)));
        // At an interrupted winding the algebraic junction voltage may jump
        // even though the flux is continuous. Compare two full Radau trajectories
        // instead of extrapolating the old voltage through the discontinuity.
        let magnetic = observations.magnetic_bridge && bridge;
        if !magnetic && (bridge || choke) && accuracy.gameplay() && self.supports_game_stage() {
            if let Some(trial) = self.local_collocation_floor(end, accuracy).await? {
                return Ok(trial);
            }
        }
        let collocation = (magnetic || radau::reference_replay())
            && self.supports_game_stage()
            && self.layout.size <= radau::stage_limit()
            && !self
                .branches
                .iter()
                .any(|b| matches!(b.element, Element::Arc(_)));
        let method = if collocation {
            "Radau pair"
        } else {
            "backward Euler"
        };
        let time_at = |offset: f64| {
            if offset == duration {
                end
            } else {
                origin + offset
            }
        };
        let mut previous = None;
        let mut bracket = Vec::new();
        let mut unresolved = Vec::new();
        let paired_window = collocation && radau::reference_replay();
        let mut retries = 0;
        let mut left = 0.0;
        let mut step = duration;
        let mut peak_error = 0.0_f64;
        // Bound retries at one local offset independently of successful substeps.
        // Retain only the first protection bracket and the running integral.
        for _ in 0..4096 {
            if retries == 128 {
                break;
            }
            let right = (left + step).min(duration);
            let middle = left + (right - left) * 0.5;
            if middle <= left || middle >= right {
                break;
            }
            let seed = previous.as_ref().unwrap_or(&self.accepted);
            // At sub-clock resolution subtracting two accumulated moments
            // loses the entire increment. Compare fresh integrals and merge
            // only the accepted pair into the physical window.
            let mut local;
            let prefix = &seed.measurements;
            let seed = if left > 0. && collocation {
                local = seed.clone();
                local.measurements.reset_window(seed.time_seconds);
                &local
            } else {
                seed
            };
            let pair = async {
                let last_sample = if right == duration { sample } else { None };
                let (mut coarse, (half, mut fine)) = crate::solver::cooperative::trajectories(
                    true,
                    self.floor_substep(
                        seed,
                        time_at(right),
                        right - left,
                        last_sample,
                        collocation,
                    ),
                    async {
                        let half = self
                            .floor_substep(seed, time_at(middle), middle - left, None, collocation)
                            .await?;
                        let fine = self
                            .floor_substep(
                                &half,
                                time_at(right),
                                right - middle,
                                last_sample,
                                collocation,
                            )
                            .await?;
                        Ok((half, fine))
                    },
                )
                .await?;
                // The reference reads moments over a physical window, not over
                // each local offset that rounds to the same world timestamp.
                // Compare both accumulated quadratures from the same origin.
                // State, charge, flux and ledger checks still use the local seed.
                // Both trajectories start at the same accepted fine prefix.
                // Carrying a discarded coarse prefix would reintroduce its
                // old error on every retry, even as the next step tends to zero.
                if paired_window && left > 0. {
                    coarse.measurements.prepend_window(prefix)?;
                    fine.measurements.prepend_window(prefix)?;
                }
                let observed_seconds = if paired_window { right } else { right - left };
                let error = self
                    .refinement_error(
                        seed,
                        &coarse,
                        &fine,
                        accuracy,
                        collocation,
                        observed_seconds,
                    )
                    .await?;
                Ok::<_, crate::solver::SolveError>((half, fine, error))
            }
            .await;
            let (mut half, mut fine, error) = match pair {
                Ok(pair) => pair,
                Err(e) if e.retryable() => {
                    crate::solver::progress::rejected_step(
                        method,
                        seed.time_seconds,
                        right - left,
                        f64::NAN,
                        Some(&e.diagnostic().reason),
                    );
                    retries += 1;
                    step = (right - left) * 0.5;
                    continue;
                }
                Err(e) => return Err(e),
            };
            let factor = if error == 0.0 {
                2.0
            } else {
                (0.9 / error.sqrt()).clamp(0.2, 2.0)
            };
            step = (right - left) * factor;
            if error > 1.0 {
                crate::solver::progress::rejected_step(
                    method,
                    seed.time_seconds,
                    right - left,
                    error,
                    None,
                );
                retries += 1;
                continue;
            }
            retries = 0;
            if left > 0. && collocation {
                half.measurements.prepend_window(prefix)?;
                if !paired_window {
                    fine.measurements.prepend_window(prefix)?;
                }
            }
            let seed = previous.as_ref().unwrap_or(&self.accepted);
            for (before, after, offset) in [(seed, &half, middle), (&half, &fine, right)] {
                if !bracket.is_empty() {
                    break;
                }
                let mut triggered = self
                    .layout
                    .region
                    .protection_branches
                    .iter()
                    .copied()
                    .filter(|&i| self.protection_triggered(i, &after.operating_point.branches[i]));
                if !unresolved.is_empty()
                    || after.time_seconds <= before.time_seconds
                    || (offset < duration && after.time_seconds >= end)
                {
                    // Never publish a partial state under a rounded timestamp.
                    // Every affected branch must still trip at the actual endpoint.
                    for i in triggered {
                        if !unresolved.contains(&i) {
                            unresolved.push(i);
                        }
                    }
                } else if triggered.next().is_some() {
                    if before.time_seconds > origin {
                        bracket.push(before.clone());
                    }
                    if offset < duration {
                        bracket.push(after.clone());
                    }
                }
            }
            peak_error = peak_error.max(error);
            if right == duration {
                for i in unresolved {
                    if !self.protection_triggered(i, &fine.operating_point.branches[i]) {
                        let reason = format!(
                            "Cannot verify sub-clock protection boundary for {:?} at {end} s",
                            self.branches[i].id
                        );
                        return Err(crate::solver::permanent(
                            &crate::solver::progress::accuracy_failure(&reason, &self.branches),
                        ));
                    }
                }
                return Ok(Trial {
                    end: fine,
                    intermediate: bracket,
                    error: peak_error,
                    recovered_with_quarters: false,
                    retry_boundary: None,
                    game_stage: false,
                });
            }
            previous = Some(fine);
            left = right;
        }
        Err(crate::solver::permanent(
            &crate::solver::progress::accuracy_failure(
                "Accuracy cannot be met within bounded minimum-step refinement",
                &self.branches,
            ),
        ))
    }

    async fn floor_substep(
        &self,
        seed: &AcceptedState,
        end: f64,
        h: f64,
        sample: Option<f64>,
        collocation: bool,
    ) -> Result<AcceptedState, crate::solver::SolveError> {
        if !collocation {
            return self.trial_for_duration(seed, end, h, sample).await;
        }
        let stage_time = seed.time_seconds + h / 3.0;
        let phases = [
            self.phases_after(seed, h / 3.0).await?,
            self.phases_after(seed, h).await?,
        ];
        let [a, b] = self
            .full_radau_stages(seed, h, [stage_time, end], &phases)
            .await?;
        let [pa, pb] = phases;
        let (crossing, result) = self
            .settle_radau(
                seed,
                end,
                h,
                a,
                b,
                pa,
                pb,
                sample,
                false,
                true,
                Collocation::Radau,
            )
            .await?;
        if crossing {
            // A stage can round onto the endpoint on an absolute world
            // clock. An endpoint that also trips is still a valid upper bound.
            if !result
                .operating_point
                .branches
                .iter()
                .enumerate()
                .any(|(i, p)| self.protection_triggered(i, p))
            {
                return Err(crate::solver::SolveError::Subdivide(rejected(
                    "Resolve interior Radau protection crossing",
                )));
            }
        }
        Ok(result)
    }
}
