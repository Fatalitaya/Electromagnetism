//! DC, transient and frequency-domain algorithms share device equations and sparse assembly.

pub mod ac;
pub mod dc;
pub mod experiment;
pub mod linear;
pub mod newton;
pub(crate) mod progress;
pub mod replay_profile;
pub mod sparse;
pub mod transient;
pub use progress::{AdvanceProfile, last_advance_profile, profile_advance, profile_trial_limits};

pub(crate) mod cooperative;
pub use cooperative::with_helper;

use em_protocol::contract::Diagnostic;

/// Reuse a normal reciprocal, preserving direct division at extreme scales.
#[derive(Clone, Copy)]
enum Divisor {
    Reciprocal(f64),
    Direct(f64),
}

impl Divisor {
    fn new(value: f64) -> Self {
        let reciprocal = value.recip();
        if reciprocal.is_normal() {
            Self::Reciprocal(reciprocal)
        } else {
            Self::Direct(value)
        }
    }

    fn divide(self, numerator: f64) -> f64 {
        match self {
            Self::Reciprocal(inverse) => numerator * inverse,
            Self::Direct(value) => numerator / value,
        }
    }
}

#[derive(Debug)]
pub(crate) enum SolveError {
    Numerical(Diagnostic),
    RadauNewton(Diagnostic),
    Subdivide(Diagnostic),
    Permanent(Diagnostic),
}

impl SolveError {
    fn radau_newton(self) -> Self {
        match self {
            Self::Numerical(diagnostic) => Self::RadauNewton(diagnostic),
            other => other,
        }
    }

    pub(crate) fn retryable(&self) -> bool {
        matches!(
            self,
            Self::RadauNewton(_) | Self::Numerical(_) | Self::Subdivide(_)
        )
    }

    pub(crate) fn diagnostic(&self) -> &Diagnostic {
        match self {
            Self::RadauNewton(diagnostic)
            | Self::Numerical(diagnostic)
            | Self::Subdivide(diagnostic)
            | Self::Permanent(diagnostic) => diagnostic,
        }
    }
}

impl From<Diagnostic> for SolveError {
    fn from(diagnostic: Diagnostic) -> Self {
        Self::Numerical(diagnostic)
    }
}

impl From<SolveError> for Diagnostic {
    fn from(error: SolveError) -> Self {
        match error {
            SolveError::RadauNewton(diagnostic)
            | SolveError::Numerical(diagnostic)
            | SolveError::Subdivide(diagnostic)
            | SolveError::Permanent(diagnostic) => diagnostic,
        }
    }
}

pub(crate) fn permanent(reason: &str) -> SolveError {
    SolveError::Permanent(crate::model::element::rejected(reason))
}

pub(crate) mod coefficients;
pub use coefficients::{CacheStats, cache_stats};
