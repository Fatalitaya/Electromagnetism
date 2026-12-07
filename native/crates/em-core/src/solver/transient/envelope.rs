//! Polyphase envelope of a single wired AM link. Seven cycles at matching carrier
//! phases predict the slow change in each voltage and current. Extrapolated stages
//! must satisfy the original detector, filter, and storage equations at the
//! physical phase. A failed prediction uses the ordinary collocation solver.
use super::*;
use crate::solver::{SolveError, cooperative::checkpoint, progress};
use std::collections::VecDeque;

type StageValues = [Vec<f64>; 2];

#[derive(Clone,Debug,PartialEq)]
pub(crate) struct EnvelopeHistory {
    carrier: f64,
    modulation: f64,
    end: f64,
    next_slot: usize,
    phases: Vec<VecDeque<std::sync::Arc<StageValues>>>,
}

// The recurrence reproduces DC and three modulation sidebands at the same RF phase.
// Nonlinear detector distortion outside this band is checked against the original equations.
fn sideband_weights(modulation_hz: f64, carrier_hz: f64) -> Vec<f64> {
    let mut polynomial = vec![1.0, -1.0];
    for harmonic in 1..=3 {
        let angle = std::f64::consts::TAU * harmonic as f64 * modulation_hz / carrier_hz;
        let mut next = vec![0.0; polynomial.len() + 2];
        for (i, &v) in polynomial.iter().enumerate() {
            next[i] += v;
            next[i + 1] -= 2.0 * angle.cos() * v;
            next[i + 2] += v;
        }
        polynomial = next;
    }
    polynomial.into_iter().skip(1).map(|v| -v).collect()
}

// Express each future carrier cycle in the coordinates of the same envelope history.
fn forecast_weights(weights:&[f64], cycles:usize)->Vec<Vec<f64>> {
    let n=weights.len();
    let mut basis:VecDeque<Vec<f64>>=(0..n).map(|i|(0..n).map(|j|if i==j {1.0} else {0.0}).collect()).collect();
    let mut forecasts=Vec::with_capacity(cycles);
    for _ in 0..cycles {
        let next:Vec<f64>=(0..n).map(|j|weights.iter().zip(&basis).map(|(w,row)|w*row[j]).sum()).collect();
        basis.pop_back();
        basis.push_front(next.clone());
        forecasts.push(next);
    }
    forecasts
}

impl TransientCircuit {
    pub(crate) fn envelope_frequency(&self) -> Option<f64> {
        if self.layout.size > 256 || !self.supports_game_stage() {
            return None;
        }
        let routes = self
            .broadcast
            .get_or_init(|| broadcast::Routes::compile(&self.branches));
        let carrier = (*routes.carrier.get_or_init(|| self.compile_envelope()))?;
        (self.accepted.sampler.channels.is_empty()
            || self.accepted.sampler.bandwidth_hertz < carrier * 0.5)
            .then_some(carrier)
    }

    fn compile_envelope(&self) -> Option<f64> {
        let mut tx = None;
        let mut modulation = 0.0_f64;
        let mut links = 0;
        let mut detectors = 0;
        for b in self.branches.iter() {
            match b.element {
                Element::Mixer { hertz, .. } if tx.is_none() => tx = Some((b, hertz.abs())),
                Element::SineVoltageSource { hertz, .. } => {
                    if modulation != 0.0 && modulation != hertz.abs() {
                        return None;
                    }
                    modulation = hertz.abs()
                }
                Element::AntennaPair { .. } => links += 1,
                Element::Diode { .. } => detectors += 1,
                Element::Resistor { .. }
                | Element::Capacitor { .. }
                | Element::Inductor { .. }
                | Element::DcVoltageSource { .. }
                | Element::ControlledGain { .. } => {}
                _ => return None,
            }
        }
        let (mixer, carrier) = tx?;
        if links == 0 || detectors != links || modulation == 0.0 || carrier < 16.0 * modulation {
            return None;
        }
        let drives = |b: &DcBranch, a, z| b.positive == a && b.negative == z;
        // Only admit an AM modulator with stiff supply and independent control.
        // Further controlled gains must have a separate supply and a passive
        // receive filter. Reject a conductive return path from output to sense.
        let mut modulator = false;
        for b in self
            .branches
            .iter()
            .filter(|b| matches!(b.element, Element::ControlledGain { .. }))
        {
            let [out, ret, sense, reference] = b.additional_ports.as_slice() else {
                return None;
            };
            if !self.branches.iter().any(|s| {
                matches!(s.element, Element::DcVoltageSource { .. })
                    && drives(s, b.positive, b.negative)
            }) {
                return None;
            }
            if *out == mixer.positive && *ret == mixer.negative {
                modulator = self.branches.iter().any(|s| {
                    matches!(s.element, Element::SineVoltageSource { .. })
                        && drives(s, *sense, *reference)
                });
            } else {
                let mut visited = std::collections::HashSet::from([*out]);
                let mut todo = vec![*out];
                while let Some(node) = todo.pop() {
                    if node == *sense {
                        return None;
                    }
                    for passive in self.branches.iter().filter(|s| {
                        matches!(
                            s.element,
                            Element::Capacitor { .. }
                                | Element::Resistor { .. }
                                | Element::Inductor { .. }
                                | Element::Diode { .. }
                        )
                    }) {
                        let next = if passive.positive == node {
                            passive.negative
                        } else if passive.negative == node {
                            passive.positive
                        } else {
                            continue;
                        };
                        if next != *ret && next != *reference && visited.insert(next) {
                            todo.push(next);
                        }
                    }
                }
            }
        }
        modulator.then_some(carrier)
    }

    fn coordinates_of(&self, p: &dc::DcOperatingPoint) -> Vec<f64> {
        let mut x = vec![0.0; self.layout.size];
        for (map, b) in self.layout.mappings.iter().zip(&p.branches) {
            for (row, &v) in map.iter().zip(&b.local_values) {
                if let Some(row) = row {
                    x[*row] = v;
                }
            }
        }
        x
    }

    pub(super) async fn verify_stage_residual(
        &self,
        seed: &AcceptedState,
        x: [&[f64];2],
        times: [f64; 2],
        phases: &[Phases; 2],
        h: f64,
        threshold: f64,
    ) -> Result<bool, SolveError> {
        let n = self.layout.size;
        let mut residual = vec![0.0; 2 * n];
        let mut tolerance = vec![0.0; 2 * n];
        let history = self.storage_history(seed).await?;
        for (i, b) in self.branches.iter().enumerate() {
            checkpoint().await;
            let eval =
                |s: usize| evaluate_at_phase(b, &self.layout.local(i, &x[s]), times[s], &phases[s]);
            let stages = [eval(0)?, eval(1)?];
            for s in 0..2 {
                for (r, row) in self.layout.mappings[i].iter().enumerate() {
                    let Some(row) = row else { continue };
                    let j = s * n + row;
                    let mut v = stages[s].residual[r];
                    if let Some(old) = history[i].get(r) {
                        for (stage, weight) in stages.iter().zip(radau::INVERSE[s]) {
                            v += weight * (stage.charge[r] - old) / h;
                        }
                    }
                    residual[j] += v;
                    tolerance[j] =
                        crate::solver::newton::residual_tolerance(&stages[s].residual_units[r]);
                }
            }
        }
        Ok(residual
            .iter()
            .zip(tolerance)
            .all(|(v, t)| v.is_finite() && v.abs() <= threshold * t))
    }

    pub(super) async fn envelope_window(
        mut self,
        end: f64,
        carrier: f64,
        accuracy: Accuracy,
        policy: &mut GameStepPolicy,
    ) -> Result<Trial, SolveError> {
        const PHASES: usize = 64;
        let start = self.accepted.time_seconds;
        let step = 1.0 / (carrier * PHASES as f64);
        let modulation = self
            .branches
            .iter()
            .find_map(|b| match b.element {
                Element::SineVoltageSource { hertz, .. } => Some(hertz.abs()),
                _ => None,
            })
            .unwrap();
        let weights = sideband_weights(modulation, carrier);
        let prior=self.accepted.envelope.take().filter(|p| p.carrier==carrier && p.modulation==modulation && p.end==start);
        let (mut histories,first_slot)=match prior {
            Some(p)=>{let p=std::sync::Arc::unwrap_or_clone(p); (p.phases,p.next_slot)},
            None=>(vec![VecDeque::new(); PHASES],0),
        };
        let bandwidth=if self.accepted.sampler.channels.is_empty(){modulation}else{
            self.accepted.sampler.bandwidth_hertz.max(modulation)
        };
        let horizon=(carrier/(8.0*bandwidth)).floor().clamp(1.0,8.0) as usize;
        let forecasts=forecast_weights(&weights,horizon);
        let mut anchors=Vec::new();
        let mut batch_start=0;
        let mut batch_end=0;
        let mut batch_error=0.0_f64;
        let mut batch_cycles=1;
        let mut worst = 0.0_f64;
        let mut index = 0_usize;
        while self.accepted.time_seconds < end {
            checkpoint().await;
            let t = self.accepted.time_seconds;
            let right = start + (index + 1) as f64 * step;
            let next = end.min(right);
            let h = next - t;
            let times = [t + h / 3.0, next];
            if !(t < times[0] && times[0] < next) {
                return Err(SolveError::Subdivide(rejected(
                    "Unrepresentable envelope stage",
                )));
            }
            let phases = [
                self.phases_after(&self.accepted, h / 3.0).await?,
                self.phases_after(&self.accepted, h).await?,
            ];
            if index>=batch_end {
                let locked=histories.iter().all(|history|history.len()==weights.len());
                batch_cycles=if locked && batch_error<0.25 {(2*batch_cycles).min(horizon)}else{1};
                batch_start=index;
                batch_end=index+PHASES*batch_cycles;
                batch_error=0.0;
                anchors=if locked {progress::envelope_batch(); histories.clone()}else{Vec::new()};
            }
            let slot = (first_slot+index) % PHASES;
            let mut reconstructed = None;
            let history = &mut histories[slot];
            if right <= end && !anchors.is_empty() {
                let anchor_history=&anchors[slot];
                let last=anchor_history.front().unwrap();
                let prediction=&forecasts[(index-batch_start)/PHASES];
                let x: StageValues = std::array::from_fn(|s| {
                    last[s]
                        .iter()
                        .enumerate()
                        .map(|(j, &anchor)| {
                            anchor
                                + anchor_history
                                    .iter()
                                    .zip(prediction)
                                    .map(|(cycle, w)| w * (cycle[s][j] - anchor))
                                    .sum::<f64>()
                        })
                        .collect()
                });
                let validation=progress::timer();
                let verified=self
                    .verify_stage_residual(&self.accepted,[&x[0],&x[1]], times, &phases, h,0.1)
                    .await
                    .unwrap_or(false);
                progress::envelope_validation(validation);
                if verified {
                    let a = dc::point(&self.branches, times[0], &self.layout, &x[0]).await;
                    let b = dc::point(&self.branches, next, &self.layout, &x[1]).await;
                    if let (Ok(a), Ok(b)) = (a, b) {
                        reconstructed = Some([a, b]);
                    }
                }
            }
            if reconstructed.is_some() {
                progress::carrier_step(true);
            }
            if reconstructed.is_none() && !anchors.is_empty() {
                batch_end=index+1;
                batch_error=1.0;
            }
            let solved_stages = reconstructed.is_none();
            let attempt = async {
                let points = match reconstructed {
                    Some(points) => points,
                    None => {
                        self.full_radau_stages(&self.accepted, h, times, &phases)
                            .await?
                    }
                };
                let values = points.each_ref().map(|p| self.coordinates_of(p));
                let mut trial = self
                    .finish_game_stage(next, accuracy, points, phases, true, super::Collocation::Radau)
                    .await?;
                trial.game_stage = solved_stages;
                Ok::<_, SolveError>((values, trial))
            }
            .await;
            let restart = policy.retry_end(t, next, attempt.as_ref().map(|(_, trial)| trial));
            match attempt {
                Ok((values, trial)) if trial.error <= 1.0 => {
                    if history.len() == weights.len() {
                        history.pop_back();
                    }
                    history.push_front(std::sync::Arc::new(values));
                    batch_error=batch_error.max(trial.error);
                    worst = worst.max(trial.error);
                    self.commit_owned_candidate(trial.end);
                }
                Err(e) if !e.retryable() => return Err(e),
                _ => {
                    history.clear();
                    batch_end=index+1;
                    batch_error=1.0;
                    let mut limit = restart.map_or(h * 0.5, |retry| retry - t);
                    loop {
                        let boundary = next;
                        if self.accepted.time_seconds >= boundary { break; }
                        checkpoint().await;
                        let origin = self.accepted.time_seconds;
                        let target = if policy.backward_euler() {
                            (origin + limit.min(step)).min(boundary).min(self.accepted.sampler.next_time())
                        } else {
                            (origin + limit).min(boundary)
                        };
                        if target <= origin {
                            return Err(rejected("Unrepresentable carrier recovery").into());
                        }
                        let seed = self.trial_seed(None);
                        let trial = if policy.backward_euler() {
                            seed.backward_euler_trial(target, accuracy, false).await
                        } else {
                            seed.game_stage(target, accuracy).await
                        };
                        if let Some(retry) = policy.retry_end(origin, target, trial.as_ref()) {
                            limit = retry - origin;
                            continue;
                        }
                        match trial {
                            Ok(mut trial) if trial.error <= 1.0 => {
                                trial
                                    .end
                                    .measurements
                                    .prepend_window(&self.accepted.measurements)?;
                                worst = worst.max(trial.error);
                                self.commit_owned_candidate(trial.end);
                                limit = (target - origin) * 1.5;
                            }
                            Err(e) if !e.retryable() => return Err(e),
                            _ if target - origin > accuracy.minimum_step => {
                                limit = (0.5 * (target - origin)).max(accuracy.minimum_step);
                            }
                            _ => {
                                return Err(SolveError::Subdivide(rejected(
                                    "Carrier envelope recovery reached minimum step",
                                )));
                            }
                        }
                    }
                }
            }
            index += 1;
        }
        let grid_end=start+index as f64*step;
        if !policy.backward_euler() && grid_end.to_bits().abs_diff(end.to_bits())<=2 {
            self.accepted.envelope=Some(std::sync::Arc::new(EnvelopeHistory {
                carrier,modulation,end,next_slot:(first_slot+index)%PHASES,phases:histories,
            }));
        }
        Ok(Trial::single(self.accepted, worst))
    }
}
