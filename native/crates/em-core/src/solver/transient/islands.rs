use super::{
    AcceptedState, Accuracy, DcBranch, Element, EnergyLedger, Measurements, TransientCircuit,
    Trial, dc,
};
use crate::solver::{SolveError, cooperative::checkpoint};
use crate::topology::Layout;
use em_protocol::contract::{Id, PortId};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

mod multirate;
mod rc;
mod two_state;

#[derive(Clone)]
pub(crate) struct Plans {
    islands: Vec<Arc<Island>>,
    joint_trajectory: bool,
    independent_game_units: bool,
    pub(super) open_bridge: bool,
    pub(super) bridge: Option<Arc<super::bridge::Binding>>,
    components: usize,
    protected: usize,
    largest: usize,
}

#[derive(Clone)]
struct Island {
    indices: Vec<usize>,
    branches: Arc<Vec<DcBranch>>,
    layout: Arc<Layout>,
    rc: Option<rc::Response>,
    two_state: Option<Arc<two_state::Response>>,
    linear_plan: Arc<std::sync::OnceLock<Option<Arc<super::linear_storage::Plan>>>>,
    newton_plan: Arc<std::sync::OnceLock<Arc<crate::solver::newton::StepPlan>>>,
    same_equations_as_previous: bool,
    ports: Vec<PortId>,
    clocks: Vec<Id>,
}

impl Island {
    // Islands share the domain clock, tolerances and quadrature window. Match remaining numerical
    // inputs before reusing a representative trajectory.
    fn same_inputs(&self, other: &Self, state: &AcceptedState) -> bool {
        self.indices.iter().zip(&other.indices).all(|(&a, &b)| {
            let left = &state.operating_point.branches[a];
            let right = &state.operating_point.branches[b];
            state.integration_budget.credits().get(a) == state.integration_budget.credits().get(b)
                && left.local_values == right.local_values
                && left.voltage == right.voltage
                && left.current == right.current
                && left.absorbed_watts == right.absorbed_watts
                && left.observed_watts == right.observed_watts
                && left.stored_joules == right.stored_joules
                && left.dissipated_watts == right.dissipated_watts
                && state.measurements.branches[a] == state.measurements.branches[b]
        }) && self
            .ports
            .iter()
            .zip(&other.ports)
            .all(|(p, q)| state.operating_point.voltages[p] == state.operating_point.voltages[q])
            && self
                .clocks
                .iter()
                .zip(&other.clocks)
                .all(|(a, b)| state.source_phases.get(a) == state.source_phases.get(b))
    }

    fn copy_budget(&self, state: &AcceptedState, candidate: &mut AcceptedState) {
        let source = state.integration_budget.credits();
        if source.is_empty() && candidate.integration_budget.credits().is_empty() {
            return;
        }
        let credits = candidate
            .integration_budget
            .branch_credits(candidate.operating_point.branches.len());
        for (local, &target) in self.indices.iter().enumerate() {
            credits[target] = source.get(local).cloned().unwrap_or_default();
        }
    }

    fn copy_trajectory(&self, source: &Self, state: &AcceptedState, candidate: &mut AcceptedState) {
        let output = std::sync::Arc::make_mut(&mut candidate.operating_point);
        for (i, (&target, branch)) in self.indices.iter().zip(self.branches.iter()).enumerate() {
            let solved = &state.operating_point.branches[i];
            let point = &mut output.branches[target];
            let mut local_values = std::mem::take(&mut point.local_values);
            local_values.clone_from(&solved.local_values);
            *point = dc::BranchOperatingPoint {
                id: branch.id,
                local_values,
                ..*solved
            };
            candidate.measurements.branches[target].clone_from(&state.measurements.branches[i]);
        }
        for (&p, q) in self.ports.iter().zip(&source.ports) {
            output.voltages.insert(p, state.operating_point.voltages[q]);
        }
        for (&clock, original) in self.clocks.iter().zip(&source.clocks) {
            if let Some(&phase) = state.source_phases.get(original) {
                candidate.source_phases.insert(clock, phase);
            }
        }
    }
}

fn accumulate(candidate: &mut AcceptedState, state: &AcceptedState) {
    candidate.energy.stored_joules += state.energy.stored_joules;
    candidate
        .integration_budget
        .work_roundoff
        .add_transfers(&mut candidate.energy, &state.energy);
    std::sync::Arc::make_mut(&mut candidate.operating_point).power_balance_watts +=
        state.operating_point.power_balance_watts;
}

impl Plans {
    pub(crate) fn report(&self, unknowns: usize) {
        let mode = match (self.islands.is_empty(), self.joint_trajectory) {
            (true, _) => "single-coupled-component",
            (false, true) => "shared-integration-stages",
            (false, false) => "independent-trajectories",
        };
        super::super::progress::island_layout(
            self.components,
            self.protected,
            self.largest,
            unknowns,
            mode,
        );
    }

    async fn compile(circuit: &TransientCircuit) -> Result<Self, SolveError> {
        // Electrical connectivity determines voltage references. Constitutive equations such as
        // transformer coupling can span multiple references.
        fn root(parents: &mut [usize], mut n: usize) -> usize {
            while parents[n] != n {
                parents[n] = parents[parents[n]];
                n = parents[n];
            }
            n
        }
        let components = &circuit.layout.components;
        let mut parents: Vec<_> = (0..circuit.layout.references.len()).collect();
        let mut clocks = HashMap::new();
        for b in circuit.branches.iter() {
            checkpoint().await;
            let a = root(&mut parents, components[&b.positive]);
            if b.element.source_clock().is_some()
                && let Some(other) = clocks.insert(b.clock_id(), a)
            {
                let old = root(&mut parents, other);
                parents[old] = a;
            }
            for port in b.ports() {
                let other = root(&mut parents, components[&port]);
                parents[other] = a;
            }
        }
        if circuit.has_radio() {
            let routes = circuit
                .broadcast
                .get_or_init(|| super::broadcast::Routes::compile(&circuit.branches));
            for (tx, rx) in routes.coupled_receivers() {
                let a = root(&mut parents, components[&circuit.branches[tx].positive]);
                let b = root(&mut parents, components[&circuit.branches[rx].positive]);
                parents[b] = a;
            }
            // Spatial paths use passive antenna positions as well as electrical terminals.
            // Keep station geometry in the same unit when recreating its route table.
            let mut first = None;
            for b in circuit
                .branches
                .iter()
                .filter(|b| matches!(b.element, Element::Broadcast(_)))
            {
                let r = root(&mut parents, components[&b.positive]);
                if let Some(a) = first {
                    let a = root(&mut parents, a);
                    parents[r] = a;
                } else {
                    first = Some(r);
                }
            }
        }
        let mut groups = BTreeMap::<usize, Vec<usize>>::new();
        for (i, b) in circuit.branches.iter().enumerate() {
            let island = root(&mut parents, components[&b.positive]);
            groups.entry(island).or_default().push(i);
        }
        let components = groups.len();
        let protected = groups
            .values()
            .filter(|indices| {
                indices.iter().any(|&i| {
                    matches!(circuit.branches[i].element, Element::Relay { .. })
                        || circuit.branches[i]
                            .element
                            .thermal_node()
                            .is_some_and(|(model, _)| model.trip_kelvin.is_some())
                })
            })
            .count();
        let single = components == 1;
        let mut joint_trajectory = false;
        let mut independent_game_units = true;
        let mut islands = Vec::new();
        let mut previous_port_pattern = Vec::new();
        // Recompute connectivity and global indices even when a protection
        // action changed only one unit. The first ID is only a lookup hint.
        let prior: HashMap<_, _> = circuit
            .prior_units
            .as_ref()
            .and_then(|slot| slot.get())
            .filter(|plans| !single && plans.islands.len() > 1)
            .into_iter()
            .flat_map(|plans| &plans.islands)
            .map(|island| (island.branches[0].id, island))
            .collect();
        for indices in groups.into_values() {
            checkpoint().await;
            let branches: Arc<Vec<DcBranch>> = if single {
                circuit.branches.clone()
            } else {
                Arc::new(
                    indices
                        .iter()
                        .map(|&i| circuit.branches[i].clone())
                        .collect(),
                )
            };
            let independent_trajectory = branches.iter().all(|b| {
                matches!(
                    b.element,
                    Element::Resistor { .. }
                        | Element::DcVoltageSource { .. }
                        | Element::Capacitor { .. }
                        | Element::Inductor { .. }
                        | Element::Windings(_)
                        | Element::SineVoltageSource { .. }
                        | Element::Diode { .. }
                )
            });
            // The gameplay scheduler can stop and replay each unit to
            // the first thermal or surge boundary. Keep the original joint
            // stages for the reference and for dependent mechanical inputs.
            independent_game_units &= independent_trajectory
                || branches.iter().all(|b| {
                    matches!(
                        b.element,
                        Element::Resistor { .. }
                            | Element::DcVoltageSource { .. }
                            | Element::Meter { .. }
                            | Element::ThermalResistor(_)
                            | Element::TappedWire(_)
                            | Element::Rectifier(_)
                            | Element::Insulation(_)
                            | Element::Inductor { .. }
                            | Element::Capacitor { .. }
                            | Element::SineVoltageSource { .. }
                            | Element::Windings(_)
                            | Element::IdealTransformer { .. }
                            | Element::Diode { .. }
                            | Element::Mixer { .. }
                            | Element::ControlledGain { .. }
                            | Element::AntennaPair { .. }
                    )
                });
            joint_trajectory |= !independent_trajectory;
            if single && !independent_trajectory {
                break;
            }
            let reused = prior
                .get(&branches[0].id)
                .copied()
                .filter(|old| old.branches.as_slice() == branches.as_slice());
            let layout = if let Some(old) = reused {
                old.layout.clone()
            } else if single {
                circuit.layout.clone()
            } else {
                Arc::new(Layout::compile_island(&branches, independent_trajectory)?)
            };
            let rc = if let Some(old) = reused {
                old.rc.clone()
            } else {
                rc::Response::compile(&branches, &layout).await?
            };
            let two_state = if super::reference_replay() {
                None
            } else if let Some(old) = reused {
                old.two_state.clone()
            } else if rc.is_none() {
                two_state::Response::compile(&branches, &layout)
                    .await
                    .ok()
                    .flatten()
                    .map(Arc::new)
            } else {
                None
            };
            if single && rc.is_none() && two_state.is_none() {
                break;
            }
            // Number ports by first terminal occurrence, distinguishing references even when they
            // have no matrix row.
            let mut ports = Vec::new();
            let mut clocks = Vec::new();
            let mut port_pattern = Vec::new();
            {
                let mut slots = HashMap::new();
                for branch in branches.iter() {
                    if branch.element.source_clock().is_some() {
                        clocks.push(branch.clock_id());
                    }
                    for port in branch.ports() {
                        let slot = slots.entry(port).or_insert_with(|| {
                            ports.push(port);
                            ports.len() - 1
                        });
                        port_pattern.push(*slot);
                    }
                }
            }
            let same_equations_as_previous = independent_trajectory
                && islands.last().is_some_and(|previous: &Arc<Island>| {
                    previous_port_pattern == port_pattern
                        && previous.layout.mappings == layout.mappings
                        && previous.two_state.is_some() == two_state.is_some()
                        && previous
                            .branches
                            .iter()
                            .zip(branches.iter())
                            .all(|(a, b)| a.element == b.element)
                        && match (&rc, &previous.rc) {
                            (Some(a), Some(b)) => a.same_response(b, &ports, &previous.ports),
                            (None, None) => true,
                            _ => false,
                        }
                });
            previous_port_pattern = port_pattern;
            islands.push(Arc::new(Island {
                indices,
                branches,
                layout,
                rc,
                two_state,
                linear_plan: reused
                    .map(|old| old.linear_plan.clone())
                    .unwrap_or_default(),
                newton_plan: reused
                    .map(|old| old.newton_plan.clone())
                    .unwrap_or_default(),
                same_equations_as_previous,
                ports,
                clocks,
            }));
        }
        let largest = if single {
            circuit.layout.size
        } else {
            islands.iter().map(|i| i.layout.size).max().unwrap_or(0)
        };
        let open_bridge = single
            && circuit.layout.size <= crate::solver::sparse::BITSET_MAX_ROWS / 2
            && super::radau::is_open_bridge(&circuit.branches);
        let bridge = if open_bridge {
            super::bridge::Binding::compile(circuit)
        } else if single
            && !super::radau::reference_replay()
            && circuit
                .branches
                .iter()
                .filter(|b| matches!(b.element, Element::AcShaft { .. }))
                .count()
                == 3
        {
            super::bridge::Binding::compile_loaded(circuit)
        } else {
            None
        }
        .map(Arc::new);
        let plans = Self {
            islands,
            joint_trajectory,
            independent_game_units,
            open_bridge,
            bridge,
            components,
            protected,
            largest,
        };
        plans.report(circuit.layout.size);
        Ok(plans)
    }
}

impl TransientCircuit {
    pub(crate) fn update_island_inputs(&mut self, updates: &HashMap<usize, Element>) {
        let Some(plans) = self.plans.get() else {
            // A trial using the previous inputs may still initialize its own plan slot.
            self.plans = Default::default();
            return;
        };
        if plans.islands.is_empty() {
            return;
        }
        let plans = Arc::make_mut(&mut self.plans)
            .get_mut()
            .expect("initialized island plans");
        for island in &mut plans.islands {
            if !island
                .indices
                .iter()
                .any(|index| updates.contains_key(index))
            {
                continue;
            }
            // Shaft and audio inputs use joint stages. They cannot change island membership,
            // produce an RC response, or participate in representative trajectory reuse.
            let island = Arc::make_mut(island);
            let branches = Arc::make_mut(&mut island.branches);
            for (&index, branch) in island.indices.iter().zip(branches) {
                if let Some(element) = updates.get(&index) {
                    branch.element.clone_from(element);
                }
            }
        }
    }

    fn island_seed(island: &Island, before: &AcceptedState) -> Self {
        let branches: Vec<_> = island
            .indices
            .iter()
            .map(|&i| before.operating_point.branches[i].clone())
            .collect();
        let stored_joules = branches.iter().map(|b| b.stored_joules).sum();
        let point = dc::DcOperatingPoint {
            voltages: island
                .layout
                .rows
                .keys()
                .map(|p| (*p, before.operating_point.voltages[p]))
                .collect(),
            references: island.layout.references.clone(),
            power_balance_watts: branches.iter().map(|p| p.absorbed_watts).sum(),
            branches,
        };
        Self {
            layout: island.layout.clone(),
            branches: island.branches.clone(),
            game_interval: false,
            solve_budget: Default::default(),
            opening_pulses: Vec::new(),
            broadcast: Default::default(),
            harmonic: Default::default(),
            qualification: Default::default(),
            linear_plan: island.linear_plan.clone(),
            newton_plan: island.newton_plan.clone(),
            plans: Default::default(),
            prior_units: None,
            accepted: AcceptedState {
                integration_budget: before.integration_budget.subset(&island.indices),
                envelope: None,
                time_seconds: before.time_seconds,
                operating_point: point.into(),
                energy: EnergyLedger {
                    initial_stored_joules: stored_joules,
                    stored_joules,
                    ..Default::default()
                },
                measurements: Measurements {
                    window_start: before.measurements.window_start,
                    branches: island
                        .indices
                        .iter()
                        .map(|&i| before.measurements.branches[i].clone())
                        .collect(),
                },
                source_phases: island
                    .branches
                    .iter()
                    .filter_map(|b| {
                        before
                            .source_phases
                            .get(&b.clock_id())
                            .map(|p| (b.clock_id(), *p))
                    })
                    .collect(),
                sampler: Default::default(),
            },
        }
    }

    // Use synchronized integration stages across components, then combine observations, error
    // estimates and intermediate event states.
    pub(super) async fn component_point(
        &self,
        before: &AcceptedState,
        end: f64,
        h: f64,
        phases: &super::Phases,
    ) -> Result<Option<dc::DcOperatingPoint>, SolveError> {
        let Some(plans) = self.plans.get() else {
            return Ok(None);
        };
        if !plans.joint_trajectory || plans.islands.len() < 2 {
            return Ok(None);
        }
        let mut point = (*before.operating_point).clone();
        point.power_balance_watts = 0.0;
        for island in &plans.islands {
            let local = Self::island_seed(island, before);
            let solved = local
                .local_backward_euler_point(local.accepted(), end, h, phases)
                .await?;
            point.power_balance_watts += solved.power_balance_watts;
            point.voltages.extend(solved.voltages);
            for (&index, branch) in island.indices.iter().zip(solved.branches) {
                point.branches[index] = branch;
            }
        }
        Ok(Some(point))
    }

    pub(super) async fn prepare_sampled_relaxation(&self) -> Result<(), SolveError> {
        if self.plans.get().is_none()
            && self.branches.iter().all(|b| {
                matches!(
                    b.element,
                    Element::DcVoltageSource { .. }
                        | Element::Capacitor { .. }
                        | Element::Inductor { .. }
                        | Element::Resistor { .. }
                )
            })
        {
            let _ = self.plans.set(Plans::compile(self).await?);
        }
        Ok(())
    }

    pub(crate) fn exact_relaxation_plan(&self) -> bool {
        self.plans.get().is_some_and(|plans| {
            !plans.islands.is_empty() && plans.islands.iter().all(|island| island.rc.is_some())
        })
    }

    pub(super) async fn island_or_coupled_trial(
        self,
        end: f64,
        accuracy: Accuracy,
        world_tick: bool,
    ) -> Result<Trial, SolveError> {
        if self.plans.get().is_none() {
            let plans = Plans::compile(&self).await?;
            let _ = self.plans.set(plans);
        }
        let plans = self.plans.get().expect("compiled island layouts");
        let islands = &plans.islands;
        if islands.is_empty() || plans.joint_trajectory {
            return self.refine_local(end, accuracy, true, world_tick).await;
        }
        // This trial owns its seed. Islands have disjoint branches, ports and source clocks.
        // Replace each island only after reading its inputs, keeping the representative intact
        // until all matching islands have copied its solution.
        let mut candidate = self.accepted;
        if !candidate.sampler.channels.is_empty() {
            let mut curves = Vec::with_capacity(candidate.sampler.channels.len());
            for channel in &candidate.sampler.channels {
                let probe = &channel.channel;
                let rc = islands
                    .iter()
                    .find(|island| island.layout.rows.contains_key(&probe.positive))
                    .and_then(|island| island.rc.as_ref())
                    .ok_or_else(|| {
                        super::super::permanent("Missing sampled relaxation response")
                    })?;
                curves.push((
                    crate::observation::waveform::probe(probe, &candidate.operating_point)?,
                    crate::observation::waveform::probe(probe, &rc.equilibrium)?,
                    rc.tau_seconds(),
                ));
            }
            candidate
                .sampler
                .analytic_interval(candidate.time_seconds, end, &curves)
                .await?;
        }
        candidate.energy.stored_joules = 0.0;
        std::sync::Arc::make_mut(&mut candidate.operating_point).power_balance_watts = 0.0;
        let mut error = 0.0_f64;
        let mut recovered_with_quarters = false;
        let mut game_stage = false;
        let mut collocation_retry = None;
        let mut remaining = islands.iter().peekable();
        while let Some(island) = remaining.next() {
            checkpoint().await;
            let local = Self::island_seed(island, &candidate);
            let state = if let Some(response) = &island.rc {
                response.advance(local, end).await?
            } else if let Some(response) = &island.two_state
                && let Some(state) = response
                    .advance(
                        &local,
                        end,
                        Accuracy {
                            energy: accuracy.energy / islands.len() as f64,
                            ..accuracy
                        },
                    )
                    .await
            {
                state
            } else {
                // Distribute the domain's absolute energy tolerance among its islands.
                let local_accuracy = Accuracy {
                    energy: accuracy.energy / islands.len() as f64,
                    ..accuracy
                };
                // Equivalent small islands already share a representative trajectory.
                let independent = !island.same_equations_as_previous
                    && !remaining
                        .peek()
                        .is_some_and(|other| other.same_equations_as_previous);
                let trial = local
                    .refine_local(end, local_accuracy, independent, world_tick)
                    .await?;
                game_stage |= trial.game_stage && trial.error > 1.0;
                if trial.error > error {
                    collocation_retry = trial.retry_boundary.filter(|boundary| {
                        matches!(boundary, super::game::RetryBoundary::CollocationError)
                    });
                }
                error = error.max(trial.error);
                recovered_with_quarters |= trial.recovered_with_quarters;
                trial.end
            };
            accumulate(&mut candidate, &state);
            // Reuse is local to one trial. Solve islands separately when inputs, parameters or
            // observation histories differ.
            while let Some(other) = remaining.next_if(|other| {
                other.same_equations_as_previous && island.same_inputs(other, &candidate)
            }) {
                checkpoint().await;
                other.copy_trajectory(island, &state, &mut candidate);
                other.copy_budget(&state, &mut candidate);
                accumulate(&mut candidate, &state);
            }
            island.copy_budget(&state, &mut candidate);
            let solved = std::sync::Arc::unwrap_or_clone(state.operating_point);
            let output = std::sync::Arc::make_mut(&mut candidate.operating_point);
            output.voltages.extend(solved.voltages);
            candidate.source_phases.extend(state.source_phases);
            for ((&i, p), moments) in island
                .indices
                .iter()
                .zip(solved.branches)
                .zip(state.measurements.branches)
            {
                output.branches[i] = p;
                candidate.measurements.branches[i] = moments;
            }
        }
        if !candidate.energy.is_finite()
            || !candidate.operating_point.power_balance_watts.is_finite()
        {
            return Err(
                crate::model::element::rejected("Non-finite combined island candidate").into(),
            );
        }
        candidate.time_seconds = end;
        let mut trial = Trial::single(candidate, error);
        trial.recovered_with_quarters = recovered_with_quarters;
        trial.game_stage = game_stage;
        trial.retry_boundary = collocation_retry;
        Ok(trial)
    }
}
