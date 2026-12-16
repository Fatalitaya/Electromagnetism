//! Locate the earliest validated crossing without committing a probe or its observations.
use super::*;

pub(super) enum Trajectory {
    Crossing(ProtectionBracket),
    Clear(AcceptedState),
}

pub(super) enum Localization {
    Retry(f64),
    Prefix(AcceptedState),
    Trip(AcceptedState, Vec<usize>),
}

// Cooperative suspension may retain event-search progress. Circuit or input changes invalidate it.
// Snapshots contain accepted state only.
pub(super) struct ProtectionBracket {
    anchor: f64,
    low: f64,
    high: AcceptedState,
    seed: Option<AcceptedState>,
    triggers: Vec<usize>,
    // Only trajectories that meet normal accuracy requirements tighten the bracket. A single-step
    // probe selects the next time to validate.
    validation_time: Option<f64>,
    bisect: bool,
}

impl ProtectionBracket {
    fn estimate(
        &self,
        circuit: &TransientCircuit,
        low: &AcceptedState,
        high: &AcceptedState,
    ) -> Option<f64> {
        let thermal = circuit.first_thermal_crossing(low, high.time_seconds);
        circuit
            .layout
            .region
            .protection_branches
            .iter()
            .copied()
            .filter_map(|i| {
                let point = &high.operating_point.branches[i];
                if thermal.is_some() && circuit.branches[i].element.thermal_node().is_some() {
                    return None;
                }
                let right = circuit.protection_margin(i, point)?;
                let left = circuit.protection_margin(i, &low.operating_point.branches[i])?;
                if left >= 0.0 || right < 0.0 {
                    return None;
                }
                let fraction = -left / (right - left);
                Some(low.time_seconds + (high.time_seconds - low.time_seconds) * fraction)
            })
            .chain(thermal)
            .filter(|time| time.is_finite())
            .min_by(f64::total_cmp)
    }

    pub(super) fn can_resume(&self, anchor: f64, end: f64) -> bool {
        self.anchor == anchor && self.high.time_seconds <= end
    }

    pub(super) fn first(
        circuit: &TransientCircuit,
        seed: Option<&AcceptedState>,
        trial: Trial,
    ) -> Result<Trajectory, Diagnostic> {
        let anchor = circuit.accepted().time_seconds;
        let mut previous = seed.cloned();
        let states = trial
            .intermediate
            .into_iter()
            .chain(std::iter::once(trial.end));
        for mut state in states {
            if let Some(seed) = seed {
                // Each substep result spans the interval since the trial began, so only the
                // original prefix needs prepending.
                state.measurements.prepend_window(&seed.measurements)?;
                let mut sampler = seed.sampler.clone();
                state.sampler.commit_samples(&mut sampler);
            }
            let triggers = protection::triggered(circuit, &state);
            if !triggers.is_empty() {
                return Ok(Trajectory::Crossing(Self {
                    anchor,
                    low: previous.as_ref().map_or(anchor, |s| s.time_seconds),
                    high: state,
                    seed: previous,
                    triggers,
                    validation_time: None,
                    bisect: false,
                }));
            }
            previous = Some(state);
        }
        Ok(Trajectory::Clear(
            previous.expect("trajectory contains an endpoint"),
        ))
    }
}

impl CircuitSession {
    pub(super) fn localize(
        &mut self,
        advancing: &TransientCircuit,
        mut crossing: ProtectionBracket,
        cursor: &mut TrialCursor,
        world_tick: bool,
        limits: &mut AdvanceBudget,
        work: &mut AdvanceWork,
    ) -> Result<Localization, Diagnostic> {
        let cancelled = limits.cancelled;
        let anchor = crossing.anchor;
        loop {
            let high = crossing.high.time_seconds;
            // The allowed event-time error is local to this window. A large
            // world clock only limits the spacing of representable endpoints.
            let tolerance = 1e-10_f64.max(high - high.next_down());
            let committing = high - crossing.low <= tolerance;
            if limits.pause_reason().is_some() {
                self.localization = Some(Box::new(crossing));
                let diagnostic = cooperative_pause(
                    cancelled,
                    "Protection localization suspended at cooperative boundary",
                );
                return Err(diagnostic);
            }
            let midpoint = crossing.low + (high - crossing.low) * 0.5;
            let seed = crossing.seed.as_ref().unwrap_or(advancing.accepted());
            static BISECTION: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let reference = *BISECTION.get_or_init(|| {
                std::env::var("EM_PROTECTION_SEARCH").as_deref() == Ok("bisection")
            });
            let seed_time = seed.time_seconds;
            let estimate_allowed = !reference
                && !committing
                && self.accuracy.is_some()
                && !crossing.bisect
                && crossing.validation_time.is_none();
            // With constant electrical power the probe and validation
            // integrate the same analytic heat balance. Validate the
            // farther side of the predicted crossing directly. Only
            // accepted trial states can narrow the verified bracket.
            let analytic = if estimate_allowed
                && !crate::solver::transient::reference_replay()
                && high - crossing.low > 4.0 * tolerance
            {
                advancing.first_thermal_crossing(seed, high).and_then(|t| {
                    let time = if t - crossing.low > high - t {
                        t - 0.25 * tolerance
                    } else {
                        t + 0.25 * tolerance
                    };
                    (time > crossing.low && time < high).then_some(time)
                })
            } else {
                None
            };
            let probe = estimate_allowed && analytic.is_none();
            let interior = |t: f64| {
                if high - crossing.low <= 4.0 * tolerance {
                    midpoint
                } else {
                    t.clamp(crossing.low + tolerance, high - tolerance)
                }
            };
            let middle = if committing {
                high
            } else if let Some(time) = analytic {
                time
            } else if probe {
                interior(
                    crossing
                        .estimate(advancing, seed, &crossing.high)
                        .unwrap_or(midpoint),
                )
            } else {
                crossing.validation_time.unwrap_or(midpoint)
            };
            let middle = if cursor.policy.backward_euler() {
                middle.min(seed.sampler.next_time())
            } else {
                middle
            };
            let committing = committing && middle == high;
            if !committing && (middle <= crossing.low || middle >= high) {
                let diagnostic = Diagnostic {
                    status: Status::Rejected,
                    reason: "Protection bracket cannot be bisected at floating-point resolution"
                        .into(),
                };
                return Err(diagnostic);
            }
            crate::solver::progress::trial(anchor, middle, *work);
            let timing = crate::solver::progress::localization_start();
            let purpose = if probe {
                TrialPurpose::ProtectionProbe
            } else {
                TrialPurpose::ProtectionValidation
            };
            let trial = cursor.poll(
                advancing,
                crossing.seed.as_ref(),
                middle,
                self.accuracy,
                purpose,
                false,
                world_tick,
                limits,
            );
            crate::solver::progress::localization_end(
                timing,
                probe,
                committing,
                trial.is_ready(),
                matches!(&trial, Poll::Ready(Err(_)))
                    || matches!(&trial, Poll::Ready(Ok(t)) if t.error > 1.0),
            );
            let trial = match trial {
                Poll::Pending => {
                    self.localization = Some(Box::new(crossing));
                    let diagnostic = cooperative_pause(
                        cancelled,
                        "Protection localization suspended at cooperative boundary",
                    );
                    return Err(diagnostic);
                }
                Poll::Ready(trial) => {
                    work.localization_trials = work.localization_trials.saturating_add(1);
                    trial
                }
            };
            if probe {
                if let Ok(approximation) = &trial
                    && approximation.error <= 1.0
                {
                    let point = &approximation.end;
                    let prediction = if protection::triggered(advancing, point).is_empty() {
                        crossing.estimate(advancing, point, &crossing.high)
                    } else {
                        crossing.estimate(advancing, seed, point)
                    };
                    crossing.validation_time = Some(interior(prediction.unwrap_or(middle)));
                    continue;
                }
                if trial.as_ref().is_ok_and(|trial| trial.error > 1.0)
                    || trial.as_ref().is_err_and(|error| error.retryable())
                {
                    // An inconclusive estimate leaves the verified endpoints in place.
                    crossing.bisect = true;
                    continue;
                }
            }
            if cursor.window_end.is_some()
                && !probe
                && let Some(retry_end) = cursor.policy.retry_end(seed_time, middle, trial.as_ref())
            {
                work.rejected_steps = work.rejected_steps.saturating_add(1);
                crossing.validation_time = Some(if retry_end < high { retry_end } else { middle });
                continue;
            }
            let failure = match &trial {
                Err(error) => Some((error.diagnostic().reason.clone(), error.retryable())),
                Ok(trial) if !trial.error.is_finite() || trial.error > 1.0 => {
                    Some(("Protection localization accuracy failed".into(), true))
                }
                _ => None,
            };
            if let Some((reason, retryable)) = failure {
                crate::solver::progress::failure(&reason);
                work.rejected_steps = work.rejected_steps.saturating_add(1);
                if retryable
                    && let Some(accuracy) = self.accuracy
                    && let Some(next) = reduced_step(
                        seed_time,
                        middle,
                        (middle - seed_time) * 0.5,
                        accuracy.minimum_step,
                    )
                {
                    return Ok(Localization::Retry(next));
                }
                let diagnostic = Diagnostic {
                    status: Status::Rejected,
                    reason,
                };
                return Err(diagnostic);
            }
            let old_width = high - crossing.low;
            crossing.validation_time = None;
            let trial = trial.expect("successful localization trial");
            match ProtectionBracket::first(advancing, crossing.seed.as_ref(), trial) {
                Ok(Trajectory::Crossing(mut localized)) => {
                    if crossing.low < localized.high.time_seconds {
                        localized.low = localized.low.max(crossing.low);
                    }
                    let verified = committing && localized.high.time_seconds == high;
                    crossing = localized;
                    if verified {
                        break;
                    }
                }
                Ok(Trajectory::Clear(prefix)) if committing => {
                    // If the refined trajectory disagrees with the stored upper point,
                    // reintegrate a shorter window from accepted state.
                    work.rejected_steps = work.rejected_steps.saturating_add(1);
                    let minimum = self.accuracy.map_or(0.0, |a| a.minimum_step);
                    if let Some(next) =
                        reduced_step(seed_time, middle, (middle - seed_time) * 0.5, minimum)
                    {
                        return Ok(Localization::Retry(next));
                    }
                    // No shorter representable trial exists. The validated
                    // prefix satisfies the error bound and contains no trip.
                    // Resume the search from it, discarding the stale upper
                    // estimate without inventing a protection event.
                    self.suggested_step = minimum.max(middle.next_up() - middle);
                    return Ok(Localization::Prefix(prefix));
                }
                Ok(Trajectory::Clear(prefix)) => {
                    crossing.low = prefix.time_seconds;
                    crossing.seed = Some(prefix);
                }
                Err(error) => {
                    work.rejected_steps = work.rejected_steps.saturating_add(1);
                    return Err(error);
                }
            }
            crossing.bisect = crossing.high.time_seconds - crossing.low > old_width * 0.75;
        }
        if cancelled.load(Ordering::Acquire) {
            let diagnostic = cooperative_pause(cancelled, "Protection localization suspended");
            return Err(diagnostic);
        }
        let ProtectionBracket { high, triggers, .. } = crossing;
        if crate::solver::progress::tracing_trial_limits() {
            for &i in &triggers {
                let branch = &advancing.branches[i];
                let high_margin = advancing.protection_margin(i, &high.operating_point.branches[i]);
                eprintln!(
                    "verified_protection branch={:?} direction=armed_to_triggered anchor_s={anchor:.17e} bracket_offset_s=[{:.17e},{:.17e}] margin={high_margin:?}",
                    branch.id.0,
                    crossing.low - anchor,
                    high.time_seconds - anchor
                );
            }
        }
        if self.next_event.checked_add(triggers.len() as u64).is_none() {
            let diagnostic = Diagnostic {
                status: Status::Rejected,
                reason: "Protection event identity exhausted".into(),
            };
            return Err(diagnostic);
        }
        Ok(Localization::Trip(high, triggers))
    }
}
