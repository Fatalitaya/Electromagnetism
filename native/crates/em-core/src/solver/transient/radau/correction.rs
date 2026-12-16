//! Linear solves for one coupled Newton iteration sequence.
use super::{Matrix, SolveError, reference_replay, rejected};
use crate::solver::sparse::{
    PreparedMatrix, Symbolic,
    reduction::{RecoveryWorkspace, Reduced},
};
use std::sync::Arc;

enum Reduction {
    Deferred(f64),
    Ready(Arc<Reduced>),
    Unavailable,
}

pub(super) struct CorrectionPlan<'a> {
    symbolic: &'a Symbolic,
    fixed: &'a Arc<Matrix>,
    changing: &'a [usize],
    reduction: Reduction,
    affine: Option<Arc<PreparedMatrix>>,
    require_ports: bool,
}

impl<'a> CorrectionPlan<'a> {
    pub(super) async fn new(
        symbolic: &'a Symbolic,
        fixed: &'a Arc<Matrix>,
        changing: &'a [usize],
        step_seconds: f64,
        linear: bool,
        allow_reduction: bool,
        require_ports: bool,
    ) -> Result<Self, SolveError> {
        // A radio row update and a converged predictor both bypass the Schur
        // reduction. Defer its preparation until a correction needs it.
        let reduction = if allow_reduction {
            Reduction::Deferred(step_seconds)
        } else {
            Reduction::Unavailable
        };
        let affine = if linear && allow_reduction {
            Some(
                symbolic
                    .affine_stage(fixed, step_seconds)
                    .await
                    .map_err(SolveError::radau_newton)?,
            )
        } else {
            None
        };
        Ok(Self {
            symbolic,
            fixed,
            changing,
            reduction,
            affine,
            require_ports,
        })
    }

    pub(super) async fn solve(
        &mut self,
        jacobian: &Matrix,
        rhs: &[f64],
        tolerance: &[f64],
        balanced: bool,
        recovery: &mut RecoveryWorkspace,
    ) -> Result<Vec<f64>, SolveError> {
        let symbolic = self.symbolic;
        if let Reduction::Deferred(h) = self.reduction {
            self.reduction = symbolic
                .stage_reduction(self.fixed, self.changing, h)
                .await
                .map_err(SolveError::radau_newton)?
                .map_or(Reduction::Unavailable, Reduction::Ready);
        }
        if let Reduction::Ready(plan) = &self.reduction {
            if plan.prefer_full_solve()
                && let Ok(dx) = jacobian.solve_after_reduction(rhs, symbolic).await
            {
                return Ok(dx);
            }
            if let Some(dx) = plan
                .solve_stage(
                    self.fixed,
                    jacobian,
                    self.changing,
                    rhs,
                    (!reference_replay()).then_some(tolerance),
                    !balanced,
                    recovery,
                )
                .await
                .map_err(SolveError::radau_newton)?
            {
                return Ok(dx);
            }
        }
        if self.require_ports {
            return Err(
                rejected("Port stage comparison requires a successful reduced solve").into(),
            );
        }
        if matches!(self.reduction, Reduction::Ready(_)) {
            let _timer = crate::solver::replay_profile::Timer::start(
                crate::solver::replay_profile::Section::StageFallback,
            );
            return jacobian
                .solve_after_reduction(rhs, symbolic)
                .await
                .map_err(SolveError::radau_newton);
        }
        if let Some(affine) = &self.affine {
            return affine
                .solve(rhs, symbolic)
                .await
                .map_err(SolveError::radau_newton);
        }
        jacobian
            .solve_newton_async(rhs, symbolic)
            .await
            .map_err(SolveError::radau_newton)
    }
}
