//! Loading may populate immutable equations, but only a normal trial can
//! activate them. Cold-start step selection observes the active slot alone.
use super::{TransientCircuit, islands::Plans};
use crate::solver::{SolveError, cooperative, newton::StepPlan};
use em_protocol::contract::Diagnostic;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

// Count compiler entries, excluding shared cache hits and unsupported plans.
// Callers sample the process total on either side of the timed window.
static BUILDS: AtomicU64 = AtomicU64::new(0);

pub(in crate::solver) fn record_plan_build() {
    BUILDS.fetch_add(1, Ordering::Relaxed);
}

pub fn plan_builds() -> u64 {
    BUILDS.load(Ordering::Relaxed)
}

#[derive(Clone)]
pub(crate) struct PlanSlot<T> {
    value: OnceLock<T>,
    active: OnceLock<()>,
}

impl<T> Default for PlanSlot<T> {
    fn default() -> Self {
        Self {
            value: OnceLock::new(),
            active: OnceLock::new(),
        }
    }
}

impl<T> PlanSlot<T> {
    pub(crate) fn get(&self) -> Option<&T> {
        self.active.get()?;
        self.prepared()
    }

    pub(super) fn prepared(&self) -> Option<&T> {
        self.value.get()
    }

    pub(super) fn prepared_mut(&mut self) -> Option<&mut T> {
        self.value.get_mut()
    }

    pub(super) fn publish(&self, value: T) -> &T {
        self.value.get_or_init(|| value)
    }

    pub(super) fn activate(&self) {
        if self.prepared().is_some() {
            self.active.get_or_init(|| ());
        }
    }
}

#[derive(Debug, Default)]
pub struct PreparationReport {
    pub islands: usize,
    pub newton_plans: usize,
    pub linear_plans: usize,
    pub reused: usize,
    pub elapsed_us: u64,
}

impl TransientCircuit {
    async fn prepared_islands(&self) -> Result<&Plans, SolveError> {
        if let Some(plans) = self.plans.prepared() {
            return Ok(plans);
        }
        record_plan_build();
        Ok(self.plans.publish(Plans::compile(self).await?))
    }

    pub(super) async fn prepare_game_units(&self) -> Result<(), SolveError> {
        if self.plans.get().is_none() {
            self.prepared_islands().await?;
            self.plans.activate();
        }
        Ok(())
    }

    pub(super) fn requires_newton(&self) -> bool {
        self.branches
            .iter()
            .any(|b| b.element.is_nonlinear() && b.element.fixed_resistance_thermal_row().is_none())
    }

    pub(super) async fn ensure_newton(&self) -> Result<&Arc<StepPlan>, SolveError> {
        if self.newton_plan.get().is_none() {
            let plan = StepPlan::compile(&self.branches, &self.layout).await?;
            let _ = self.newton_plan.set(plan);
        }
        Ok(self
            .newton_plan
            .get()
            .expect("compiled backward Euler plan"))
    }

    pub(super) async fn prepare_coefficients(
        &self,
        report: &mut PreparationReport,
    ) -> Result<(), SolveError> {
        if self.requires_newton() {
            report.reused += usize::from(self.newton_plan.get().is_some());
            self.ensure_newton().await?;
            report.newton_plans += 1;
        }
        let prepared = self.linear_plan.prepared().is_some();
        if self.prepared_linear_storage().await?.is_some() {
            report.linear_plans += 1;
            report.reused += usize::from(prepared);
        }
        Ok(())
    }

    pub fn prepare(&self) -> Result<PreparationReport, Diagnostic> {
        let start = std::time::Instant::now();
        cooperative::complete(async {
            let mut report = PreparationReport::default();
            let prepared = self.plans.prepared().is_some();
            let plans = self.prepared_islands().await?;
            report.islands = plans.count();
            report.reused += usize::from(prepared);
            self.prepare_coefficients(&mut report).await?;
            self.prepare_island_coefficients(plans, &mut report).await?;
            report.elapsed_us = start.elapsed().as_micros() as u64;
            Ok(report)
        })
        .map_err(|error| error.diagnostic().clone())
    }
}
