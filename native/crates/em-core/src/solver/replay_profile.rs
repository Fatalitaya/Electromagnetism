//! Inclusive timings for a single-threaded standalone capture. Suspended Newton
//! iterations use the cumulative poll clock, excluding time between JNI slices.
use std::{
    cell::RefCell,
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct ReplayProfile {
    /// Candidate attempts and actual halvings grouped by the junction setting the initial bound.
    pub line_search: std::collections::BTreeMap<&'static str, [u64; 2]>,
    /// Completed collocation estimates by dominant quantity [within tolerance, over tolerance].
    pub collocation_limits: std::collections::BTreeMap<&'static str, [u64; 2]>,
    /// Number of harmonic routing decisions by qualification, candidate path or fallback.
    pub harmonic_decisions: std::collections::BTreeMap<&'static str, u64>,
    /// Model code of the first unsupported branch seen during each plan compilation.
    pub harmonic_unsupported: std::collections::BTreeMap<[u64; 2], u32>,
    /// Active polling time by outer trial purpose. Includes all nested solver work.
    pub advance_trials: Duration,
    pub probe_trials: Duration,
    pub validation_trials: Duration,
    pub ringing_trials: Duration,
    pub topology: Duration,
    pub layouts: u64,
    pub integration: Duration,
    pub nonlinear: Duration,
    pub reduced_recovery: Duration,
    pub backward_error: Duration,
    pub stage_fallback: Duration,
    pub failed_recovery_rows: std::collections::BTreeMap<usize, u64>,
    pub repeated_failed_systems: Option<u64>,
    previous_failure: Option<(super::sparse::Matrix, Vec<f64>)>,
    pub crossing_search: Duration,
    pub crossing_retries: u64,
    pub min_trial_seconds: Option<f64>,
    pub min_accepted_seconds: Option<f64>,
    pub max_newton_per_trial: u64,
    pub full_newton_iterations: u64,
    pub failed_trials: u64,
    pub radau_newton_errors: u64,
    pub bridge_solves: u64,
    pub bridge_fallbacks: u64,
    pub bridge_iterations: u64,
    pub max_bridge_iterations: u64,
    pub min_radau_damping: Option<f64>,
    pub min_newton_damping: Option<f64>,
    pub max_radau_residual_ratio: f64,
    pub damped_radau_updates: u64,
    trial_iterations: u64,
    poll_start: Option<Instant>,
}

thread_local! {
    static CURRENT: RefCell<Option<ReplayProfile>> = const { RefCell::new(None) };
    static MATRIX_SEQUENCE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Emit the first and then exponentially spaced sparse systems during a standalone replay.
pub fn with_matrix_samples(run: impl FnOnce()) {
    struct Reset(u64);
    impl Drop for Reset {
        fn drop(&mut self) {
            MATRIX_SEQUENCE.set(self.0);
        }
    }
    let _reset = Reset(MATRIX_SEQUENCE.replace(1));
    run();
}

pub(crate) fn sampling_matrices() -> bool {
    MATRIX_SEQUENCE.get() != 0
}

pub(crate) fn matrix_sample() -> Option<(u64, Instant)> {
    let seq = MATRIX_SEQUENCE.get();
    if seq == 0 {
        return None;
    }
    MATRIX_SEQUENCE.set(seq.saturating_add(1));
    seq.is_power_of_two().then(|| (seq, Instant::now()))
}

pub fn collect<T>(run: impl FnOnce() -> T) -> (T, ReplayProfile) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CURRENT.take();
        }
    }
    assert!(CURRENT.replace(Some(ReplayProfile::default())).is_none());
    let _reset = Reset;
    let _chokes = super::transient::choke_mode::trace_replay();
    let result = run();
    (result, CURRENT.take().unwrap())
}

pub(crate) fn line_search(device: &'static str, attempts: u64, halvings: u64) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(profile) = slot {
            let counts = profile.line_search.entry(device).or_default();
            counts[0] += attempts;
            counts[1] += halvings;
        }
    });
}

pub(crate) fn collocation_limit(quantity: &'static str, score: f64) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(profile) = slot {
            profile.collocation_limits.entry(quantity).or_default()[usize::from(score > 1.0)] += 1;
        }
    });
}

pub(crate) fn harmonic_decision(reason: &'static str) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(profile) = slot {
            *profile.harmonic_decisions.entry(reason).or_default() += 1;
        }
    });
}

pub(crate) fn harmonic_unsupported(branch: &super::dc::DcBranch) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(profile) = slot {
            profile
                .harmonic_unsupported
                .entry(branch.id.0)
                .or_insert_with(|| branch.element.parameters().0);
        }
    });
}

pub fn poll<T>(run: impl FnOnce() -> T) -> T {
    let started = CURRENT.with_borrow_mut(|slot| {
        let p = slot.as_mut()?;
        let start = Instant::now();
        p.poll_start = Some(start);
        Some(start)
    });
    let result = run();
    if let Some(start) = started {
        CURRENT.with_borrow_mut(|slot| {
            let p = slot.as_mut().unwrap();
            p.integration += start.elapsed();
            p.poll_start = None;
        });
    }
    result
}

pub(crate) fn trial_poll_start() -> Option<Instant> {
    CURRENT.with_borrow(|slot| slot.as_ref().map(|_| Instant::now()))
}

pub(crate) fn record_trial_time(
    start: Instant,
    select: impl FnOnce(&mut ReplayProfile) -> &mut Duration,
) {
    let elapsed = start.elapsed();
    CURRENT.with_borrow_mut(|slot| {
        if let Some(profile) = slot {
            *select(profile) += elapsed;
        }
    });
}

pub(crate) enum Section {
    Layout,
    Newton,
    Crossing,
    ReducedRecovery,
    BackwardError,
    StageFallback,
}

/// Enable the extra matrix copies only for the standalone failure comparison.
pub fn compare_failed_systems() {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(profile) = slot {
            profile.repeated_failed_systems = Some(0);
        }
    });
}

pub(crate) fn failed_recovery_row(row: usize, matrix: &super::sparse::Matrix, rhs: &[f64]) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(profile) = slot {
            *profile.failed_recovery_rows.entry(row).or_default() += 1;
            if let Some(count) = &mut profile.repeated_failed_systems {
                if profile
                    .previous_failure
                    .as_ref()
                    .is_some_and(|(old, values)| old == matrix && values.as_slice() == rhs)
                {
                    *count += 1;
                } else {
                    profile.previous_failure = Some((matrix.clone(), rhs.to_vec()));
                }
            }
        }
    });
}

pub(crate) struct Timer(Section, Instant, Duration);

impl Timer {
    pub(crate) fn start(section: Section) -> Option<Self> {
        CURRENT.with_borrow(|slot| {
            let p = slot.as_ref()?;
            let now = Instant::now();
            let clock = if matches!(
                section,
                Section::Newton
                    | Section::ReducedRecovery
                    | Section::BackwardError
                    | Section::StageFallback
            ) {
                p.integration + now.duration_since(p.poll_start?)
            } else {
                Duration::ZERO
            };
            Some(Self(section, now, clock))
        })
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        CURRENT.with_borrow_mut(|slot| {
            let Some(p) = slot.as_mut() else { return };
            match self.0 {
                Section::Layout => {
                    p.layouts += 1;
                    p.topology += self.1.elapsed();
                }
                Section::Crossing => p.crossing_search += self.1.elapsed(),
                ref section => {
                    let clock =
                        p.integration + p.poll_start.map_or(Duration::ZERO, |s| s.elapsed());
                    let counter = match section {
                        Section::Newton => &mut p.nonlinear,
                        Section::ReducedRecovery => &mut p.reduced_recovery,
                        Section::BackwardError => &mut p.backward_error,
                        Section::StageFallback => &mut p.stage_fallback,
                        _ => unreachable!(),
                    };
                    *counter += clock.saturating_sub(self.2);
                }
            }
        });
    }
}

pub(crate) fn trial(seconds: f64) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(p) = slot {
            p.min_trial_seconds = Some(seconds.min(p.min_trial_seconds.unwrap_or(seconds)));
        }
    });
}

pub(crate) fn begin_trial() {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(p) = slot {
            p.trial_iterations = 0;
        }
    });
}

pub(crate) fn bridge_solve(iterations: u64, fallback: bool) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(p) = slot {
            p.bridge_solves += 1;
            p.bridge_fallbacks += u64::from(fallback);
            p.bridge_iterations += iterations;
            p.max_bridge_iterations = p.max_bridge_iterations.max(iterations);
        }
    });
}

pub(crate) fn full_newton_iteration() {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(p) = slot {
            p.full_newton_iterations += 1;
        }
    });
}

pub(crate) fn newton_iteration() {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(p) = slot {
            p.trial_iterations += 1;
        }
    });
}

pub(crate) fn newton_damping(fraction: f64) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(p) = slot {
            p.min_newton_damping = Some(fraction.min(p.min_newton_damping.unwrap_or(fraction)));
        }
    });
}

pub(crate) fn radau_update(damping: f64, residual_ratio: f64) {
    newton_damping(damping);
    CURRENT.with_borrow_mut(|slot| {
        if let Some(p) = slot {
            p.min_radau_damping = Some(damping.min(p.min_radau_damping.unwrap_or(damping)));
            p.max_radau_residual_ratio = p.max_radau_residual_ratio.max(residual_ratio);
            p.damped_radau_updates += u64::from(damping < 1.0);
        }
    });
}

pub(crate) fn finish_trial(error: Option<&super::SolveError>) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(p) = slot {
            p.max_newton_per_trial = p.max_newton_per_trial.max(p.trial_iterations);
            p.failed_trials += u64::from(error.is_some());
            p.radau_newton_errors +=
                u64::from(matches!(error, Some(super::SolveError::RadauNewton(_))));
        }
    });
}

pub(crate) fn accepted(seconds: f64) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(p) = slot {
            p.min_accepted_seconds = Some(seconds.min(p.min_accepted_seconds.unwrap_or(seconds)));
        }
    });
}

pub(crate) fn crossing_retry() {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(p) = slot {
            p.crossing_retries += 1;
        }
    });
}
