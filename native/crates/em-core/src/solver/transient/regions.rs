//! Select a whole-window model only inside a gameplay advance. Reference
//! replays and independent protection probes keep their original equations.
use super::*;
use crate::solver::SolveError;

fn trace(model: &str) {
    if crate::solver::experiment::options().diagnostics {
        eprintln!("region model={model}");
    }
}

impl TransientCircuit {
    pub(crate) async fn region_window(
        &self,
        end: f64,
        accuracy: Accuracy,
        policy: &mut GameStepPolicy,
        units: &mut Vec<GameStepPolicy>,
    ) -> Result<Trial, SolveError> {
        // A transformer may span voltage references. Plans joins those
        // references as well as shared clocks and broadcast routes first.
        if self.layout.references.len() > 1 {
            self.prepare_game_units().await?;
            if self.multirate_ready() {
                trace("independent");
                return self.multirate_window(end, accuracy, units).await;
            }
        }
        self.local_region_window(end, accuracy, policy).await
    }

    pub(super) async fn local_region_window(
        &self,
        end: f64,
        accuracy: Accuracy,
        policy: &mut GameStepPolicy,
    ) -> Result<Trial, SolveError> {
        let obs = &self.layout.game_observations;
        if obs.has_mixer {
            if let Some(hz) = self.envelope_frequency()
                && (end - self.accepted.time_seconds) * hz >= 4.
            {
                let mut candidate_policy = *policy;
                match self
                    .clone()
                    .envelope_window(end, hz, accuracy, &mut candidate_policy)
                    .await
                {
                    Ok(t) if t.error <= 1. && t.end.time_seconds == end => {
                        *policy = candidate_policy;
                        trace("envelope");
                        return Ok(t);
                    }
                    Err(e) if !e.retryable() => return Err(e),
                    _ => trace("envelope-declined"),
                }
            }
            trace("carrier");
        } else if !obs.has_rectifier
            && self.branches.iter().all(|b| {
                !matches!(
                    b.element,
                    Element::Relay { .. } | Element::Bipolar(_) | Element::Mosfet(_)
                )
            })
        {
            match self.harmonic_trial(end, accuracy, true).await {
                Ok(Some(t)) if t.error <= 1. && t.end.time_seconds == end => {
                    trace("phasor");
                    return Ok(t);
                }
                Err(e) if !e.retryable() => return Err(e),
                _ => trace("winding-transient"),
            }
        } else {
            trace("converter");
        }
        let started = crate::solver::experiment::options()
            .diagnostics
            .then(std::time::Instant::now);
        let result = self.port_window(end).await;
        if let Some(started) = started {
            eprintln!(
                "region ports branches={} wall_us={} outcome={}",
                self.branches.len(),
                started.elapsed().as_micros(),
                match &result {
                    Ok(t) if t.end.time_seconds < end => "prefix",
                    Ok(_) => "complete",
                    Err(_) => "declined",
                }
            );
        }
        result
    }
}
