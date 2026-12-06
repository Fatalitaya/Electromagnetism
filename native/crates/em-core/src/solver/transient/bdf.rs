//! Experimental variable-step BDF using the same F, Q and observation times
//! as the Radau comparison. Only accepted trajectories retain their history.
use super::*;
use crate::solver::{SolveError, cooperative::checkpoint, newton};
use std::sync::Arc;

#[derive(Debug, PartialEq)]
pub(crate) struct History {
    branches: Arc<Vec<DcBranch>>,
    end_seconds: f64,
    step_seconds: f64,
    previous_charge: Vec<Vec<f64>>,
}

impl TransientCircuit {
    pub(super) async fn bdf_trial(
        &self,
        times: [f64; 2],
        phases: [Phases; 2],
        accuracy: Accuracy,
    ) -> Result<Trial, SolveError> {
        let seed = &self.accepted;
        let h1 = times[0] - seed.time_seconds;
        let h2 = times[1] - times[0];
        let q0 = self.storage_history(seed).await?;
        let previous = seed.integration_budget.bdf.as_deref().filter(|old| {
            old.end_seconds == seed.time_seconds && Arc::ptr_eq(&old.branches, &self.branches)
        });
        let first = self
            .bdf_point(
                times[0],
                h1,
                &phases[0],
                &seed.operating_point,
                &q0,
                previous.map(|old| (old.step_seconds, old.previous_charge.as_slice())),
            )
            .await?;
        let mut q1 = Vec::with_capacity(q0.len());
        for (branch, point) in self.branches.iter().zip(&first.branches) {
            checkpoint().await;
            q1.push(
                evaluate_at_phase(branch, &point.local_values, times[0], &phases[0])?.into_charge(),
            );
        }
        let last = self
            .bdf_point(times[1], h2, &phases[1], &first, &q1, Some((h1, &q0)))
            .await?;
        let mut trial = self
            .finish_game_stage(times[1], accuracy, [first, last], phases, false)
            .await?;
        trial.end.integration_budget.bdf = Some(Arc::new(History {
            branches: self.branches.clone(),
            end_seconds: times[1],
            step_seconds: h2,
            previous_charge: q1,
        }));
        Ok(trial)
    }

    async fn bdf_point(
        &self,
        end: f64,
        h: f64,
        phases: &Phases,
        seed: &dc::DcOperatingPoint,
        charge: &[Vec<f64>],
        previous: Option<(f64, &[Vec<f64>])>,
    ) -> Result<dc::DcOperatingPoint, SolveError> {
        // Restart at order one outside the zero-stable BDF2 step ratio.
        let history = previous
            .map(|(step, q)| (h / step, q))
            .filter(|(ratio, _)| *ratio < 1.0 + 2.0_f64.sqrt());
        let (leading, trailing) = history.map_or((1.0, 0.0), |(r, _)| {
            ((1.0 + 2.0 * r) / (1.0 + r), r * r / (1.0 + r))
        });
        let evaluate = |branch: &DcBranch, x: &[f64]| {
            let i = self.layout.branch_indices[&branch.id];
            let mut e = evaluate_at_phase(branch, x, end, phases)?;
            for (row, (&q, &last)) in e.charge.iter().zip(&charge[i]).enumerate() {
                let older = history
                    .and_then(|(_, old)| old[i].get(row))
                    .copied()
                    .unwrap_or(last);
                e.residual[row] += (leading * (q - last) - trailing * (last - older)) / h;
            }
            for (df, &dq) in e.residual_jacobian.iter_mut().zip(&e.charge_jacobian) {
                *df += leading * dq / h;
            }
            Ok(e)
        };
        newton::solve_compiled_async(
            &self.branches,
            end,
            Some(seed),
            &self.layout,
            &[],
            None,
            evaluate,
        )
        .await
    }
}
