//! TR-BDF2 for fixed, DC-driven RC or RL networks. Both implicit stages
//! have the same G + 2 Q/(gamma h) matrix.
use super::*;

const GAMMA: f64 = 2.0 - std::f64::consts::SQRT_2;

pub(super) struct Factors {
    static_terms: Vec<(usize, usize, f64)>,
    storage_terms: Vec<(usize, usize, f64)>,
    differential: Vec<bool>,
    sources: Vec<(usize, usize)>,
    windows: Mutex<Vec<(u64, Arc<PreparedMatrix>)>>,
}

pub(in super::super) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("EM_TR_BDF2").as_deref() == Ok("1"))
}

impl Factors {
    pub(super) fn compile(c: &TransientCircuit) -> Option<Self> {
        if !enabled() || c.layout.size > 128 {
            return None;
        }
        let mut capacitive = false;
        let mut inductive = false;
        for branch in c.branches.iter() {
            match branch.element {
                Element::Resistor { .. } | Element::DcVoltageSource { .. } => {}
                Element::Capacitor { .. } => capacitive = true,
                Element::Inductor { .. } => inductive = true,
                _ => return None,
            }
        }
        if capacitive == inductive {
            return None;
        }
        let mut plan = Self {
            static_terms: Vec::new(),
            storage_terms: Vec::new(),
            sources: Vec::new(),
            differential: vec![false; c.layout.size],
            windows: Mutex::default(),
        };
        for (i, branch) in c.branches.iter().enumerate() {
            let evaluation = branch.element.evaluate(&[0.0; 3], 0.0).ok()?;
            for (row, col, g, q) in descriptor_entries(&c.layout, i, &evaluation) {
                if g != 0.0 {
                    plan.static_terms.push((row, col, g));
                }
                if q != 0.0 {
                    plan.storage_terms.push((row, col, q));
                    plan.differential[row] = true;
                }
            }
            if matches!(branch.element, Element::DcVoltageSource { .. }) {
                plan.sources.push((c.layout.mappings[i][2]?, i));
            }
        }
        Some(plan)
    }
}

impl Plan {
    pub(in super::super) async fn relaxation_trial(
        &self,
        c: &TransientCircuit,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Option<Trial>, SolveError> {
        let Some(cache) = &self.tr_bdf2 else {
            return Ok(None);
        };
        let start = c.accepted.time_seconds;
        let h = end - start;
        let scale = 2.0 / (GAMMA * h);
        if !scale.is_finite() || !(start < start + h / 3.0 && start + h / 3.0 < end) {
            return Ok(None);
        }
        let mut initial = vec![0.0; c.layout.size];
        for (map, point) in c
            .layout
            .mappings
            .iter()
            .zip(&c.accepted.operating_point.branches)
        {
            for (&row, &value) in map.iter().zip(&point.local_values) {
                if let Some(row) = row {
                    initial[row] = value;
                }
            }
        }
        let mut drive = vec![0.0; c.layout.size];
        for &(row, i) in &cache.sources {
            let Element::DcVoltageSource { volts } = c.branches[i].element else {
                return Ok(None);
            };
            drive[row] += volts;
        }
        for &(row, col, g) in &cache.static_terms {
            drive[row] -= g * initial[col];
        }
        // A topology edit can leave the old terminal readings inconsistent with
        // the new algebraic constraints. The ordinary restart owns that case.
        if drive
            .iter()
            .zip(&cache.differential)
            .any(|(&r, &dynamic)| !dynamic && r.abs() > 1e-12)
        {
            return Ok(None);
        }
        let key = h.to_bits();
        let hit = cache
            .windows
            .lock()
            .unwrap()
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, matrix)| matrix.clone());
        let symbolic = &c.layout.symbolic;
        let factors = if let Some(matrix) = hit {
            matrix
        } else {
            let mut matrix = Matrix::new(c.layout.size)?;
            for &(row, col, g) in &cache.static_terms {
                matrix.add_solver(row, col, g)?;
            }
            for &(row, col, q) in &cache.storage_terms {
                matrix.add_solver(row, col, scale * q)?;
            }
            let matrix = Arc::new(PreparedMatrix::new(matrix, symbolic).await?);
            let mut windows = cache.windows.lock().unwrap();
            if let Some((_, published)) = windows.iter().find(|(k, _)| *k == key) {
                published.clone()
            } else {
                if windows.len() == 4 {
                    windows.remove(0);
                }
                windows.push((key, matrix.clone()));
                matrix
            }
        };
        let rhs: Vec<_> = drive
            .iter()
            .zip(&cache.differential)
            .map(|(&r, &dynamic)| if dynamic { 2.0 * r } else { r })
            .collect();
        let first = factors.solve(&rhs, symbolic).await?;
        for &(row, col, q) in &cache.storage_terms {
            drive[row] += q * first[col] / (GAMMA * (1.0 - GAMMA) * h);
        }
        let last = factors.solve(&drive, symbolic).await?;
        // Integrate the quadratic through the three storage rates. Its
        // difference from the BDF endpoint estimates the local defect without
        // another trajectory or another factorization.
        let mid_rate_weight = 1.0 / (6.0 * GAMMA * (1.0 - GAMMA));
        let end_rate_weight = (1.0 / 3.0 - GAMMA / 2.0) / (1.0 - GAMMA);
        let mut storage_error = 0.0_f64;
        for (i, branch) in c.branches.iter().enumerate() {
            let point = &c.accepted.operating_point.branches[i];
            let map = &c.layout.mappings[i];
            let voltage =
                |dx: &[f64]| map[0].map_or(0.0, |r| dx[r]) - map[1].map_or(0.0, |r| dx[r]);
            let current = |dx: &[f64]| map[2].map_or(0.0, |r| dx[r]);
            let (old, change, rate, mid_delta, end_delta, floor) = match branch.element {
                Element::Capacitor { farads } => (
                    farads * point.voltage,
                    farads * voltage(&last),
                    point.current,
                    current(&first),
                    current(&last),
                    accuracy.charge,
                ),
                Element::Inductor { henries } => (
                    henries * point.current,
                    henries * current(&last),
                    point.voltage,
                    voltage(&first),
                    voltage(&last),
                    accuracy.flux,
                ),
                _ => continue,
            };
            let integral = h * (rate + mid_rate_weight * mid_delta + end_rate_weight * end_delta);
            let ratio = (integral - change).abs()
                / (floor + accuracy.relative * old.abs().max((old + change).abs()));
            if !ratio.is_finite() {
                return Ok(None);
            }
            storage_error = storage_error.max(ratio);
        }
        // The existing observation code integrates the quadratic through 0,
        // 1/3 and 1. Evaluate the TR-BDF2 interpolant at that interior point.
        // Affine DC port equations hold throughout this interpolation.
        let t = 1.0 / 3.0;
        let mid_weight = t * (1.0 - t) / (GAMMA * (1.0 - GAMMA));
        let end_weight = t * (t - GAMMA) / (1.0 - GAMMA);
        let mut mid = initial.clone();
        for i in 0..initial.len() {
            mid[i] += mid_weight * first[i] + end_weight * last[i];
            initial[i] += last[i];
        }
        let points = [
            dc::point(&c.branches, start + t * h, &c.layout, &mid).await?,
            dc::point(&c.branches, end, &c.layout, &initial).await?,
        ];
        let phases = std::array::from_fn(|_| c.accepted.source_phases.clone());
        let mut trial = c
            .finish_game_stage(end, accuracy, points, phases, false, Collocation::Radau)
            .await?;
        if storage_error > trial.error {
            trial.error = storage_error;
            if storage_error > 1.0 {
                trial.retry_boundary = Some(super::super::game::RetryBoundary::CollocationError);
            }
        }
        Ok(Some(trial))
    }
}
