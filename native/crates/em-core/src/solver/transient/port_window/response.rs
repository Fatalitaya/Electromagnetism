use super::*;

// Only the scalar multiplier changes across step sizes for one anchor.
#[derive(Default)]
pub(super) struct Projection {
    storage: Vec<Vec<f64>>,
    feedback: Vec<Vec<f64>>,
    signals: Vec<Vec<(usize, f64)>>,
}

impl Response {
    // Changing the Radau step modifies only charge and flux rows. For
    // A' = A + E B, factor I + B A^-1 E and retain the original sparse
    // drives. Only nonlinear terminal differences are needed during Newton.
    fn project(&self, multiplier: f64, x: &[f64], rhs: &mut [f64]) {
        let n = x.len() / 2;
        let at = |j: usize| {
            if self.expansion.is_empty() {
                x[j]
            } else {
                let (i, s) = self.expansion[j];
                x[i] * s
            }
        };
        for (v, d) in rhs
            .iter_mut()
            .zip(self.storage_rows.iter().map(|&i| &self.drives[i]))
        {
            let (a, b) = if d.stage == 0 {
                (0.75, 0.25)
            } else {
                (2.25, -1.25)
            };
            *v = multiplier
                * d.history
                    .iter()
                    .map(|&(j, q)| q * (a * at(j) + b * at(j + n)))
                    .sum::<f64>();
        }
    }
    pub(super) fn correct(&self, x: &mut [f64]) -> Result<()> {
        if let Some(system) = &self.correction {
            let mut rhs = [0.; 64];
            let size = self.storage_rows.len();
            self.project(self.scale - 1., x, &mut rhs[..size]);
            let w = system.solve(&rhs[..size])?;
            for (d, &weight) in self.storage_rows.iter().map(|&i| &self.drives[i]).zip(&w) {
                if weight != 0. {
                    d.column.add(x, -weight);
                }
            }
        }
        Ok(())
    }
    pub(super) fn recover_feedback(&self, q: &[f64], delta: &mut [f64]) -> Result<()> {
        if self.feedback_weights.is_empty() {
            return self.correct(delta);
        }
        let mut weights = [0.; 64];
        for (column, &drive) in self
            .feedback_weights
            .chunks_exact(self.storage_rows.len())
            .zip(q)
        {
            for (w, &a) in weights.iter_mut().zip(column) {
                *w += a * drive;
            }
        }
        // The combination can cancel even when each individual panel
        // column passed. Apply the same componentwise residual gate as LU.
        let mut rhs = [0.; 64];
        let size = self.storage_rows.len();
        self.project(self.scale - 1., delta, &mut rhs[..size]);
        let system = self.correction.as_ref().unwrap();
        if !system.accepts(&rhs[..size], &weights[..size]) {
            return self.correct(delta);
        }
        for (&row, weight) in self.storage_rows.iter().zip(weights) {
            if weight != 0. {
                self.drives[row].column.add(delta, -weight);
            }
        }
        Ok(())
    }

    fn heat_response(c: &TransientCircuit, seconds: f64, gauss: bool) -> Vec<[f64; 2]> {
        let weights = if gauss { [0.5, 0.5] } else { [0.75, 0.25] };
        c.branches
            .iter()
            .map(|b| match b.element.thermal_node() {
                Some((body, _)) => weights.map(|w| body.response_kelvin_per_watt(seconds * w)),
                None => [0.; 2],
            })
            .collect()
    }

    pub(super) fn retime(
        &self,
        c: &TransientCircuit,
        seconds: f64,
        scale: f64,
        timing: Option<&mut PortTiming>,
    ) -> Result<Arc<Self>> {
        let n = c.layout.size;
        if let Some((_, plan)) = self
            .refinements
            .lock()
            .unwrap()
            .iter()
            .find(|(k, _)| *k == [scale, seconds])
        {
            if let Some(t) = timing {
                t.retime_hits += 1;
            }
            return Ok(plan.clone());
        }
        if let Some(t) = timing {
            t.retime_misses += 1;
        }
        let size = self.storage_rows.len();
        if size > 64 || self.correction.is_some() {
            return decline("Unsupported storage update");
        }
        let mut next = Self {
            expansion: self.expansion.clone(),
            offsets: self.offsets.clone(),
            drives: self.drives.clone(),
            feedback: self.feedback.clone(),
            columns: self.columns.clone(),
            storage_rows: self.storage_rows.clone(),
            heat: Self::heat_response(c, seconds, false),
            feedback_weights: Vec::new(),
            scale,
            correction: None,
            projection: Default::default(),
            refinements: Default::default(),
        };
        if size == 0 {
            return Ok(Arc::new(next));
        }
        let mut system = crate::solver::linear::PortSystem::new(size);
        let basis = self.projection.get_or_init(|| {
            let mut x = vec![0.; 2 * n];
            let mut signals = vec![Vec::new(); 3 * self.feedback.len()];
            let mut project_column = |column: &Column, slot: Option<usize>| {
                x.fill(0.);
                column.add(&mut x, 1.);
                if let Some(j) = slot {
                    for (row, s) in signals
                        .iter_mut()
                        .zip(self.feedback.iter().flat_map(|p| &p.inputs))
                    {
                        let weight = expanded_signal(s, &x, &self.expansion);
                        if weight != 0. {
                            row.push((j, weight));
                        }
                    }
                }
                let mut rhs = vec![0.; size];
                self.project(1., &x, &mut rhs);
                rhs
            };
            Projection {
                storage: self
                    .storage_rows
                    .iter()
                    .map(|&i| &self.drives[i])
                    .enumerate()
                    .map(|(j, d)| project_column(&d.column, Some(j)))
                    .collect(),
                feedback: self
                    .columns
                    .iter()
                    .map(|col| project_column(col, None))
                    .collect(),
                signals,
            }
        });
        system.factor_projection(|matrix| {
            for (j, col) in basis.storage.iter().enumerate() {
                for (i, &value) in col.iter().enumerate() {
                    matrix[i * size + j] = (scale - 1.) * value + f64::from(i == j);
                }
            }
        })?;
        if scale <= 256. {
            next.feedback_weights
                .reserve_exact(size * basis.feedback.len());
        }
        let mut loads = vec![[0.; 8]; size];
        let mut weights = vec![[0.; 8]; size];
        for (batch, columns) in basis.feedback.chunks(8).enumerate() {
            for (lane, col) in columns.iter().enumerate() {
                for (load, &value) in loads.iter_mut().zip(col) {
                    load[lane] = (scale - 1.) * value;
                }
            }
            system.solve_panel(&loads, &mut weights)?;
            // Reuse the residual-checked response of every nonlinear port.
            // On very stiff steps project the combined load instead, to
            // avoid amplifying cancellation between individual columns.
            if scale <= 256. {
                for lane in 0..columns.len() {
                    next.feedback_weights
                        .extend(weights.iter().map(|w| w[lane]));
                }
            }
            for (row, s) in basis
                .signals
                .iter()
                .zip(next.feedback.iter_mut().flat_map(|p| &mut p.inputs))
            {
                if row.is_empty() {
                    continue;
                }
                let mut change = [0.; 8];
                for &(j, a) in row {
                    let w = &weights[j];
                    for lane in 0..8 {
                        change[lane] += a * w[lane];
                    }
                }
                for (v, correction) in s.sensitivity.to_mut()[batch * 8..].iter_mut().zip(change) {
                    *v -= correction;
                }
            }
        }
        for s in next.feedback.iter_mut().flat_map(|p| &mut p.inputs) {
            s.index_columns();
        }
        next.correction = Some(system);
        let plan = Arc::new(next);
        let mut cache = self.refinements.lock().unwrap();
        // Workers can finish the same panel concurrently. Keep one copy,
        // and let recurring bisections displace one-off event tails.
        let key = [scale, seconds];
        if let Some((_, shared)) = cache.iter().find(|(k, _)| *k == key) {
            return Ok(shared.clone());
        }
        // Startup also revisits fixed strides of three and seven grid units.
        // Prefer them to arbitrary event tails without evicting bisections.
        let priority = |factor: f64| {
            let dyadic = |x: f64| x.fract() == 0. && (x as u64).is_power_of_two();
            if dyadic(factor) {
                2
            } else if dyadic(3. * factor) || dyadic(7. * factor) {
                1
            } else {
                0
            }
        };
        if cache.len() < 36 {
            cache.push((key, plan.clone()));
        } else if priority(scale) > 0
            && let Some(slot) = cache.iter_mut().min_by_key(|(k, _)| priority(k[0]))
            && priority(slot.0[0]) < priority(scale)
        {
            *slot = (key, plan.clone());
        }
        Ok(plan)
    }

    pub(super) async fn compile(
        c: &TransientCircuit,
        half: f64,
        basis: PortBasis,
    ) -> Result<Arc<Self>> {
        Self::collocation(c, half, None, basis).await
    }

    pub(super) async fn collocation(
        c: &TransientCircuit,
        half: f64,
        node: Option<f64>,
        basis: PortBasis,
    ) -> Result<Arc<Self>> {
        let mut key =
            Key::port_response(&c.branches, &c.layout, basis == PortBasis::OpenInsulation);
        key.bias(half);
        if let Some(node) = node {
            key.bias(node);
        } else if basis == PortBasis::Conducting {
            // The slope is already part of each rectifier key.
            key.bias(0.);
        }
        let cache = &c.layout.port_cache.0;
        if let Some((_, plan)) = cache.lock().unwrap().iter().find(|(k, _)| *k == key) {
            return Ok(plan.clone());
        }
        static SHARED: crate::solver::coefficients::Cache<Response> =
            crate::solver::coefficients::Cache::new();
        if let Some(plan) = SHARED.get(&key) {
            Self::retain(cache, key, &plan);
            return Ok(plan);
        }
        let n = c.layout.size;
        let stages = 2;
        let mut matrix = Matrix::new(n * stages)?;
        let mut static_rows = vec![Vec::new(); n * stages];
        let mut drives = Vec::new();
        let mut feedback = Vec::new();
        let mut ports = Vec::new();
        for stage in 0..stages {
            let offset = stage * n;
            for (i, b) in c.branches.iter().enumerate() {
                checkpoint().await;
                let map = &c.layout.mappings[i];
                let mut stamp = b.element.evaluate(&vec![0.; map.len()], 0.)?;
                let thermal = b.element.thermal_node().map(|(_, row)| map[row].unwrap());
                let mut history = [Vec::new(), Vec::new()];
                let mut history_rows = [map[2], None];
                let mut inputs = [[map[0], map[1]], [map[2], None], [None, None]];
                let mut shunt = 0.;
                let width = match b.element {
                    Element::Insulation(_) if basis == PortBasis::OpenInsulation => 0,
                    Element::Rectifier(_) | Element::Diode { .. } | Element::Insulation(_) => {
                        shunt = -stamp.residual_jacobian[2 * map.len()];
                        // Scale the open network before condensation. The exact
                        // same current is subtracted in the port equation, so this
                        // admittance contributes neither leakage nor heating.
                        if let Element::Rectifier(ref model) = b.element {
                            shunt = if basis == PortBasis::Conducting {
                                model.slope_ohms.recip()
                            } else if node.is_some() {
                                crate::model::rectifier::Rectifier::OFF_SIEMENS
                            } else {
                                0.01
                            };
                            stamp.residual_jacobian[2 * map.len()] = -shunt;
                            stamp.residual_jacobian[2 * map.len() + 1] = shunt;
                        }
                        1
                    }
                    Element::ThermalResistor(m) if m.coefficient_per_kelvin != 0. => {
                        // Copper and field feedback depend on current only.
                        inputs[0] = [None, None];
                        1
                    }
                    Element::FieldAcShaft { .. } => {
                        inputs[0] = [None, None];
                        stamp.residual_jacobian[18] = 0.;
                        inputs[1] = [map[4], None];
                        1
                    }
                    Element::Bipolar(_) | Element::Mosfet(_) | Element::BatteryContact { .. } => {
                        inputs[1] = [map[3], map[1]];
                        for row in [2, 4] {
                            stamp.residual_jacobian[row * 5..row * 5 + 5].fill(0.);
                            stamp.residual_jacobian[row * 5 + row] = 1.;
                        }
                        if matches!(b.element, Element::Bipolar(_)) {
                            2
                        } else {
                            1
                        }
                    }
                    Element::Regulator(_) => {
                        // Unknown drives are output voltage, input current and
                        // squared input voltage. Keep the RMS detector's time
                        // constant in the descriptor so retiming applies to it.
                        let detector = b.element.detector_row().unwrap();
                        for row in [2, 4] {
                            let start = row * map.len();
                            stamp.residual_jacobian[start..start + map.len()].fill(0.);
                        }
                        stamp.residual_jacobian[2 * map.len() + 3] = 1.;
                        stamp.residual_jacobian[2 * map.len() + 1] = -1.;
                        stamp.residual_jacobian[4 * map.len() + 2] = 1.;
                        inputs[1] = [map[4], None];
                        inputs[2] = [map[detector], None];
                        3
                    }
                    Element::IdealTransformer { .. }
                        if crate::solver::coefficients::motor_drive(b, &c.branches) =>
                    {
                        // Keep both conjugate equations in the passive matrix.
                        // Newton supplies (gain - 1) * Vin and -(gain - 1) * Iout.
                        stamp = Element::IdealTransformer { gain: 1. }.evaluate(&[0.; 7], 0.)?;
                        inputs[1] = [map[4], None];
                        2
                    }
                    Element::Mixer { .. } | Element::ControlledGain { .. } => {
                        // Stamp independent output voltage and supply current.
                        for row in [2, 4] {
                            let start = row * map.len();
                            stamp.residual_jacobian[start..start + map.len()].fill(0.);
                        }
                        stamp.residual_jacobian[2 * map.len() + 3] = 1.;
                        stamp.residual_jacobian[2 * map.len() + 5] = -1.;
                        stamp.residual_jacobian[4 * map.len() + 2] = 1.;
                        inputs[1] = [map[4], None];
                        if map.len() == 11 {
                            inputs[2] = [map[7], map[9]];
                        }
                        2
                    }
                    _ => 0,
                };
                if width > 0 {
                    feedback.push(Feedback {
                        characteristic: feedback::Characteristic::compile(&b.element),
                        stage,
                        branch: i,
                        index: ports.len(),
                        inputs: inputs.map(|nodes| Signal {
                            nodes: nodes.map(|r| r.map(|k| k + offset)),
                            ..Default::default()
                        }),
                        shunt,
                    });
                    ports.push(offset + map[2].unwrap());
                    if width >= 2 {
                        ports.push(offset + map[4].unwrap());
                    }
                    if width == 3 {
                        ports.push(offset + map[b.element.detector_row().unwrap()].unwrap());
                    }
                }
                if let Some(t) = thermal {
                    matrix.add(offset + t, offset + t, 1.)?;
                }
                for (r, col, g, q) in linear_storage::descriptor_entries(&c.layout, i, &stamp) {
                    if Some(r) == thermal || Some(col) == thermal {
                        continue;
                    }
                    if g != 0. {
                        static_rows[offset + r].push((col, g));
                        matrix.add(offset + r, offset + col, g)?;
                    }
                    if q != 0. {
                        let side = usize::from(Some(r) != map[2]);
                        if history_rows[side].is_some_and(|row| row != r) {
                            return decline("Unsupported independent storage rows");
                        }
                        history_rows[side] = Some(r);
                        let weights = if let Some(d) = node {
                            let a = if matches!(b.element, Element::Diode { .. }) {
                                junction_weight(d)
                            } else {
                                0.
                            };
                            let diagonal = (0.25 + a) / (d * d + a);
                            [
                                [diagonal, (d + 2. * a) / (d * d + a) - diagonal],
                                [(-d + 2. * a) / (d * d + a) - diagonal, diagonal],
                            ][stage]
                        } else {
                            [[1.5, 0.5], [-4.5, 2.5]][stage]
                        };
                        for (j, w) in weights.into_iter().take(stages).enumerate() {
                            matrix.add(offset + r, j * n + col, q * w / half)?;
                        }
                        history[side].push((col, q * (weights[0] + weights[1]) / half));
                    }
                }
                for (k, h) in history.into_iter().enumerate() {
                    if !h.is_empty()
                        || k == 0
                            && matches!(
                                b.element,
                                Element::SineVoltageSource { .. }
                                    | Element::AcShaft { .. }
                                    | Element::DcVoltageSource { .. }
                                    | Element::ShaftBoundary { .. }
                                    | Element::Audio(_)
                            )
                    {
                        drives.push(Drive {
                            stage,
                            branch: i,
                            row: offset + history_rows[k].unwrap(),
                            history: h,
                            column: Column::Sparse(Vec::new()),
                        });
                    }
                }
            }
        }
        if ports.len() > MAX {
            return decline("Port count outside reduced solve");
        }

        let loads: Vec<_> = drives.iter().map(|d| d.row).chain(ports).collect();
        // A controlled storage equation may be both a drive and a port.
        // Its bias must be removed exactly once.
        let offsets = Arc::new(
            loads
                .iter()
                .map(|&row| std::mem::take(&mut static_rows[row]))
                .collect(),
        );
        // History and feedback can drive the same row. Solve each distinct
        // unit load once and keep the original ordering for reconstruction.
        let mut unique = Vec::with_capacity(loads.len());
        let mut slots = vec![(0, 0); n * stages];
        for &row in &loads {
            let (index, count) = &mut slots[row];
            if *count == 0 {
                *index = unique.len();
                unique.push(row);
            }
            *count += 1;
        }
        let (mut solutions, expansion) = if n >= 120 && node.is_none() {
            constrained_columns(&matrix, 2 * n, &unique).await?
        } else {
            let symbolic = matrix.analyze()?;
            let factor = PreparedMatrix::new(matrix, &symbolic).await?;
            (factor.unit_columns(&unique, &symbolic).await?, Vec::new())
        };
        let mut responses = loads.iter().map(|&row| {
            let (index, count) = &mut slots[row];
            *count -= 1;
            if *count == 0 {
                std::mem::take(&mut solutions[*index])
            } else {
                solutions[*index].clone()
            }
        });
        for d in &mut drives {
            d.column = Column::new(responses.next().unwrap());
        }
        // Unconnected input slots have identically zero response for every
        // step size. Keep them indexable without allocating a row per plan.
        static ZERO: [f64; MAX] = [0.; MAX];
        let width = loads.len() - drives.len();
        let mut columns = Vec::with_capacity(width);
        for s in feedback.iter_mut().flat_map(|p| &mut p.inputs) {
            s.sensitivity = if s.nodes == [None, None] {
                std::borrow::Cow::Borrowed(&ZERO[..width])
            } else {
                std::borrow::Cow::Owned(Vec::with_capacity(width))
            };
        }
        for x in responses {
            for s in feedback.iter_mut().flat_map(|p| &mut p.inputs) {
                if s.nodes != [None, None] {
                    let value = expanded_signal(s, &x, &expansion);
                    s.sensitivity.to_mut().push(value);
                }
            }
            columns.push(Column::new(x));
        }
        for s in feedback.iter_mut().flat_map(|p| &mut p.inputs) {
            s.index_columns();
        }
        // Include storage retiming panels and the bounded set of refinements
        // in the reservation even before the first subdivision.
        let storage_rows: Vec<_> = drives
            .iter()
            .enumerate()
            .filter_map(|(i, d)| (!d.history.is_empty()).then_some(i))
            .collect();
        let storage = storage_rows.len().min(64);
        debug_assert_eq!(width, columns.len());
        let heap_bytes = expansion.capacity() * size_of::<(usize, f64)>()
            + storage_rows.capacity() * size_of::<usize>()
            + loads.len() * (128 + 2 * n * 8)
            + 37 * (feedback.len() * (size_of::<Feedback>() + 48 * width)
                + storage * (32 + 16 * storage)
                + width * (48 + 16 * storage)
                + 16 * c.branches.len()
                + 512)
            + (storage + width) * (32 + 8 * storage)
            + 3 * feedback.len() * (32 + 16 * storage.next_power_of_two().max(4));
        let plan = SHARED.publish_sized(
            key.clone(),
            Self {
                expansion: Arc::new(expansion),
                offsets,
                drives: Arc::new(drives),
                feedback,
                columns: Arc::new(columns),
                storage_rows: Arc::new(storage_rows),
                heat: Self::heat_response(c, half, node.is_some()),
                feedback_weights: Vec::new(),
                scale: 1.,
                correction: None,
                projection: Default::default(),
                refinements: Default::default(),
            },
            heap_bytes,
        );
        Self::retain(cache, key, &plan);
        Ok(plan)
    }

    fn retain(cache: &Mutex<Vec<(Key, Arc<Response>)>>, key: Key, plan: &Arc<Self>) {
        let mut entries = cache.lock().unwrap();
        if entries.iter().any(|(k, _)| *k == key) {
            return;
        }
        if entries.len() >= 24 {
            entries.remove(0);
        }
        entries.push((key, plan.clone()));
    }
}

fn expanded_signal(signal: &Signal, x: &[f64], expansion: &[(usize, f64)]) -> f64 {
    if expansion.is_empty() {
        return signal.read(x);
    }
    let at = |k: usize| {
        signal.nodes[k].map_or(0., |r| {
            let (i, s) = expansion[r];
            if s == 0. { 0. } else { x[i] * s }
        })
    };
    at(0) - at(1)
}
// Purely homogeneous rows can enforce x=0 or x=?y. Eliminate only
// these identities. No small coefficient is dropped and no drive,
// history or nonlinear port row is eligible, even at zero input.
// Keep the original full coordinates for incremental bias and reporting.
async fn constrained_columns(
    matrix: &Matrix,
    n: usize,
    loads: &[usize],
) -> Result<(Vec<Vec<f64>>, Vec<(usize, f64)>)> {
    let mut keep = vec![true; n];
    let mut forced = vec![false; n];
    for &r in loads {
        forced[r] = true;
    }
    let mut row_for: Vec<_> = (0..n).collect();
    let mut col_for = row_for.clone();
    // The extra representative n denotes a grounded coordinate.
    let mut parent: Vec<_> = (0..=n).map(|i| (i, 1.)).collect();
    fn root(parent: &mut [(usize, f64)], i: usize) -> (usize, f64) {
        let (mut j, mut s) = parent[i];
        while parent[j].0 != j {
            s *= parent[j].1;
            j = parent[j].0;
        }
        parent[i] = (j, s);
        (j, s)
    }
    for i in 0..n {
        if i % 256 == 0 {
            checkpoint().await;
        }
        if forced[i] {
            continue;
        }
        let (a, b, sign) = match matrix.coefficients(i) {
            &[(a, _)] => (a, n, 1.),
            &[(a, x), (b, y)] if x.abs() == y.abs() => (a, b, if x == y { -1. } else { 1. }),
            _ => continue,
        };
        let (r, s) = root(&mut parent, a);
        let (t, u) = root(&mut parent, b);
        if r != t {
            let current = col_for[i];
            let (removed, retained) = if r == n || current == t && t != n {
                (t, r)
            } else {
                (r, t)
            };

            parent[removed] = (retained, s * u * sign);
            // Keep the surviving KCL equations paired with their node
            // voltages when removing a series current. Compaction of rows
            // and columns independently destroys the sparse pivot order.
            let row = row_for[removed];
            row_for[current] = row;
            col_for[row] = current;
            keep[i] = false;
        }
    }
    let mut dim = 0;
    let mut cols = vec![0; n + 1];
    for i in 0..n {
        if parent[i].0 == i {
            cols[i] = dim;
            dim += 1;
        }
    }
    if dim == 0 {
        return decline("No independent port variables");
    }
    cols[n] = dim;
    let expand: Vec<_> = (0..n)
        .map(|i| {
            let (r, s) = root(&mut parent, i);
            if r == n { (dim, 0.) } else { (cols[r], s) }
        })
        .collect();
    let mut reduced = Matrix::new(dim)?;
    let mut rows = vec![0; n];

    for i in 0..n {
        if i % 256 == 0 {
            checkpoint().await;
        }
        if !keep[i] {
            continue;
        }
        let next = cols[col_for[i]];
        rows[i] = next;
        for &(j, x) in matrix.coefficients(i) {
            let (k, s) = expand[j];
            if k < dim {
                reduced.add_solver(next, k, s * x)?;
            }
        }
    }
    if crate::solver::experiment::options().diagnostics {
        eprintln!("port constraints rows={n} retained={dim}");
    }
    let symbolic = reduced.analyze()?;
    let factor = PreparedMatrix::new(reduced, &symbolic).await?;
    let rhs: Vec<_> = loads.iter().map(|&i| rows[i]).collect();
    let solutions = factor.unit_columns(&rhs, &symbolic).await?;
    Ok((solutions, expand))
}
