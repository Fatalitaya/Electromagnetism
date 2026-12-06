//! Inclusive timings for a single-threaded standalone capture. Suspended Newton
//! iterations use the cumulative poll clock, excluding time between JNI slices.
use std::{cell::RefCell, time::{Duration, Instant}};

#[derive(Default)]
pub struct ReplayProfile {
    pub topology: Duration,
    pub layouts: u64,
    pub integration: Duration,
    pub nonlinear: Duration,
    pub crossing_search: Duration,
    pub crossing_retries: u64,
    pub min_trial_seconds: Option<f64>,
    pub min_accepted_seconds: Option<f64>,
    pub max_newton_per_trial: u64,
    pub failed_trials: u64,
    pub radau_newton_errors: u64,
    trial_iterations: u64,
    poll_start: Option<Instant>,
}

thread_local! {
    static CURRENT: RefCell<Option<ReplayProfile>> = const { RefCell::new(None) };
}

pub fn collect<T>(run: impl FnOnce() -> T) -> (T, ReplayProfile) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) { CURRENT.take(); }
    }
    assert!(CURRENT.replace(Some(ReplayProfile::default())).is_none());
    let _reset = Reset;
    let result = run();
    (result, CURRENT.take().unwrap())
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

pub(crate) enum Section { Layout, Newton, Crossing }

pub(crate) struct Timer(Section, Instant, Duration);

impl Timer {
    pub(crate) fn start(section: Section) -> Option<Self> {
        CURRENT.with_borrow(|slot| {
            let p = slot.as_ref()?;
            let now = Instant::now();
            let clock = if matches!(section, Section::Newton) {
                p.integration + now.duration_since(p.poll_start?)
            } else { Duration::ZERO };
            Some(Self(section, now, clock))
        })
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        CURRENT.with_borrow_mut(|slot| {
            let Some(p) = slot.as_mut() else { return };
            match self.0 {
                Section::Layout => { p.layouts += 1; p.topology += self.1.elapsed(); }
                Section::Newton => {
                    let clock = p.integration + p.poll_start.map_or(Duration::ZERO, |s| s.elapsed());
                    p.nonlinear += clock.saturating_sub(self.2);
                }
                Section::Crossing => p.crossing_search += self.1.elapsed(),
            }
        });
    }
}

pub(crate) fn trial(seconds: f64) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(p) = slot { p.min_trial_seconds = Some(seconds.min(p.min_trial_seconds.unwrap_or(seconds))); }
    });
}

pub(crate) fn begin_trial() {
    CURRENT.with_borrow_mut(|slot| { if let Some(p) = slot { p.trial_iterations = 0; } });
}

pub(crate) fn newton_iteration() {
    CURRENT.with_borrow_mut(|slot| { if let Some(p) = slot { p.trial_iterations += 1; } });
}

pub(crate) fn finish_trial(error: Option<&super::SolveError>) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(p) = slot {
            p.max_newton_per_trial = p.max_newton_per_trial.max(p.trial_iterations);
            p.failed_trials += u64::from(error.is_some());
            p.radau_newton_errors += u64::from(matches!(error, Some(super::SolveError::RadauNewton(_))));
        }
    });
}

pub(crate) fn accepted(seconds: f64) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(p) = slot { p.min_accepted_seconds = Some(seconds.min(p.min_accepted_seconds.unwrap_or(seconds))); }
    });
}

pub(crate) fn crossing_retry() {
    CURRENT.with_borrow_mut(|slot| { if let Some(p) = slot { p.crossing_retries += 1; } });
}
