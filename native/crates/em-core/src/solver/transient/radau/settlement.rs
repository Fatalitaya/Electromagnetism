//! Recover heat and settle stage work into a candidate.
use super::*;

impl TransientCircuit {
    pub(in crate::solver::transient) fn recover_stage_heat(
        &self,
        seed: &AcceptedState,
        h: f64,
        x: &mut [f64],
    ) -> Result<(), SolveError> {
        self.recover_stage_heat_into(seed, h, x, |_, _| {})
    }

    pub(in crate::solver::transient) fn recover_stage_heat_into(
        &self,
        seed: &AcceptedState,
        h: f64,
        x: &mut [f64],
        record: impl FnMut(usize, [f64; 2]),
    ) -> Result<(), SolveError> {
        self.recover_collocation_heat(seed, h, x, Collocation::Radau, record)
    }

    pub(in crate::solver::transient) fn recover_collocation_heat(
        &self,
        seed: &AcceptedState,
        h: f64,
        x: &mut [f64],
        rule: Collocation,
        mut record: impl FnMut(usize, [f64; 2]),
    ) -> Result<(), SolveError> {
        let n = self.layout.size;
        for (i, branch) in self.branches.iter().enumerate() {
            let Some(local_row) = matches!(
                branch.element,
                Element::Rectifier(_) | Element::Insulation(_)
            )
            .then_some(3)
            .or_else(|| branch.element.fixed_resistance_thermal_row()) else {
                continue;
            };
            let (model, _) = branch.element.thermal_node().unwrap();
            let old = seed.operating_point.branches[i].local_values[local_row];
            let map = &self.layout.mappings[i];
            // Fixed-resistance heating is downstream of the electrical solve.
            // Only tapped wires need a variable number of local coordinates.
            let loss = [0, n].map(|offset| match branch.element {
                Element::TappedWire(wire) => {
                    wire.fixed_heating_watts(&self.layout.local(i, &x[offset..]))
                }
                Element::Rectifier(_) | Element::Insulation(_) => {
                    let volts = map[0].map_or(0.0, |r| x[offset + r])
                        - map[1].map_or(0.0, |r| x[offset + r]);
                    let amps = branch.element.junction_current(volts).unwrap().0;
                    x[offset + map[2].unwrap()] = amps;
                    volts * amps
                }
                _ => {
                    let amps = x[offset + map[2].unwrap()];
                    model.ambient_ohms * amps * amps
                }
            });
            let rate = h / model.heat_capacity_joules_per_kelvin;
            let cooling = model.conductance_watts_per_kelvin;
            let k = rate * cooling;
            let initial_rate = if rule == Collocation::Lobatto {
                let values = &seed.operating_point.branches[i].local_values;
                let watts = match branch.element {
                    Element::TappedWire(wire) => wire.fixed_heating_watts(values),
                    Element::Rectifier(_) | Element::Insulation(_) => {
                        (values[0] - values[1]) * values[2]
                    }
                    _ => model.ambient_ohms * values[2] * values[2],
                };
                rate * (watts - cooling * old)
            } else {
                0.0
            };
            let forcing = [
                rate * (loss[0] - cooling * old) + 0.5 * initial_rate,
                rate * (loss[1] - cooling * old) - initial_rate,
            ];
            let [[a11, a12], [a21, a22]] = rule.weights();
            let det = (a11 + k) * (a22 + k) - a12 * a21;
            let da = ((a22 + k) * forcing[0] - a12 * forcing[1]) / det;
            let db = (-a21 * forcing[0] + (a11 + k) * forcing[1]) / det;
            let a = old + da;
            let b = old + db;
            if !det.is_finite() || !a.is_finite() || !b.is_finite() {
                return Err(SolveError::Subdivide(rejected(
                    "Thermal stage exceeds coefficient range",
                )));
            }
            let row = self.layout.mappings[i][local_row].unwrap();
            x[row] = a;
            x[n + row] = b;
            record(i, [da, db]);
            if matches!(
                branch.element,
                Element::Rectifier(_) | Element::Insulation(_)
            ) {
                for (stage, offset) in [0, n].into_iter().enumerate() {
                    let values =
                        std::array::from_fn::<_, 4, _>(|j| map[j].map_or(0.0, |r| x[offset + r]));
                    let original = match branch.element {
                        Element::Rectifier(m) => m.balance(&values)?,
                        Element::Insulation(m) => m.balance(&values)?,
                        _ => unreachable!(),
                    };
                    let derivative = model.heat_capacity_joules_per_kelvin
                        * (rule.weights()[stage][0] * (a - old)
                            + rule.weights()[stage][1] * (b - old)
                            - [0.5, -1.0][stage] * initial_rate)
                        / h;
                    let roundoff = 32.0
                        * f64::EPSILON
                        * model.heat_capacity_joules_per_kelvin
                        * (rule.weights()[stage][0].abs() * (old.abs() + a.abs())
                            + rule.weights()[stage][1].abs() * (old.abs() + b.abs()))
                        / h;
                    if original.residual[2].abs()
                        > crate::solver::newton::residual_tolerance(
                            &crate::model::ResidualUnit::Ampere,
                        )
                        || (original.residual[3] + derivative).abs()
                            > roundoff
                                + crate::solver::newton::residual_tolerance(
                                    &crate::model::ResidualUnit::Watt,
                                )
                    {
                        return Err(SolveError::Subdivide(rejected(
                            "Recovered rectifier stage violates its constitutive equation",
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    pub(in crate::solver::transient) async fn settle_radau(
        &self,
        seed: &AcceptedState,
        end: f64,
        h: f64,
        a: dc::DcOperatingPoint,
        b: dc::DcOperatingPoint,
        pa: Phases,
        pb: Phases,
        sample: Option<f64>,
        dense: bool,
        collocation: bool,
        rule: Collocation,
    ) -> Result<(bool, AcceptedState), SolveError> {
        let forcing = (collocation && rule == Collocation::Radau)
            .then(|| self.radau_forcing(seed, h))
            .flatten();
        let damping = if rule == Collocation::Radau {
            self.radau_damping(&seed.operating_point, &a, &b, forcing.as_ref())
        } else {
            0.0
        };
        let stage_crossing = a
            .branches
            .iter()
            .enumerate()
            .any(|(i, p)| self.protection_triggered(i, p));
        let mut totals = StageTotals::from_seed(seed);
        let (stage_weight, end_weight, reset_work) = match rule {
            Collocation::Radau => (0.75, 0.25, dense),
            Collocation::Lobatto => {
                self.observe_stage(
                    &mut totals,
                    &seed.operating_point,
                    h / 6.0,
                    0.0,
                    None,
                    &seed.operating_point,
                    &seed.source_phases,
                    false,
                    dense,
                    dense,
                )
                .await?;
                (2.0 / 3.0, 1.0 / 6.0, false)
            }
        };
        self.observe_stage(
            &mut totals,
            &seed.operating_point,
            h * stage_weight,
            h * rule.node(),
            None,
            &a,
            &pa,
            false,
            dense,
            reset_work,
        )
        .await?;
        self.observe_stage(
            &mut totals,
            &a,
            end_weight * h,
            h - h * rule.node(),
            sample,
            &b,
            &pb,
            false,
            dense,
            false,
        )
        .await?;
        let mut endpoint = totals.finish(end, b, pb);
        self.integrate_storage_work(seed, Some(&a), &mut endpoint, rule)?;
        // Only the endpoint escapes the trial. Return private stage storage
        // after the final use, without holding a lock across a suspension.
        let mut readings = a.branches;
        readings.clear();
        self.layout.stage_assembly.buffers.lock().unwrap().readings = readings;
        if let Some(forcing) = forcing {
            forcing.correct_means(&mut endpoint)?;
        }
        endpoint
            .integration_budget
            .work_roundoff
            .add_damping(&mut endpoint.energy, damping);
        if !endpoint.energy.is_finite() {
            return Err(rejected("Non-finite Radau energy").into());
        }
        Ok((stage_crossing, endpoint))
    }

    fn radau_damping(
        &self,
        seed: &dc::DcOperatingPoint,
        first: &dc::DcOperatingPoint,
        end: &dc::DcOperatingPoint,
        forcing: Option<&harmonic::RadauForcing<'_>>,
    ) -> f64 {
        // For quadratic storage, the Runge–Kutta energy defect equals the energy of the increment
        // h·(k1−k2)/4.
        self.branches
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let delta = |j: usize| {
                    let old = seed.branches[i].local_values[j];
                    1.5 * (first.branches[i].local_values[j] - old)
                        - 0.5 * (end.branches[i].local_values[j] - old)
                        - forcing.map_or(0.0, |f| f.damping_increment(i, j))
                };
                match b.element {
                    Element::Capacitor { farads }
                    | Element::Diode {
                        junction_farads: farads,
                        ..
                    } => 0.5 * farads * (delta(0) - delta(1)).powi(2),
                    Element::Inductor { henries } => 0.5 * henries * delta(2).powi(2),
                    Element::Windings(m) => m.energy(delta(2), delta(4)),
                    Element::Bipolar(_) | Element::Mosfet(_) => {
                        let (a, b) = b.element.control_capacitances().unwrap();
                        0.5 * (a * (delta(3) - delta(1)).powi(2)
                            + b * (delta(3) - delta(0)).powi(2))
                    }
                    _ => 0.0,
                }
            })
            .sum()
    }
}
