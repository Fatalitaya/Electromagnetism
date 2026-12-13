//! Two independent storage coordinates in a small linear island with prescribed DC inputs.
//! Eliminate the algebraic constraints at fixed storage, then propagate their damped real or conjugate modes.
use super::*;
use crate::model::DeviceModel;
use crate::solver::sparse::{Matrix, PreparedMatrix};

pub(super) struct Response {
    storage: [usize; 2],
    steady: Vec<f64>,
    columns: [Vec<f64>; 2],
    modes: Modes,
    dynamics: [[f64; 2]; 2],
    windows: std::sync::Mutex<std::collections::VecDeque<(u64, Window)>>,
}

impl Response {
    pub(super) async fn compile(
        branches: &[DcBranch],
        layout: &Layout,
    ) -> Result<Option<Self>, SolveError> {
        if layout.size > 128 {
            return Ok(None);
        }
        let mut storage = Vec::new();
        for (i, branch) in branches.iter().enumerate() {
            match branch.element {
                Element::Capacitor { .. } | Element::Inductor { .. } => storage.push(i),
                Element::Resistor { .. } | Element::DcVoltageSource { .. } => {}
                _ => return Ok(None),
            }
        }
        let Ok(storage) = <[usize; 2]>::try_from(storage) else {
            return Ok(None);
        };
        let mut constrained = Matrix::new(layout.size)?;
        for (i, branch) in branches.iter().enumerate() {
            checkpoint().await;
            let evaluation = branch.element.evaluate(&[0.0; 3], 0.0)?;
            let Some(current) = layout.mappings[i][2] else {
                return Ok(None);
            };
            for (row, col, g, q) in
                super::super::linear_storage::descriptor_entries(layout, i, &evaluation)
            {
                let value = match branch.element {
                    Element::Capacitor { farads } if row == current => -q / farads,
                    Element::Inductor { henries } if row == current => -q / henries,
                    _ => g,
                };
                if value != 0.0 {
                    constrained.add(row, col, value)?;
                }
            }
        }
        let symbolic = constrained.analyze()?;
        let factors = PreparedMatrix::new(constrained, &symbolic).await?;
        let mut columns = [Vec::new(), Vec::new()];
        let mut dynamics = [[0.0; 2]; 2];
        for (j, &index) in storage.iter().enumerate() {
            let mut rhs = vec![0.0; layout.size];
            rhs[layout.mappings[index][2].unwrap()] = 1.0;
            let values = factors.solve(&rhs, &symbolic).await?;
            for (k, &storage_index) in storage.iter().enumerate() {
                let local = layout.local(storage_index, &values);
                dynamics[k][j] = match branches[storage_index].element {
                    Element::Capacitor { farads } => local[2] / farads,
                    Element::Inductor { henries } => (local[0] - local[1]) / henries,
                    _ => unreachable!(),
                };
            }
            columns[j] = values;
        }
        let [[a, b], [c, d]] = dynamics;
        let discriminant = (a - d).mul_add(a - d, 4.0 * b * c);
        let modes = if discriminant >= 0.0 {
            let fast = 0.5 * (a + d - discriminant.sqrt());
            let slow = a.mul_add(d, -b * c) / fast;
            if !fast.is_finite()
                || !slow.is_finite()
                || slow >= 0.0
                || slow - fast <= 1e-5 * fast.abs()
            {
                return Ok(None);
            }
            Modes::Real { slow, fast }
        } else {
            let decay = -0.5 * (a + d);
            let omega = 0.5 * (-discriminant).sqrt();
            if !omega.is_finite() || !decay.is_finite() || decay < 0.0 || omega <= 1e-5 * decay {
                return Ok(None);
            }
            Modes::Oscillatory { decay, omega }
        };
        // Verify each homogeneous mode against the original G and Q rows. Reject an
        // ill-conditioned interior even when the two eigenvalues appear well separated.
        let mut residual = vec![[0.0; 2]; layout.size];
        let mut magnitude = vec![[0.0; 2]; layout.size];
        for (i, branch) in branches.iter().enumerate() {
            checkpoint().await;
            let evaluation = branch.element.evaluate(&[0.0; 3], 0.0)?;
            for (row, col, g, q) in
                super::super::linear_storage::descriptor_entries(layout, i, &evaluation)
            {
                for j in 0..2 {
                    let dynamic =
                        columns[0][col] * dynamics[0][j] + columns[1][col] * dynamics[1][j];
                    residual[row][j] += g * columns[j][col] + q * dynamic;
                    magnitude[row][j] += (g * columns[j][col]).abs() + (q * dynamic).abs();
                }
            }
        }
        if residual.iter().zip(&magnitude).any(|(r, norm)| {
            (0..2).any(|j| !r[j].is_finite() || r[j].abs() > 1e-11 * (1.0 + norm[j]))
        }) {
            return Ok(None);
        }
        let steady = dc::solve_compiled_values_async(
            branches,
            layout,
            None,
            |_, _, _| Ok(false),
            |b| Ok(b.element.evaluate(&[0.0; 3], 0.0)?),
        )
        .await?;
        Ok(Some(Self {
            storage,
            steady,
            columns,
            dynamics,
            modes,
            windows: Default::default(),
        }))
    }

    // Common trial lengths reuse the modal transition and the full-window moment integrals.
    fn window(&self, seconds: f64) -> Window {
        let key = seconds.to_bits();
        let mut cache = self.windows.lock().unwrap();
        if let Some((_, value)) = cache.iter().find(|(previous, _)| *previous == key) {
            return *value;
        }
        let value = Window::new(self.modes, 0.0, seconds);
        if cache.len() == 8 {
            cache.pop_front();
        }
        cache.push_back((key, value));
        value
    }

    pub(super) async fn advance(
        &self,
        circuit: &TransientCircuit,
        end: f64,
        accuracy: Accuracy,
    ) -> Option<AcceptedState> {
        let before = &circuit.accepted;
        let duration = end - before.time_seconds;
        if !duration.is_finite()
            || duration <= 0.0
            || !before.sampler.channels.is_empty()
            || before
                .measurements
                .branches
                .iter()
                .any(|m| m.pilot_quadrature.is_some())
        {
            return None;
        }
        // Each span has at most 64 extrema of either modal signal. Carry
        // the candidate's complete window moments and ledger across spans.
        // The enclosing circuit publishes only the completed trajectory.
        let spans = match self.modes {
            Modes::Oscillatory { omega, .. } => {
                (omega * duration / (31.0 * std::f64::consts::TAU)).ceil()
            }
            Modes::Real { .. } => 1.0,
        };
        if !(1.0..=4096.0).contains(&spans) {
            return None;
        }
        let mut state = None;
        for i in 1..=spans as usize {
            checkpoint().await;
            let right = if i == spans as usize {
                end
            } else {
                before.time_seconds + duration * (i as f64 / spans)
            };
            state = Some(
                self.advance_span(circuit, state.as_ref().unwrap_or(before), right, accuracy)
                    .await?,
            );
        }
        state.filter(|last| {
            (last.energy.balance_residual_joules() - before.energy.balance_residual_joules()).abs()
                <= accuracy.energy
        })
    }

    async fn advance_span(
        &self,
        circuit: &TransientCircuit,
        before: &AcceptedState,
        end: f64,
        accuracy: Accuracy,
    ) -> Option<AcceptedState> {
        let seconds = end - before.time_seconds;
        if !seconds.is_finite() || seconds <= 0.0 || !before.sampler.channels.is_empty() {
            return None;
        }
        // Bound root-localization work and retain enough resolution for very fast real modes.
        match self.modes {
            Modes::Real { fast, .. } if -fast * seconds > 1e12 => return None,
            Modes::Oscillatory { decay, omega }
                if omega * seconds > 32.0 * std::f64::consts::TAU || decay * seconds > 1e12 =>
            {
                return None;
            }
            _ => {}
        }
        let window = self.window(seconds);
        let delta = self.storage.map(|i| {
            let p = &before.operating_point.branches[i];
            let local = circuit.layout.local(i, &self.steady);
            if matches!(circuit.branches[i].element, Element::Capacitor { .. }) {
                p.voltage - (local[0] - local[1])
            } else {
                p.current - local[2]
            }
        });
        let derivative = self
            .dynamics
            .map(|row| row[0].mul_add(delta[0], row[1] * delta[1]));
        let (first, second): ([f64; 2], [f64; 2]) = match self.modes {
            Modes::Real { slow, fast } => {
                let first: [f64; 2] =
                    std::array::from_fn(|j| (derivative[j] - fast * delta[j]) / (slow - fast));
                (first, std::array::from_fn(|j| delta[j] - first[j]))
            }
            Modes::Oscillatory { decay, omega } => (
                delta,
                std::array::from_fn(|j| (derivative[j] + decay * delta[j]) / omega),
            ),
        };
        let wave = |row: Option<usize>| {
            row.map_or(Wave([0.0; 3]), |r| {
                let [a, b] = [self.columns[0][r], self.columns[1][r]];
                Wave([
                    self.steady[r],
                    a.mul_add(first[0], b * first[1]),
                    a.mul_add(second[0], b * second[1]),
                ])
            })
        };
        let mut state = before.clone();
        let point = std::sync::Arc::make_mut(&mut state.operating_point);
        for (&port, &r) in &circuit.layout.rows {
            let signal = wave(r);
            if !signal.consistent(self.modes, point.voltages[&port]) {
                return None;
            }
            point.voltages.insert(port, window.end(signal));
        }
        point.power_balance_watts = 0.0;
        state.energy.stored_joules = 0.0;
        for (i, p) in point.branches.iter_mut().enumerate() {
            checkpoint().await;
            let map = &circuit.layout.mappings[i];
            let positive = wave(map[0]);
            let negative = wave(map[1]);
            let voltage = Wave(std::array::from_fn(|i| positive.0[i] - negative.0[i]));
            let current = wave(map[2]);
            if !voltage.consistent(self.modes, p.voltage)
                || !current.consistent(self.modes, p.current)
            {
                return None;
            }
            let v_peak = voltage.extrema(self.modes, seconds);
            let i_peak = current.extrema(self.modes, seconds);
            let mut cuts = vec![0.0, seconds];
            // For a passive resistor v*i = R*i^2 over the entire window.
            let resistor = matches!(circuit.branches[i].element, Element::Resistor { .. });
            if !resistor {
                voltage.zeroes(self.modes, seconds, &v_peak, &mut cuts);
                current.zeroes(self.modes, seconds, &i_peak, &mut cuts);
            }
            cuts.sort_by(f64::total_cmp);
            let mut absorbed = 0.0;
            let mut returned = 0.0;
            for pair in cuts.windows(2) {
                let segment = if pair == [0.0, seconds] {
                    window
                } else {
                    Window::new(self.modes, pair[0], pair[1])
                };
                let joules = segment.product(voltage, current)?;
                absorbed += joules.max(0.0);
                returned += (-joules).max(0.0);
            }
            let m = &mut state.measurements.branches[i];
            let unit = Wave([1.0, 0.0, 0.0]);
            m.voltage_seconds += window.product(voltage, unit)?;
            m.current_seconds += window.product(current, unit)?;
            m.voltage_squared_seconds += window.product(voltage, voltage)?.max(0.0);
            m.current_squared_seconds += window.product(current, current)?.max(0.0);
            let final_voltage = window.end(voltage);
            let final_current = window.end(current);
            m.peak_voltage = m.peak_voltage.max(p.voltage.abs()).max(final_voltage.abs());
            m.peak_current = m.peak_current.max(p.current.abs()).max(final_current.abs());
            let mut points = v_peak;
            if let Modes::Oscillatory { omega, .. } = self.modes
                && (voltage.0[1] != 0.0 || voltage.0[2] != 0.0)
            {
                let slices = (omega * seconds * 32.0 / std::f64::consts::TAU).ceil() as usize;
                points.extend((1..slices).map(|j| seconds * j as f64 / slices as f64));
                points.sort_by(f64::total_cmp);
                points.dedup();
            }
            let mut previous = (0.0, p.voltage);
            for t in points.into_iter().chain(std::iter::once(seconds)) {
                let value = voltage.at(self.modes, t);
                m.peak_voltage = m.peak_voltage.max(value.abs());
                m.periodicity
                    .integrate(previous.1, value, t - previous.0)
                    .ok()?;
                previous = (t, value);
            }
            for t in i_peak {
                m.peak_current = m.peak_current.max(current.at(self.modes, t).abs());
            }
            let model = &circuit.branches[i].element;
            let heat = if matches!(model, Element::Resistor { .. }) {
                absorbed
            } else {
                0.0
            };
            m.absorbed_joules += absorbed;
            m.total_absorbed_joules += absorbed;
            m.returned_joules += returned;
            m.total_returned_joules += returned;
            m.dissipated_joules += heat;
            m.total_dissipated_joules += heat;
            state.energy.dissipated_joules += heat;
            if matches!(model, Element::DcVoltageSource { .. }) {
                state.energy.source_absorbed_joules += absorbed;
                state.energy.source_supplied_joules += returned;
            }
            p.local_values[0] = window.end(positive);
            p.local_values[1] = window.end(negative);
            p.local_values[2] = final_current;
            p.voltage = p.local_values[0] - p.local_values[1];
            if (p.voltage - final_voltage).abs() > 1e-11 * (1.0 + final_voltage.abs()) {
                return None;
            }
            p.current = final_current;
            p.observed_watts = p.voltage * p.current;
            p.absorbed_watts = p.observed_watts;
            let evaluation = model.evaluate(&p.local_values, end).ok()?;
            p.stored_joules = evaluation.stored_joules;
            p.dissipated_watts = evaluation.dissipated_watts;
            point.power_balance_watts += p.absorbed_watts;
            state.energy.stored_joules += p.stored_joules;
            if !m.fields().iter().all(|x| x.is_finite()) {
                return None;
            }
        }
        state.time_seconds = end;
        let energy_error =
            state.energy.balance_residual_joules() - before.energy.balance_residual_joules();
        if !point.power_balance_watts.is_finite()
            || !state.energy.is_finite()
            || energy_error.abs() > accuracy.energy
        {
            return None;
        }
        Some(state)
    }
}

#[derive(Copy, Clone)]
struct Wave([f64; 3]);

impl Wave {
    fn at(self, modes: Modes, t: f64) -> f64 {
        let [u, v] = modes.basis(t);
        self.0[1].mul_add(u, self.0[2].mul_add(v, self.0[0]))
    }

    fn consistent(self, modes: Modes, expected: f64) -> bool {
        let value = self.at(modes, 0.0);
        let tolerance = 1e-11 * (1.0 + expected.abs());
        (expected - value).abs() <= tolerance
            && self.0.iter().map(|a| a.abs()).sum::<f64>() * f64::EPSILON <= tolerance
    }

    fn extrema(self, modes: Modes, end: f64) -> Vec<f64> {
        let a = self.0[1];
        let b = self.0[2];
        match modes {
            Modes::Real { slow, fast } => {
                if a == 0.0 || b == 0.0 || a.is_sign_negative() == b.is_sign_negative() {
                    return vec![];
                }
                let log_ratio = b.abs().ln() - a.abs().ln() + fast.abs().ln() - slow.abs().ln();
                let t = log_ratio / (slow - fast);
                (t > 0.0 && t < end).then_some(t).into_iter().collect()
            }
            Modes::Oscillatory { decay, omega } => {
                if a == 0.0 && b == 0.0 {
                    return vec![];
                }
                let pi = std::f64::consts::PI;
                let first = (omega * b - decay * a)
                    .atan2(omega * a + decay * b)
                    .rem_euclid(pi);
                (0..=65)
                    .map(|j| (first + f64::from(j) * pi) / omega)
                    .take_while(|t| *t < end)
                    .filter(|t| *t > 0.0)
                    .collect()
            }
        }
    }

    fn zeroes(self, modes: Modes, end: f64, extrema: &[f64], cuts: &mut Vec<f64>) {
        let [offset, cosine, sine] = self.0;
        if cosine == 0.0 && sine == 0.0 {
            return;
        }
        // A decaying sinusoid with zero offset has the same roots as its
        // undamped carrier. Each advance_span covers at most 32 cycles.
        if offset == 0.0
            && let Modes::Oscillatory { omega, .. } = modes
        {
            let pi = std::f64::consts::PI;
            let phase = (-cosine).atan2(sine).rem_euclid(pi);
            cuts.extend(
                (0..=65)
                    .map(|j| (phase + f64::from(j) * pi) / omega)
                    .take_while(|t| *t < end)
                    .filter(|t| *t > 0.0),
            );
            return;
        }
        let mut lo = 0.0;
        for hi in extrema.iter().copied().chain(std::iter::once(end)) {
            let start = self.at(modes, lo);
            let finish = self.at(modes, hi);
            if start != 0.0
                && finish != 0.0
                && start.is_sign_negative() != finish.is_sign_negative()
            {
                // Every interval between successive stationary points is monotone.
                let mut a = lo;
                let mut b = hi;
                for _ in 0..96 {
                    let mid = a + (b - a) * 0.5;
                    if mid == a || mid == b {
                        break;
                    }
                    if self.at(modes, mid).is_sign_negative() == start.is_sign_negative() {
                        a = mid;
                    } else {
                        b = mid;
                    }
                }
                cuts.push(a + (b - a) * 0.5);
            }
            lo = hi;
        }
    }
}

#[derive(Clone, Copy)]
enum Modes {
    Real { slow: f64, fast: f64 },
    Oscillatory { decay: f64, omega: f64 },
}

impl Modes {
    fn basis(self, t: f64) -> [f64; 2] {
        match self {
            Self::Real { slow, fast } => [(slow * t).exp(), (fast * t).exp()],
            Self::Oscillatory { decay, omega } => {
                let (sin, cos) = (omega * t).sin_cos();
                let gain = (-decay * t).exp();
                [gain * cos, gain * sin]
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Window {
    decay: [f64; 2],
    weights: [[f64; 3]; 3],
}

impl Window {
    fn new(modes: Modes, lo: f64, hi: f64) -> Self {
        let h = hi - lo;
        let weights = match modes {
            Modes::Real { slow, fast } => {
                let rates = [0.0, slow, fast];
                std::array::from_fn(|i| {
                    std::array::from_fn(|j| {
                        let r = rates[i] + rates[j];
                        if r == 0.0 {
                            h
                        } else {
                            (r * lo).exp() * (r * h).exp_m1() / r
                        }
                    })
                })
            }
            Modes::Oscillatory { decay, omega } => {
                let integrals = |d: f64, w: f64| {
                    let (cos_mean, sin_mean) = super::super::choke_mode::harmonic_mean(d, w, h);
                    let (s, c) = (w * lo).sin_cos();
                    let scale = h * (-d * lo).exp();
                    (
                        scale * (c * cos_mean - s * sin_mean),
                        scale * (c * sin_mean + s * cos_mean),
                    )
                };
                let (c, s) = integrals(decay, omega);
                let (c2, s2) = integrals(2.0 * decay, 2.0 * omega);
                let dc = integrals(2.0 * decay, 0.0).0;
                [
                    [h, c, s],
                    [c, 0.5 * (dc + c2), 0.5 * s2],
                    [s, 0.5 * s2, 0.5 * (dc - c2)],
                ]
            }
        };
        Self {
            decay: modes.basis(hi),
            weights,
        }
    }

    fn end(&self, wave: Wave) -> f64 {
        wave.0[1].mul_add(self.decay[0], wave.0[2].mul_add(self.decay[1], wave.0[0]))
    }

    fn product(&self, left: Wave, right: Wave) -> Option<f64> {
        let mut sum = 0.0;
        let mut magnitude = 0.0;
        for (i, a) in left.0.into_iter().enumerate() {
            for (j, b) in right.0.into_iter().enumerate() {
                let term = a * b * self.weights[i][j];
                sum += term;
                magnitude += term.abs();
            }
        }
        (sum.is_finite() && magnitude * f64::EPSILON <= 1e-12 * (1.0 + sum.abs())).then_some(sum)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::solver::cooperative::complete;
    use crate::state::{InitialConditions, InitialStorage};
    use em_protocol::contract::DeviceId;

    // Discharge a 1 F capacitor through a series resistor and 1 H inductor.
    fn discharge(resistance_ohms: f64) -> TransientCircuit {
        let port = |n| PortId {
            device: DeviceId {
                instance: Id([0, n]),
                generation: 0,
            },
            terminal: 0,
        };
        let branch = |n, a, b, element| DcBranch {
            id: Id([1, n]),
            positive: port(a),
            negative: port(b),
            additional_ports: vec![],
            element,
        };
        let branches = vec![
            branch(0, 1, 0, Element::Capacitor { farads: 1.0 }),
            branch(1, 1, 2, Element::Inductor { henries: 1.0 }),
            branch(
                2,
                2,
                0,
                Element::Resistor {
                    ohms: resistance_ohms,
                },
            ),
        ];
        let initial = InitialConditions::from([
            (branches[0].id, InitialStorage::ChargeCoulombs(1.0)),
            (branches[1].id, InitialStorage::FluxWebers(0.0)),
        ]);
        TransientCircuit::new(branches, Some(&initial)).unwrap()
    }

    #[test]
    fn discharge_matches_closed_form_for_real_and_oscillatory_modes() {
        let t = 0.75_f64;
        let slow = (-0.5 * t).exp();
        let fast = (-2.0 * t).exp();
        let omega = 3.0_f64.sqrt() / 2.0;
        let (sin, cos) = (omega * t).sin_cos();
        let accuracy = Accuracy {
            relative: 1e-3,
            voltage: 1e-6,
            current: 1e-9,
            charge: 1e-15,
            flux: 1e-12,
            energy: 1e-9,
            minimum_step: 1e-12,
        };
        for (ohms, volts, amps) in [
            (2.5, (4.0 * slow - fast) / 3.0, 2.0 * (slow - fast) / 3.0),
            (1.0, slow * (cos + sin / (2.0 * omega)), slow * sin / omega),
        ] {
            let circuit = discharge(ohms);
            let response = complete(Response::compile(&circuit.branches, &circuit.layout))
                .unwrap()
                .unwrap();
            let state = complete(async { Ok(response.advance(&circuit, t, accuracy).await) })
                .unwrap()
                .unwrap();
            assert!((state.operating_point.branches[0].voltage - volts).abs() < 1e-11);
            assert!((state.operating_point.branches[1].current - amps).abs() < 1e-11);
            let heat_joules = 0.5 * (1.0 - volts * volts - amps * amps);
            assert!((state.measurements.branches[2].dissipated_joules - heat_joules).abs() < 1e-11);
        }
    }

    #[test]
    fn repeated_pole_falls_back_to_transient_solver() {
        let circuit = discharge(2.0);
        assert!(
            complete(Response::compile(&circuit.branches, &circuit.layout))
                .unwrap()
                .is_none()
        );
    }
}
