//! Keep diagnostics per calling thread so they remain readable while the game thread waits in JNI.
//! They are separate from physical state and the wire protocol.
use em_protocol::contract::{Advance, AdvanceWork, Diagnostic, Id};
use std::{
    cell::RefCell,
    io::Write,
    time::{Duration, Instant},
};

// All domain workers share the launch configuration. Reading the process
// environment at every slice otherwise serializes even unprofiled advances.
fn progress_log() -> Option<&'static std::path::Path> {
    static LOG: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    LOG.get_or_init(|| std::env::var_os("EM_NATIVE_PROGRESS_LOG").map(Into::into))
        .as_deref()
}

thread_local! {
    static ACTIVE: RefCell<Option<Progress>> = const { RefCell::new(None) };
}

/// Per-process replay diagnostics. A suspended outer trial can span several
/// JNI slices, each with a fresh Progress. Keep its iteration count until it
/// returns, and report protection probes separately from ordinary advances.
#[derive(Default)]
struct TrialHistogram {
    origin: Option<f64>,
    pending: Option<(f64, f64, &'static str, u64)>,
    bins: std::collections::BTreeMap<
        (
            i64,
            &'static str,
            &'static str,
            Option<[u64; 2]>,
            &'static str,
        ),
        [u64; 3],
    >,
}

thread_local! {
    static TRIAL_HISTOGRAM: RefCell<Option<TrialHistogram>> = const { RefCell::new(None) };
}

pub fn profile_trial_limits(run: impl FnOnce()) {
    TRIAL_HISTOGRAM.with_borrow_mut(|slot| *slot = Some(TrialHistogram::default()));
    run();
    let histogram = TRIAL_HISTOGRAM.with_borrow_mut(Option::take).unwrap();
    for ((offset_ms, purpose, method, branch, quantity), [passed, rejected, newton]) in
        histogram.bins
    {
        eprintln!(
            "offset_ms={offset_ms} purpose={purpose} method={method:?} branch={branch:?} quantity={quantity:?} passed={passed} rejected={rejected} newton={newton}"
        );
    }
}

pub(crate) fn tracing_trial_limits() -> bool {
    TRIAL_HISTOGRAM.with_borrow(Option::is_some)
}

pub(crate) fn trial_iteration_start() -> Option<u64> {
    TRIAL_HISTOGRAM.with_borrow(|slot| {
        slot.as_ref()
            .and_then(|_| ACTIVE.with_borrow(|p| p.as_ref().map(|p| p.newton_iterations)))
    })
}

pub(crate) fn record_trial_poll(
    before: u64,
    start: f64,
    end: f64,
    purpose: &'static str,
    method: &'static str,
    result: &std::task::Poll<Result<super::transient::Trial, super::SolveError>>,
) {
    TRIAL_HISTOGRAM.with_borrow_mut(|slot| {
        let Some(h) = slot else { return };
        ACTIVE.with_borrow(|active| {
            let Some(p) = active else { return };
            let origin = *h.origin.get_or_insert(start);
            let iterations = p.newton_iterations - before
                + h.pending
                    .take()
                    .filter(|(a, b, k, _)| (*a, *b, *k) == (start, end, purpose))
                    .map_or(0, |v| v.3);
            let std::task::Poll::Ready(result) = result else {
                h.pending = Some((start, end, purpose, iterations));
                return;
            };
            let estimate = result.as_ref().ok().and_then(|trial| {
                [p.errors.estimate, p.errors.previous]
                    .into_iter()
                    .flatten()
                    .find(|e| e.score == trial.error && e.start >= start && e.start < end)
            });
            let passed = result.as_ref().is_ok_and(|trial| trial.error <= 1.0);
            let quantity = estimate.map_or(
                if result.is_err() {
                    "solver failure"
                } else {
                    "unattributed"
                },
                |e| e.quantity,
            );
            let key = (
                ((start - origin) * 1000.0).floor() as i64,
                purpose,
                estimate.map_or(method, |e| e.method),
                estimate.and_then(|e| e.branch.map(|id| id.0)),
                quantity,
            );
            let counts = h.bins.entry(key).or_default();
            counts[usize::from(!passed)] += 1;
            counts[2] += iterations;
        });
    });
}

/// Return the latest advance counters on this thread, including worker contributions.
/// EM_NATIVE_PROGRESS_LOG enables additional timing.
#[derive(Clone, Copy, Default)]
pub struct AdvanceProfile {
    pub harmonic_trials: u64,
    pub game_stages: u64,
    pub symbolic_rebuilds: u64,
    pub sample_points: u64,
    pub sampling_us: u128,
    pub envelope_validation_us: u128,
    pub fixed_assembly_us: u128,
    pub fixed_cache_hits: u64,
    pub carrier_steps: u64,
    pub envelope_steps: u64,
    pub envelope_batches: u64,
    pub max_reduced_unknowns: usize,
    pub radau_fallbacks: u64,
    pub newton_iterations: u64,
    pub backtracks: u64,
    pub linear_solves: u64,
    pub factorizations: u64,
    pub reduced_factorizations: u64,
    pub recovery_failures: u64,
    pub second_rhs_solves: u64,
    pub factor_hits: u64,
    pub factor_update_attempts: u64,
    pub factor_update_accepted: u64,
    pub factor_update_rejected_contraction: u64,
    pub factor_update_rejected_residual: u64,
    pub factor_update_rejected_limit: u64,
    pub factor_update_rejected_substitution: u64,
    pub factor_us: u128,
    pub assembly_us: u128,
    pub substitution_us: u128,
    pub max_unknowns: usize,
    pub max_nonzeros: usize,
    pub localization_probe_us: u128,
    pub localization_validation_us: u128,
    pub localization_newton_iterations: u64,
    pub localization_factorizations: u64,
}
impl AdvanceProfile {
    /// Attempts, accepted updates, then contraction, residual, iteration and substitution failures.
    pub fn factor_update_counts(&self) -> [u64; 6] {
        [
            self.factor_update_attempts,
            self.factor_update_accepted,
            self.factor_update_rejected_contraction,
            self.factor_update_rejected_residual,
            self.factor_update_rejected_limit,
            self.factor_update_rejected_substitution,
        ]
    }
}
thread_local! {
    static LAST: std::cell::Cell<AdvanceProfile> = Default::default();
    static PROFILE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn profile_advance<T>(advance: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            PROFILE.set(self.0);
        }
    }
    let _reset = Reset(PROFILE.replace(true));
    advance()
}
pub fn last_advance_profile() -> AdvanceProfile {
    LAST.get()
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ErrorEstimate {
    method: &'static str,
    start: f64,
    step: f64,
    branch: Option<Id>,
    quantity: &'static str,
    score: f64,
    physical: Option<(f64, f64, f64, f64)>,
}

impl std::fmt::Display for ErrorEstimate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} start={} step={} branch={:?} quantity={} normalized error=",
            self.method, self.start, self.step, self.branch, self.quantity
        )?;
        if self.score.is_nan() {
            f.write_str("unavailable")?;
        } else {
            write!(f, "{}", self.score)?;
        }
        if let Some((difference, allowance, volts, amps)) = self.physical {
            write!(
                f,
                " residual={difference:e} allowance={allowance:e} seed_voltage_V={volts:e} seed_current_A={amps:e}"
            )?;
        }
        Ok(())
    }
}

#[derive(Default, Clone, Debug)]
pub(crate) struct ErrorHistory {
    estimate: Option<ErrorEstimate>,
    previous: Option<ErrorEstimate>,
    first_rejected: Option<(ErrorEstimate, Option<std::sync::Arc<str>>)>,
    rejected: Option<(ErrorEstimate, Option<std::sync::Arc<str>>)>,
    maximum: Option<ErrorEstimate>,
}

impl ErrorHistory {
    fn merge(&mut self, other: Self) {
        if let Some(e) = other.estimate {
            self.previous = other.previous.or(self.estimate);
            self.estimate = Some(e);
        }
        if let Some(first) = other.first_rejected
            && self
                .first_rejected
                .as_ref()
                .is_none_or(|r| first.0.start < r.0.start)
        {
            self.first_rejected = Some(first);
        }
        if let Some(r) = other.rejected {
            self.rejected = Some(r);
        }
        if other
            .maximum
            .is_some_and(|e| self.maximum.is_none_or(|m| e.score > m.score))
        {
            self.maximum = other.maximum;
        }
    }
}

pub(crate) fn restore_errors(history: ErrorHistory) {
    update(|p| p.errors = history);
}
pub(crate) fn errors() -> ErrorHistory {
    ACTIVE.with(|slot| {
        slot.borrow()
            .as_ref()
            .map_or_else(Default::default, |p| p.errors.clone())
    })
}

pub(super) struct Progress {
    errors: ErrorHistory,
    request: Advance,
    started: Instant,
    reported: Instant,
    time: f64,
    step: f64,
    smallest_step: f64,
    work: AdvanceWork,
    plan: (usize, usize, usize, usize, &'static str),
    final_validation: Duration,
    failed_probes: u64,
    localization: [Duration; 2],
    localization_counts: [u64; 5],
    newton_iterations: u64,
    backtracks: u64,
    linear_solves: u64,
    fast_trials: u64,
    harmonic_trials: u64,
    mixed_intervals: u64,
    periodic_fallbacks: u64,
    newton_trials: u64,
    newton_element_batches: u64,
    largest_error: f64,
    error_branch: Option<Id>,
    error_quantity: &'static str,
    step_limits: [u64; 5],
    trajectory_time: [Duration; 3],
    refinement: [u64; 5],
    harmonic_plan: &'static str,
    limiting_components: std::collections::HashMap<(Option<Id>, &'static str), u64>,
    game_stages: u64,
    symbolic_rebuilds: u64,
    sample_points: u64,
    sampling: Duration,
    envelope_validation: Duration,
    fixed_assembly: Duration,
    fixed_cache_hits: u64,
    carrier_steps: u64,
    envelope_steps: u64,
    envelope_batches: u64,
    max_reduced_unknowns: usize,
    radau_fallbacks: u64,
    last_failure: Option<String>,
    phase: &'static str,
    profile: bool,
    assembly: Duration,
    factorization: Duration,
    substitution: Duration,
    factorizations: u64,
    cache_hits: u64,
    factor_updates: [u64; 5],
    reduced_factorizations: u64,
    recovery_failures: u64,
    second_rhs_solves: u64,
    winding_error: Option<(Id, [f64; 8], f64)>,
    largest_matrix: usize,
    largest_factor: usize,
    peak_nonzeros: usize,
}

pub(crate) struct Guard;

pub(crate) fn begin(request: Advance) -> Guard {
    let now = Instant::now();
    ACTIVE.with(|slot| {
        *slot.borrow_mut() = Some(Progress {
            game_stages: 0,
            symbolic_rebuilds: 0,
            sample_points: 0,
            carrier_steps: 0,
            envelope_steps: 0,
            envelope_batches: 0,
            max_reduced_unknowns: 0,
            sampling: Duration::ZERO,
            envelope_validation: Duration::ZERO,
            fixed_assembly: Duration::ZERO,
            fixed_cache_hits: 0,
            errors: Default::default(),
            request,
            started: now,
            reported: now,
            time: request.accepted_start,
            step: 0.0,
            smallest_step: f64::INFINITY,
            work: AdvanceWork::default(),
            plan: (0, 0, 0, 0, "unexamined"),
            final_validation: Duration::ZERO,
            failed_probes: 0,
            localization: [Duration::ZERO; 2],
            localization_counts: [0; 5],
            newton_iterations: 0,
            backtracks: 0,
            linear_solves: 0,
            newton_element_batches: 0,
            fast_trials: 0,
            harmonic_trials: 0,
            mixed_intervals: 0,
            periodic_fallbacks: 0,
            newton_trials: 0,
            largest_error: 0.0,
            error_branch: None,
            error_quantity: "",
            step_limits: [0; 5],
            trajectory_time: [Duration::ZERO; 3],
            refinement: [0; 5],
            harmonic_plan: "unexamined",
            limiting_components: Default::default(),
            radau_fallbacks: 0,
            phase: "advance",
            last_failure: None,
            profile: PROFILE.get() || progress_log().is_some(),
            assembly: Duration::ZERO,
            factorization: Duration::ZERO,
            substitution: Duration::ZERO,
            factor_updates: [0; 5],
            factorizations: 0,
            cache_hits: 0,
            reduced_factorizations: 0,
            recovery_failures: 0,
            second_rhs_solves: 0,
            winding_error: None,
            largest_matrix: 0,
            largest_factor: 0,
            peak_nonzeros: 0,
        })
    });
    Guard
}

impl Progress {
    fn report(&mut self, force: bool) {
        if !force && self.reported.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.reported = Instant::now();
        let dominant_limiter = self
            .limiting_components
            .iter()
            .max_by_key(|((branch, quantity), count)| (**count, branch.map(|id| id.0), *quantity));
        let line = format!(
            "[em-native-progress] session={:?} sequence={} elapsed_s={:.3} phase={} accepted_time={:.17e} target={:.17e} trial_step={:.17e} min_trial_step={:.17e} work={:?} newton_iterations={} backtracks={} linear_solves={} fast_trials={} newton_trials={} largest_error={:.9e} error_branch={:?} last_failure={:?} physical_seconds={:.9e} assembly_us={} factor_us={} substitution_us={} factorizations={} cache_hits={} max_unknowns={} max_factor_dimension={} max_nonzeros={} harmonic_trials={} mixed_intervals={} periodic_fallbacks={} error_quantity={} adaptive_limited={} max_step_limited={} sample_limited={} source_limited={} window_limited={} full_us={} halves_us={} quarters_us={} dominant_limiter={:?} radau_fallbacks={} localization_probe_us={} localization_validation_us={} localization_probes={} localization_validations={} localization_newton_iterations={} localization_factorizations={} localization_backtracks={} electrical_component_count={} protected_component_count={} largest_component_unknowns={} layout_unknowns={} island_plan={} localization_final_validation_us={} localization_rejected_probes={} harmonic_plan={} refined_trials={} full_step_solves={} half_step_solves={} quarter_step_solves={} refinement_error_retries={} symbolic_rebuilds={} sample_points={} carrier_steps={} envelope_steps={} max_reduced_unknowns={} game_stages={} fixed_block_assembly_us={} fixed_block_hits={} sampling_us={} envelope_validation_us={}",
            self.request.revision.session,
            self.request.revision.sequence,
            self.started.elapsed().as_secs_f64(),
            self.phase,
            self.time,
            self.request.requested_end,
            self.step,
            self.smallest_step,
            self.work,
            self.newton_iterations,
            self.backtracks,
            self.linear_solves,
            self.fast_trials,
            self.newton_trials,
            self.largest_error,
            self.error_branch,
            self.last_failure,
            self.time - self.request.accepted_start,
            self.assembly.as_micros(),
            self.factorization.as_micros(),
            self.substitution.as_micros(),
            self.factorizations,
            self.cache_hits,
            self.largest_matrix,
            self.largest_factor,
            self.peak_nonzeros,
            self.harmonic_trials,
            self.mixed_intervals,
            self.periodic_fallbacks,
            self.error_quantity,
            self.step_limits[0],
            self.step_limits[1],
            self.step_limits[2],
            self.step_limits[3],
            self.step_limits[4],
            self.trajectory_time[0].as_micros(),
            self.trajectory_time[1].as_micros(),
            self.trajectory_time[2].as_micros(),
            dominant_limiter,
            self.radau_fallbacks,
            self.localization[0].as_micros(),
            self.localization[1].as_micros(),
            self.localization_counts[0],
            self.localization_counts[1],
            self.localization_counts[2],
            self.localization_counts[3],
            self.localization_counts[4],
            self.plan.0,
            self.plan.1,
            self.plan.2,
            self.plan.3,
            self.plan.4,
            self.final_validation.as_micros(),
            self.failed_probes,
            self.harmonic_plan,
            self.refinement[0],
            self.refinement[1],
            self.refinement[2],
            self.refinement[3],
            self.refinement[4],
            self.symbolic_rebuilds,
            self.sample_points,
            self.carrier_steps,
            self.envelope_steps,
            self.max_reduced_unknowns,
            self.game_stages,
            self.fixed_assembly.as_micros(),
            self.fixed_cache_hits,
            self.sampling.as_micros(),
            self.envelope_validation.as_micros(),
        );
        let line = format!(
            "{line} newton_element_batches={} rejection_counts={:?} first_rejection={:?} last_rejection={:?} window_maximum={:?}",
            self.newton_element_batches,
            self.limiting_components,
            self.errors.first_rejected,
            self.errors.rejected,
            self.errors.maximum
        );
        if let Some((id, values, _)) = self.winding_error {
            let _ = writeln!(
                std::io::stderr().lock(),
                "[em-winding-error] branch={id:?} coarse_minus_fine_dot_v={} return_v={} differential_v={} common_v={} secondary_a={} primary_wb={} secondary_wb={} stored_j={}",
                values[0],
                values[1],
                values[2],
                values[3],
                values[4],
                values[5],
                values[6],
                values[7]
            );
        }
        // Finish the physical transaction even if the diagnostic output stream closes.
        let _ = writeln!(std::io::stderr().lock(), "{line}");
        if let Some(path) = progress_log()
            && let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

fn update(f: impl FnOnce(&mut Progress)) {
    ACTIVE.with(|slot| {
        if let Some(progress) = slot.borrow_mut().as_mut() {
            f(progress);
            progress.report(false);
        }
    });
}

pub(crate) fn trial(start: f64, end: f64, work: AdvanceWork) {
    super::replay_profile::trial(end - start);
    update(|p| {
        p.time = start;
        p.step = end - start;
        p.smallest_step = p.smallest_step.min(p.step);
        p.work = work;
        p.phase = "trial";
    });
}
pub(super) fn refinement(index: usize) {
    update(|p| p.refinement[index] += 1);
}
pub(super) fn harmonic_plan(reason: &'static str) {
    update(|p| p.harmonic_plan = reason);
}

pub(super) fn island_layout(
    components: usize,
    protected: usize,
    largest: usize,
    unknowns: usize,
    mode: &'static str,
) {
    update(|p| p.plan = (components, protected, largest, unknowns, mode));
}

pub(crate) fn localization_start() -> Option<(Instant, u64, u64, u64)> {
    ACTIVE.with(|slot| {
        slot.borrow().as_ref().map(|p| {
            (
                Instant::now(),
                p.newton_iterations,
                p.factorizations,
                p.backtracks,
            )
        })
    })
}

pub(crate) fn localization_end(
    start: Option<(Instant, u64, u64, u64)>,
    probe: bool,
    committing: bool,
    ready: bool,
    rejected: bool,
) {
    if let Some((time, newton, factors, backtracks)) = start {
        update(|p| {
            let i = usize::from(!probe);
            let elapsed = time.elapsed();
            p.localization[i] += elapsed;
            if committing {
                p.final_validation += elapsed;
            }
            if probe && rejected {
                p.failed_probes += 1;
            }
            p.localization_counts[i] += u64::from(ready);
            p.localization_counts[2] += p.newton_iterations - newton;
            p.localization_counts[3] += p.factorizations - factors;
            p.localization_counts[4] += p.backtracks - backtracks;
        });
    }
}

pub(crate) fn timer() -> Option<Instant> {
    ACTIVE.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|p| p.profile)
            .map(|_| Instant::now())
    })
}

pub(super) fn matrix_size(unknowns: usize, nonzeros: usize) {
    ACTIVE.with(|slot| {
        if let Some(p) = slot.borrow_mut().as_mut() {
            p.largest_matrix = p.largest_matrix.max(unknowns);
            p.peak_nonzeros = p.peak_nonzeros.max(nonzeros);
        }
    });
}

pub(crate) fn sampled(start: Option<Instant>) {
    if let Some(start) = start {
        update(|p| p.sampling += start.elapsed());
    }
}
pub(super) fn envelope_validation(start: Option<Instant>) {
    if let Some(start) = start {
        update(|p| p.envelope_validation += start.elapsed());
    }
}
pub(super) fn fixed_block(start: Option<Instant>, hit: bool) {
    update(|p| {
        if let Some(start) = start {
            p.fixed_assembly += start.elapsed();
        }
        p.fixed_cache_hits += u64::from(hit);
    });
}

pub(super) fn assembled(start: Option<Instant>) {
    if let Some(start) = start {
        update(|p| p.assembly += start.elapsed());
    }
}

pub(super) fn winding_error(id: Id, score: f64, values: impl FnOnce() -> [f64; 8]) {
    update(|p| {
        if p.profile && p.winding_error.is_none_or(|(_, _, old)| score > old) {
            p.winding_error = Some((id, values(), score));
        }
    });
}
pub(super) enum FactorUpdate {
    Accepted,
    RejectedContraction,
    RejectedResidual,
    RejectedLimit,
    RejectedSubstitution,
}

pub(super) fn factor_update(outcome: FactorUpdate) {
    update(|p| p.factor_updates[outcome as usize] += 1);
}

pub(super) fn recovery_failed() {
    update(|p| p.recovery_failures += 1);
}
pub(super) fn game_stage() {
    update(|p| p.game_stages += 1);
}
pub(crate) fn samples(count: usize) {
    update(|p| p.sample_points += count as u64);
}
pub(super) fn envelope_batch() {
    update(|p| p.envelope_batches += 1);
}
pub(super) fn carrier_step(reconstructed: bool) {
    update(|p| {
        if reconstructed {
            p.envelope_steps += 1
        } else {
            p.carrier_steps += 1
        }
    });
}
pub(super) fn symbolic_rebuild() {
    update(|p| p.symbolic_rebuilds += 1);
}
pub(super) fn reduced_dimension(n: usize) {
    update(|p| p.max_reduced_unknowns = p.max_reduced_unknowns.max(n));
}
pub(super) fn stage_cache_hit() {
    update(|p| p.cache_hits += 1);
}
pub(super) fn second_rhs() {
    update(|p| p.second_rhs_solves += 1);
}

pub(super) fn factored(start: Option<Instant>, dimension: usize, reduced: bool) {
    if let Some(start) = start {
        update(|p| {
            p.factorization += start.elapsed();
            p.factorizations += 1;
            p.reduced_factorizations += u64::from(reduced);
            p.largest_factor = p.largest_factor.max(dimension);
        });
    }
}

pub(super) fn substituted(start: Option<Instant>, cached: bool) {
    if let Some(start) = start {
        update(|p| {
            p.substitution += start.elapsed();
            p.cache_hits += u64::from(cached);
        });
    }
}

pub(crate) fn newton_iteration() -> Option<super::replay_profile::Timer> {
    update(|p| {
        p.newton_iterations += 1;
        p.phase = "newton";
    });
    super::replay_profile::newton_iteration();
    super::replay_profile::Timer::start(super::replay_profile::Section::Newton)
}
pub(crate) fn backtrack() {
    update(|p| {
        p.backtracks += 1;
        p.phase = "line-search";
    });
}
pub(crate) fn linear_solve() {
    update(|p| {
        p.linear_solves += 1;
        p.phase = "factorization";
    });
}
pub(crate) fn harmonic_trial() {
    update(|p| p.harmonic_trials += 1);
}
pub(crate) fn mixed_interval() {
    update(|p| p.mixed_intervals += 1);
}
pub(crate) fn periodic_fallback() {
    update(|p| p.periodic_fallbacks += 1);
}
pub(crate) fn fast_trial() {
    update(|p| p.fast_trials += 1);
}
pub(crate) fn newton_trial() {
    update(|p| p.newton_trials += 1);
}
pub(super) fn newton_element_batch() {
    update(|p| p.newton_element_batches += 1);
}
pub(crate) fn accuracy_failure(reason: &str, branches: &[super::dc::DcBranch]) -> String {
    let history = errors();
    let mut message = reason.to_string();
    let first_branch = history.first_rejected.as_ref().and_then(|r| r.0.branch);
    let last_branch = history.rejected.as_ref().and_then(|r| r.0.branch);
    if let Some((first, detail)) = history.first_rejected {
        message.push_str(&format!("; first rejected trial: {first}"));
        if let Some(detail) = detail {
            message.push_str(&format!(" ({detail})"));
        }
    }
    if let Some((last, detail)) = history.rejected {
        message.push_str(&format!("; last rejected trial: {last}"));
        if let Some(detail) = detail {
            message.push_str(&format!(" ({detail})"));
        }
    }
    if let Some(maximum) = history.maximum {
        message.push_str(&format!("; window maximum: {maximum}"));
    }
    for id in [
        first_branch,
        last_branch.filter(|id| Some(*id) != first_branch),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(branch) = branches.iter().find(|b| b.id == id) {
            use crate::model::element::Element;
            // Audio inputs carry sample buffers. Only the model identity belongs in the diagnostic.
            let model = match &branch.element {
                Element::Audio(_) => "Audio".to_owned(),
                Element::Broadcast(_) => "Broadcast".to_owned(),
                Element::RadioTransmitter { .. } => "RadioTransmitter".to_owned(),
                model => format!("{model:?}"),
            };
            message.push_str(&format!(
                "; branch={id:?} model={model} terminals={:?}",
                branch.ports().collect::<Vec<_>>()
            ));
        }
    }
    message
}

pub(crate) fn physical_error(
    method: &'static str,
    start: f64,
    step: f64,
    branch: Option<Id>,
    quantity: &'static str,
    error: f64,
    physical: Option<(f64, f64, f64, f64)>,
) {
    update(|p| {
        let estimate = ErrorEstimate {
            method,
            start,
            step,
            branch,
            quantity,
            score: error,
            physical,
        };
        p.errors.merge(ErrorHistory {
            estimate: Some(estimate),
            maximum: Some(estimate),
            ..Default::default()
        });
        if error > p.largest_error {
            p.largest_error = error;
            p.error_branch = branch;
            p.error_quantity = quantity;
        }
    });
}

/// Only a completed trial can be rejected. A discarded coarse estimate may
/// exceed tolerance even when the finer trajectory passes.
pub(crate) fn rejection(
    method: &'static str,
    start: f64,
    end: f64,
    result: Result<&super::transient::Trial, &super::SolveError>,
) {
    let (score, reason) = match result {
        Ok(t) if t.error <= 1.0 => return,
        Ok(t) => (t.error, None),
        Err(e) => (f64::NAN, Some(e.diagnostic().reason.as_str())),
    };
    rejected_step(method, start, end - start, score, reason);
}

pub(crate) fn rejected_step(
    method: &'static str,
    start: f64,
    step: f64,
    score: f64,
    reason: Option<&str>,
) {
    update(|p| {
        if reason.is_some_and(|message| message.contains("last rejected trial:")) {
            return;
        }
        let e = [p.errors.estimate, p.errors.previous]
            .into_iter()
            .flatten()
            .find(|e| e.score == score && e.start >= start && e.start - start < step)
            .unwrap_or(ErrorEstimate {
                method,
                start,
                step,
                branch: None,
                quantity: if reason.is_some() {
                    "solver failure"
                } else {
                    "trial error"
                },
                score,
                physical: None,
            });
        if p.profile {
            *p.limiting_components
                .entry((e.branch, e.quantity))
                .or_default() += 1;
        }
        let rejection = (e, reason.map(Into::into));
        p.errors
            .first_rejected
            .get_or_insert_with(|| rejection.clone());
        p.errors.rejected = Some(rejection);
    });
}

pub(super) fn radau_fallback() {
    update(|p| p.radau_fallbacks += 1);
}

pub(crate) fn step_limit(index: usize) {
    update(|p| p.step_limits[index] += 1);
}

pub(super) async fn timed_trajectory<T>(
    index: usize,
    future: impl std::future::Future<Output = T>,
) -> T {
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|cx| {
        let started = timer();
        let result = future.as_mut().poll(cx);
        if let Some(start) = started {
            update(|p| p.trajectory_time[index] += start.elapsed());
        }
        result
    })
    .await
}
pub(crate) fn failure(reason: &str) {
    update(|p| p.last_failure = Some(reason.to_owned()));
}
pub(crate) fn complete(time: f64, work: AdvanceWork, diagnostic: &Diagnostic) {
    update(|p| {
        p.time = time;
        p.work = work;
        p.phase = "complete";
        LAST.set(AdvanceProfile {
            harmonic_trials: p.harmonic_trials,
            sampling_us: p.sampling.as_micros(),
            envelope_validation_us: p.envelope_validation.as_micros(),
            fixed_assembly_us: p.fixed_assembly.as_micros(),
            fixed_cache_hits: p.fixed_cache_hits,
            game_stages: p.game_stages,
            symbolic_rebuilds: p.symbolic_rebuilds,
            sample_points: p.sample_points,
            carrier_steps: p.carrier_steps,
            envelope_steps: p.envelope_steps,
            envelope_batches: p.envelope_batches,
            max_reduced_unknowns: p.max_reduced_unknowns,
            radau_fallbacks: p.radau_fallbacks,
            newton_iterations: p.newton_iterations,
            backtracks: p.backtracks,
            linear_solves: p.linear_solves,
            reduced_factorizations: p.reduced_factorizations,
            recovery_failures: p.recovery_failures,
            factor_update_attempts: p.factor_updates.iter().sum(),
            factor_update_accepted: p.factor_updates[0],
            factor_update_rejected_contraction: p.factor_updates[1],
            factor_update_rejected_residual: p.factor_updates[2],
            factor_update_rejected_limit: p.factor_updates[3],
            factor_update_rejected_substitution: p.factor_updates[4],
            second_rhs_solves: p.second_rhs_solves,
            factor_hits: p.cache_hits,
            factorizations: p.factorizations,
            factor_us: p.factorization.as_micros(),
            assembly_us: p.assembly.as_micros(),
            substitution_us: p.substitution.as_micros(),
            max_unknowns: p.largest_matrix,
            max_nonzeros: p.peak_nonzeros,
            localization_probe_us: p.localization[0].as_micros(),
            localization_validation_us: p.localization[1].as_micros(),
            localization_newton_iterations: p.localization_counts[2],
            localization_factorizations: p.localization_counts[3],
        });
        if progress_log().is_some() || p.started.elapsed() >= Duration::from_secs(1) {
            p.report(true);
            let _ = writeln!(
                std::io::stderr().lock(),
                "[em-native-progress] result={diagnostic:?}"
            );
        }
    });
}
impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

// Initialization fill counts include all Newton solves used to obtain the first operating point.
thread_local! {
    static INIT_FILL: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

pub(crate) struct InitializationProfile {
    previous: Option<usize>,
}

impl InitializationProfile {
    pub(crate) fn begin() -> Option<Self> {
        std::env::var_os("EM_NATIVE_PROFILE_INIT")?;
        Some(Self {
            previous: INIT_FILL.replace(Some(0)),
        })
    }

    pub(crate) fn timer() -> Option<Instant> {
        INIT_FILL.get().map(|_| Instant::now())
    }

    pub(crate) fn fill(entries: usize) {
        if let Some(count) = INIT_FILL.get() {
            INIT_FILL.set(Some(count + entries));
        }
    }

    pub(crate) fn report_point(&self, started: Instant, branches: usize) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "[em-native-init] branches={branches} operating_point_us={} numeric_fill_insertions={}",
            started.elapsed().as_micros(),
            INIT_FILL.get().unwrap_or_default()
        );
    }

    pub(crate) fn report_layout(started: Instant, ordering: Instant, size: usize) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "[em-native-init] unknowns={size} layout_us={} symbolic_us={}",
            ordering.duration_since(started).as_micros(),
            ordering.elapsed().as_micros()
        );
    }
}

impl Drop for InitializationProfile {
    fn drop(&mut self) {
        INIT_FILL.set(self.previous);
    }
}

pub(super) fn request() -> Option<(Advance, bool)> {
    ACTIVE.with(|slot| slot.borrow().as_ref().map(|p| (p.request, p.profile)))
}

pub(super) fn on_worker<T>(
    request: Option<(Advance, bool)>,
    work: impl FnOnce() -> T,
) -> (T, Option<Progress>) {
    let run = || {
        let _guard = request.map(|(advance, _)| begin(advance));
        (work(), ACTIVE.with(|slot| slot.take()))
    };
    if request.is_some_and(|(_, profile)| profile) {
        profile_advance(run)
    } else {
        run()
    }
}

pub(super) fn merge_worker(worker: Option<Progress>) {
    if let Some(w) = worker {
        update(|p| {
            p.errors.merge(w.errors);
            for (key, count) in w.limiting_components {
                *p.limiting_components.entry(key).or_default() += count;
            }
            p.harmonic_trials += w.harmonic_trials;
            if w.largest_error > p.largest_error {
                p.largest_error = w.largest_error;
                p.error_quantity = w.error_quantity;
                p.error_branch = w.error_branch;
            }
            p.game_stages += w.game_stages;
            p.symbolic_rebuilds += w.symbolic_rebuilds;
            for (total, worker) in p.factor_updates.iter_mut().zip(w.factor_updates) {
                *total += worker;
            }
            p.sampling += w.sampling;
            p.envelope_validation += w.envelope_validation;
            p.fixed_assembly += w.fixed_assembly;
            p.fixed_cache_hits += w.fixed_cache_hits;
            p.sample_points += w.sample_points;
            p.carrier_steps += w.carrier_steps;
            p.envelope_steps += w.envelope_steps;
            p.envelope_batches += w.envelope_batches;
            p.max_reduced_unknowns = p.max_reduced_unknowns.max(w.max_reduced_unknowns);
            p.radau_fallbacks += w.radau_fallbacks;
            p.newton_iterations += w.newton_iterations;
            p.newton_trials += w.newton_trials;
            p.newton_element_batches += w.newton_element_batches;
            p.fast_trials += w.fast_trials;
            p.backtracks += w.backtracks;
            p.linear_solves += w.linear_solves;
            p.factorizations += w.factorizations;
            p.cache_hits += w.cache_hits;
            p.reduced_factorizations += w.reduced_factorizations;
            p.recovery_failures += w.recovery_failures;
            p.second_rhs_solves += w.second_rhs_solves;
            p.trajectory_time[0] += w.trajectory_time[0];
            for (total, count) in p.refinement.iter_mut().zip(w.refinement) {
                *total += count;
            }
            p.assembly += w.assembly;
            p.factorization += w.factorization;
            p.substitution += w.substitution;
            p.largest_matrix = p.largest_matrix.max(w.largest_matrix);
            p.largest_factor = p.largest_factor.max(w.largest_factor);
            p.peak_nonzeros = p.peak_nonzeros.max(w.peak_nonzeros);
        });
    }
}
