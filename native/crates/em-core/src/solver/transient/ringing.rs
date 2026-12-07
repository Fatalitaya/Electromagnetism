//! Standalone loaded-bridge replay diagnostic.
use super::*;
use crate::solver::{SolveError, cooperative::checkpoint, progress, sparse::Matrix};
use std::{
    io::{BufWriter, Write},
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary {
    Meters,
    SecondaryLocal,
}

struct Run {
    boundary: Boundary,
    ports: bool,
    start: f64,
    cycles: usize,
    stats: [Mutex<Stats>; 2],
    trace: Option<Mutex<BufWriter<std::fs::File>>>,
}

static RUN: OnceLock<Run> = OnceLock::new();

pub fn configure(
    start: f64,
    cycles: usize,
    boundary: Boundary,
    ports: bool,
    trace: Option<PathBuf>,
) {
    assert!(matches!(cycles, 0 | 1 | 2 | 4 | 8));
    let trace = trace.map(|p| Mutex::new(BufWriter::new(std::fs::File::create_new(p).unwrap())));
    assert!(
        RUN.set(Run {
            start,
            cycles,
            boundary,
            ports,
            trace,
            stats: Default::default()
        })
        .is_ok()
    );
}

fn region(seconds: f64) -> Option<usize> {
    if (0.028..0.031).contains(&seconds) {
        Some(0)
    } else if (0.032..0.035).contains(&seconds) {
        Some(1)
    } else {
        None
    }
}

pub(crate) fn accepted(c: &TransientCircuit) {
    let Some(run) = RUN.get() else { return };
    let Some(trace) = &run.trace else { return };
    let state = c.accepted();
    let offset = state.time_seconds - run.start;
    if region(offset).is_none() {
        return;
    }
    let mut out = trace.lock().unwrap();
    if run.ports {
        c.write_interface(&mut *out, offset, run.boundary);
        return;
    }
    writeln!(
        out,
        "offset_s={offset:?} phases={:?} energy={:?}",
        state.source_phases, state.energy
    )
    .unwrap();
    for (i, ((b, p), m)) in c
        .branches
        .iter()
        .zip(&state.operating_point.branches)
        .zip(&state.measurements.branches)
        .enumerate()
    {
        let flux = match b.element {
            Element::Windings(model) => Some(model.fluxes(p.local_values[2], p.local_values[4])),
            _ => None,
        };
        writeln!(
            out,
            "{:?} {:?} {:?} {:?} flux_Wb={flux:?} {:?}",
            b.id, b.element, c.layout.mappings[i], p, m
        )
        .unwrap();
    }
}

pub fn report() {
    let run = RUN.get().unwrap();
    if let Some(trace) = &run.trace {
        trace.lock().unwrap().flush().unwrap();
    }
    for (i, stats) in run.stats.iter().enumerate() {
        eprintln!(
            "boundary={:?} cycles={} interval_ms={} {:?}",
            run.boundary,
            run.cycles,
            ["28-31", "32-35"][i],
            stats.lock().unwrap()
        );
    }
}

#[derive(Default, Debug)]
struct Stats {
    macros: u64,
    accepted: u64,
    rounds: u64,
    outer_solves: u64,
    local_steps: u64,
    discarded_us: u128,
    fallback_us: u128,
    network_solves: u64,
    final_round_peak: f64,
    worst_ratio: f64,
    worst_equation: String,
    failures: std::collections::BTreeMap<String, u64>,
}

pub(crate) fn macro_end(t: f64, bound: f64) -> Option<f64> {
    let run = RUN.get()?;
    let i = region(t - run.start)?;
    let end = t + run.cycles as f64 / 130570.0;
    (run.cycles != 0 && end <= bound.min(run.start + [0.031, 0.035][i])).then_some(end)
}

pub(crate) fn network_solve(t: f64) {
    if let Some(run) = RUN.get()
        && let Some(i) = region(t - run.start)
    {
        run.stats[i].lock().unwrap().network_solves += 1;
    }
}

pub(crate) fn fallback_time(t: f64, elapsed: std::time::Duration) {
    if let Some(run) = RUN.get()
        && let Some(i) = region(t - run.start)
    {
        run.stats[i].lock().unwrap().fallback_us += elapsed.as_micros();
    }
}

impl TransientCircuit {
    fn ringing_rows(&self, boundary: Boundary) -> (Vec<usize>, Vec<usize>) {
        // Keep bridge wiring, junction capacitances, generator inductors and
        // transformer fluxes local. The three shaft sources, instruments and
        // their return network supply the boundary voltages. Passive wiring
        // between two exterior nodes belongs to the exterior.
        // Walk the physical bridge leads from junction terminals. Stop at
        // instruments and windings: their reference pins can share a return
        // with the primary side and must not extend this reachability search.
        let mut bridge_pins = std::collections::HashSet::new();
        if boundary == Boundary::SecondaryLocal {
            for b in self
                .branches
                .iter()
                .filter(|b| matches!(b.element, Element::Rectifier(_)))
            {
                bridge_pins.extend([b.positive, b.negative]);
            }
            loop {
                let before = bridge_pins.len();
                for b in self
                    .branches
                    .iter()
                    .filter(|b| matches!(b.element, Element::ThermalResistor(_)))
                {
                    if bridge_pins.contains(&b.positive) || bridge_pins.contains(&b.negative) {
                        bridge_pins.extend([b.positive, b.negative]);
                    }
                }
                if bridge_pins.len() == before {
                    break;
                }
            }
        }
        let mut outer = vec![false; self.layout.size];
        for (i, b) in self.branches.iter().enumerate() {
            let external_meter = matches!(b.element, Element::Meter { .. })
                && !b.additional_ports.iter().any(|p| bridge_pins.contains(p));
            if matches!(b.element, Element::AcShaft { .. }) || external_meter {
                for &r in self.layout.mappings[i].iter().flatten() {
                    outer[r] = true;
                }
            }
        }
        for (i, b) in self.branches.iter().enumerate() {
            if matches!(
                b.element,
                Element::Resistor { .. } | Element::ThermalResistor(_)
            ) && self.layout.mappings[i][..2]
                .iter()
                .flatten()
                .all(|&r| outer[r])
            {
                for &r in self.layout.mappings[i][2..].iter().flatten() {
                    outer[r] = true;
                }
            }
        }
        (0..outer.len()).partition(|&r| !outer[r])
    }

    // Offline screen on the accepted, full-coordinate bridge trajectory. For
    // each cut node keep both signed KCL contributions, including the meter's
    // third terminal and the transformer return. The screen substitutes only
    // the exterior waveform, preserving the measured interior current.
    fn write_interface(&self, out: &mut impl Write, offset: f64, boundary: Boundary) {
        let (local, exterior) = self.ringing_rows(boundary);
        let mut current = vec![[0.0; 2]; self.layout.node_count];
        let mut touched = vec![[false; 2]; self.layout.node_count];
        let state = self.accepted();
        for ((b, p), map) in self
            .branches
            .iter()
            .zip(&state.operating_point.branches)
            .zip(&self.layout.mappings)
        {
            let side = usize::from(
                exterior
                    .binary_search(&map[2].expect("bridge branch current"))
                    .is_ok(),
            );
            let stamp =
                evaluate_at_phase(b, &p.local_values, state.time_seconds, &state.source_phases)
                    .expect("accepted bridge stamp");
            for (k, &r) in map.iter().enumerate() {
                if let Some(r) = r
                    && r < current.len()
                {
                    current[r][side] += stamp.residual[k];
                    touched[r][side] = true;
                }
            }
        }
        let x = self.ringing_values(&state.operating_point);
        for (row, sides) in touched.into_iter().enumerate() {
            if sides == [true, true] {
                writeln!(
                    out,
                    "{offset},{row},{},{},{},{},{}",
                    x[row],
                    current[row][0],
                    current[row][1],
                    local.len(),
                    exterior.len()
                )
                .unwrap();
            }
        }
    }

    fn ringing_values(&self, p: &dc::DcOperatingPoint) -> Vec<f64> {
        let mut x = vec![0.0; self.layout.size];
        for (map, point) in self.layout.mappings.iter().zip(&p.branches) {
            for (&row, &value) in map.iter().zip(&point.local_values) {
                if let Some(r) = row {
                    x[r] = value;
                }
            }
        }
        x
    }

    pub(crate) async fn ringing_macro(
        self,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Trial, SolveError> {
        let run = RUN.get().unwrap();
        let stats = &run.stats[region(self.accepted.time_seconds - run.start).unwrap()];
        let clock = std::time::Instant::now();
        stats.lock().unwrap().macros += 1;
        let result = self.ringing_rounds(end, accuracy, run.cycles, stats).await;
        let mut s = stats.lock().unwrap();
        match &result {
            Ok(_) => s.accepted += 1,
            Err(e) => {
                s.discarded_us += clock.elapsed().as_micros();
                *s.failures.entry(e.diagnostic().reason.clone()).or_default() += 1;
            }
        }
        result
    }

    async fn ringing_rounds(
        &self,
        end: f64,
        accuracy: Accuracy,
        cycles: usize,
        stats: &Mutex<Stats>,
    ) -> Result<Trial, SolveError> {
        let start = self.accepted.time_seconds;
        let h = end - start;
        let (local_rows, outer_rows) = self.ringing_rows(RUN.get().unwrap().boundary);
        let left = self.ringing_values(&self.accepted.operating_point);
        let times = [start + h / 3.0, end];
        let phases = [
            self.phases_after(&self.accepted, h / 3.0).await?,
            self.phases_after(&self.accepted, h).await?,
        ];
        // First predict both interface voltages and currents with one coupled
        // macro solve. Later sweeps drive the exterior with the local response.
        stats.lock().unwrap().outer_solves += 1;
        let predictor = self
            .full_radau_stages(&self.accepted, h, times, &phases)
            .await?;
        let mut wave = predictor.each_ref().map(|p| self.ringing_values(p));
        let peak = Mutex::new((0.0, 0));
        let count = 12 * cycles;
        for round in 0..3 {
            stats.lock().unwrap().rounds += 1;
            let mut local = self.trial_seed(None);
            let mut feedback = wave.clone();
            let mut valid = true;
            let mut worst = 0.0_f64;
            for k in 1..=count {
                let old = local.accepted.time_seconds;
                let right = if k == count {
                    end
                } else {
                    start + h * (k as f64 / count as f64)
                };
                let step = right - old;
                let t = [old + step / 3.0, right];
                let forcing = t.map(|time| {
                    let q = (time - start) / h;
                    let mid = 4.5 * q * (1.0 - q);
                    let last = q * (3.0 * q - 1.0) * 0.5;
                    (0..left.len())
                        .map(|r| {
                            left[r] + mid * (wave[0][r] - left[r]) + last * (wave[1][r] - left[r])
                        })
                        .collect()
                });
                let phase = [
                    local.phases_after(&local.accepted, step / 3.0).await?,
                    local.phases_after(&local.accepted, step).await?,
                ];
                stats.lock().unwrap().local_steps += 1;
                let points = local
                    .radau_stages(
                        &local.accepted,
                        step,
                        t,
                        &phase,
                        radau::StageAssembly::Partition(Partition::Local {
                            rows: &local_rows,
                            boundary: &forcing,
                            peak: &peak,
                        }),
                    )
                    .await?;
                let x = points.each_ref().map(|p| self.ringing_values(p));
                let (ratio, row) = *peak.lock().unwrap();
                if ratio > 1.0 {
                    valid = false;
                    let mut s = stats.lock().unwrap();
                    if round == 2 {
                        s.final_round_peak = s.final_round_peak.max(ratio);
                    }
                    if ratio > s.worst_ratio {
                        s.worst_ratio = ratio;
                        let r = row % left.len();
                        s.worst_equation = format!(
                            "row={r} branches={:?}",
                            self.branches
                                .iter()
                                .zip(&self.layout.mappings)
                                .filter_map(|(b, m)| Some((
                                    b.id.0,
                                    m.iter().position(|&x| x == Some(r))?
                                )))
                                .collect::<Vec<_>>()
                        );
                    }
                    if round == 2 {
                        return Err(rejected("Full stage residual exceeded").into());
                    }
                }
                if points.iter().any(|p| {
                    p.branches
                        .iter()
                        .enumerate()
                        .any(|(i, b)| self.protection_triggered(i, b))
                }) {
                    return Err(rejected("Protection boundary in local trajectory").into());
                }
                if k == count / 3 {
                    feedback[0] = x[1].clone();
                }
                if k == count {
                    feedback[1] = x[1].clone();
                }
                let trial = local
                    .trial_seed(None)
                    .finish_game_stage(right, accuracy, points, phase, true, Collocation::Radau)
                    .await?;
                if !trial.error.is_finite() {
                    return Err(rejected("Non-finite local error").into());
                }
                worst = worst.max(trial.error);
                let mut next = trial.end;
                next.measurements
                    .prepend_window(&local.accepted.measurements)?;
                next.sampler.commit_samples(&mut local.accepted.sampler);
                local.accepted = next;
            }
            if valid {
                if worst <= 1.0 {
                    return Ok(Trial::single(local.accepted, worst));
                }
                return Err(rejected("Local trajectory integration error exceeded").into());
            }
            if round < 2 {
                stats.lock().unwrap().outer_solves += 1;
                network_solve(start);
                let outer = self
                    .radau_stages(
                        &self.accepted,
                        h,
                        times,
                        &phases,
                        radau::StageAssembly::Partition(Partition::Exterior {
                            rows: &outer_rows,
                            boundary: &feedback,
                        }),
                    )
                    .await?;
                wave = outer.each_ref().map(|p| self.ringing_values(p));
            }
        }
        Err(rejected("Port correction limit reached").into())
    }
}

#[derive(Clone, Copy)]
pub(super) enum Partition<'a> {
    Local {
        rows: &'a [usize],
        boundary: &'a [Vec<f64>; 2],
        peak: &'a Mutex<(f64, usize)>,
    },
    Exterior {
        rows: &'a [usize],
        boundary: &'a [Vec<f64>; 2],
    },
}

impl Partition<'_> {
    pub(super) async fn solve(
        self,
        c: &TransientCircuit,
        anchor: Vec<f64>,
        cutsets: &[crate::solver::newton::InitialVoltageRow],
        mut stamp: impl FnMut(
            &[f64],
            &[f64],
            &mut Matrix,
            &mut [f64],
            &mut [f64],
        ) -> Result<(), SolveError>,
    ) -> Result<Vec<f64>, SolveError> {
        let n = c.layout.size;
        let (rows, boundary) = match self {
            Self::Local { rows, boundary, .. } | Self::Exterior { rows, boundary } => {
                (rows, boundary)
            }
        };
        let owned: Vec<_> = [0, n]
            .into_iter()
            .flat_map(|offset| rows.iter().map(move |r| offset + r))
            .collect();
        let mut x: Vec<_> = boundary.iter().flatten().copied().collect();
        if matches!(self, Self::Local { .. }) {
            for &r in &owned {
                x[r] = anchor[r];
            }
        }
        let mut delta: Vec<_> = x.iter().zip(&anchor).map(|(a, b)| a - b).collect();
        for _ in 0..12 {
            checkpoint().await;
            let mut jac = Matrix::new(2 * n)?;
            let mut residual = vec![0.0; 2 * n];
            let mut tolerance = vec![0.0; 2 * n];
            stamp(&x, &delta, &mut jac, &mut residual, &mut tolerance)?;
            if matches!(self, Self::Exterior { .. }) {
                // Newton interface correction with the macro-step local admittance.
                // The measured KCL imbalance comes from the replayed microtrajectory.
                // Eliminating the homogeneous local rows yields the Schur complement
                // and fixes the floating source common mode through the local windings.
                let mut rhs = vec![0.0; 2 * n];
                for &r in &owned {
                    rhs[r] = -residual[r];
                }
                crate::solver::replay_profile::full_newton_iteration();
                let _iteration = progress::newton_iteration();
                let dx = jac
                    .solve_newton_async(&rhs, c.layout.coupled_pattern())
                    .await?;
                for &r in &owned {
                    x[r] += dx[r];
                }
                return Ok(x);
            }
            let matrix = jac.principal_block(&owned)?;
            let rhs: Vec<_> = owned.iter().map(|&r| -residual[r]).collect();
            let symbolic = matrix.analyze()?;
            let dx = matrix.solve_newton_async(&rhs, &symbolic).await?;
            if owned.iter().zip(&dx).all(|(&r, d)| {
                residual[r].abs() <= tolerance[r] + 32.0 * f64::EPSILON * jac.row_magnitude(r, &x)
                    && d.abs()
                        <= c.layout.unknown_units[r % n].absolute_tolerance() + 1e-9 * x[r].abs()
            }) {
                let mut worst = residual
                    .iter()
                    .enumerate()
                    .map(|(r, v)| {
                        let allowance =
                            tolerance[r] + 32.0 * f64::EPSILON * jac.row_magnitude(r, &x);
                        let ratio = v.abs() / allowance;
                        (
                            if ratio.is_finite() {
                                ratio
                            } else {
                                f64::INFINITY
                            },
                            r,
                        )
                    })
                    .max_by(|a, b| a.0.total_cmp(&b.0))
                    .unwrap();
                // The ordinary full stage solver additionally differentiates
                // constrained winding currents at short timesteps.
                for offset in [0, n] {
                    for constraint in cutsets {
                        let (value, magnitude) =
                            constraint
                                .coefficients
                                .iter()
                                .fold((0.0, 0.0), |(v, m), &(col, w)| {
                                    let term = w * x[offset + col];
                                    (v + term, m + term.abs())
                                });
                        let ratio = value.abs()
                            / (crate::solver::newton::residual_tolerance(
                                &crate::model::ResidualUnit::Volt,
                            ) + 32.0 * f64::EPSILON * magnitude);
                        if ratio > worst.0 {
                            worst = (ratio, offset + constraint.row);
                        }
                    }
                }
                if let Self::Local { peak, .. } = self {
                    *peak.lock().unwrap() = worst;
                }
                return Ok(x);
            }
            for (&r, d) in owned.iter().zip(dx) {
                delta[r] += d;
                x[r] = anchor[r] + delta[r];
            }
        }
        Err(rejected("Partitioned Radau Newton did not converge").into())
    }
}
