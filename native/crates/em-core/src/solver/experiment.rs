//! Process-wide selection for standalone replay. Game sessions use the default.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Default)]
pub(crate) struct Options {
    pub newton: u8,
    pub electrical: u8,
    pub workspace: bool,
    pub slots: bool,
    pub mixed: bool,
    pub magnetic: bool,
    pub game_windows: bool,
    pub predictors: bool,
    pub wired_envelope: bool,
    pub diagnostics: bool,
}

static OPTIONS: OnceLock<Options> = OnceLock::new();

pub(crate) fn options() -> &'static Options {
    // The JNI library can opt into the same counters without enabling
    // standalone solver experiments or changing any numerical settings.
    OPTIONS.get_or_init(|| Options {
        diagnostics: std::env::var("EM_SOLVER_DIAGNOSTICS").as_deref() == Ok("1"),
        ..Options::default()
    })
}

/// Set the standalone replay policy once, before launching any helper threads.
/// B/C change the threshold for switching to the original equations, never
/// the final nonlinear acceptance test. D/E scale only electrical estimates.
pub fn configure(group: &str, diagnostics: bool) {
    let mut config = Options {
        newton: 1,
        electrical: 1,
        diagnostics,
        ..Options::default()
    };
    match group {
        "A" => {}
        "B" => config.newton = 10,
        "C" => config.newton = 100,
        "D" => config.electrical = 10,
        "E" => config.electrical = 100,
        "F" => config.workspace = true,
        "G" => config.slots = true,
        "H" => config.mixed = true,
        "I" | "J" | "K" => {
            config.workspace = true;
            config.slots = true;
            if group != "K" {
                config.newton = 10;
                config.electrical = 10;
            }
            config.mixed = group == "J";
        }
        "L" => config.magnetic = true,
        "M" => config.game_windows = true,
        "N" => config.predictors = true,
        "O" => {
            config.game_windows = true;
            config.predictors = true;
            config.magnetic = true;
        }
        "P" => {
            config.wired_envelope = true;
            config.predictors = true;
        }
        _ => panic!("expected solver experiment A through P"),
    }
    assert!(OPTIONS.set(config).is_ok(), "configure before replay");
}

pub(crate) static REUSED: AtomicU64 = AtomicU64::new(0);
pub(crate) static STAMPS: AtomicU64 = AtomicU64::new(0);
pub(crate) static DIRECT: AtomicU64 = AtomicU64::new(0);
pub(crate) static RELAXED: AtomicU64 = AtomicU64::new(0);
pub(crate) static GUARDED: AtomicU64 = AtomicU64::new(0);
pub(crate) static MIXED: AtomicU64 = AtomicU64::new(0);
pub(crate) static CONDITION: AtomicU64 = AtomicU64::new(0);
pub(crate) static STALLED: AtomicU64 = AtomicU64::new(0);
pub(crate) static CORRECTIONS: AtomicU64 = AtomicU64::new(0);
pub(crate) static FACTOR_NS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn count(counter: &AtomicU64) {
    if options().diagnostics {
        counter.fetch_add(1, Relaxed);
    }
}

pub(crate) static RF_HITS: AtomicU64 = AtomicU64::new(0);
pub(crate) static RF_RETRIES: AtomicU64 = AtomicU64::new(0);
pub(crate) static DRIVEN: AtomicU64 = AtomicU64::new(0);
pub(crate) static DRIVE_RETRY: AtomicU64 = AtomicU64::new(0);
pub(crate) static ACTIVE_PORTS: AtomicU64 = AtomicU64::new(0);
pub(crate) static PORT_RETRY: AtomicU64 = AtomicU64::new(0);
pub(crate) static FULL_RETRY: AtomicU64 = AtomicU64::new(0);

pub(crate) static CYCLE_HITS: AtomicU64 = AtomicU64::new(0);
pub(crate) static CYCLE_MISSES: AtomicU64 = AtomicU64::new(0);
pub(crate) static CYCLE_RETRIES: AtomicU64 = AtomicU64::new(0);

pub fn report() {
    eprintln!(
        "cycle_hits={} cycle_misses={} cycle_retries={}",
        CYCLE_HITS.load(Relaxed),
        CYCLE_MISSES.load(Relaxed),
        CYCLE_RETRIES.load(Relaxed)
    );
    eprintln!(
        "active_port_hits={} port_retries={} full_retries={}",
        ACTIVE_PORTS.load(Relaxed),
        PORT_RETRY.load(Relaxed),
        FULL_RETRY.load(Relaxed)
    );
    eprintln!(
        "driven_choke_hits={} driven_choke_retries={}",
        DRIVEN.load(Relaxed),
        DRIVE_RETRY.load(Relaxed)
    );
    eprintln!(
        "envelope_reconstructed={} envelope_validation_retries={}",
        RF_HITS.load(Relaxed),
        RF_RETRIES.load(Relaxed)
    );
    super::transient::envelope::report();
    eprintln!(
        "workspace_hits={} slot_assemblies={} early_direct={} relaxed={} guarded={} mixed_ok={} mixed_condition={} mixed_stalled={} corrections={} mixed_factor_ns={}",
        REUSED.load(Relaxed),
        STAMPS.load(Relaxed),
        DIRECT.load(Relaxed),
        RELAXED.load(Relaxed),
        GUARDED.load(Relaxed),
        MIXED.load(Relaxed),
        CONDITION.load(Relaxed),
        STALLED.load(Relaxed),
        CORRECTIONS.load(Relaxed),
        FACTOR_NS.load(Relaxed)
    );
}
