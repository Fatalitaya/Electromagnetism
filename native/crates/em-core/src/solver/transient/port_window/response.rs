use super::*;

// Only the scalar multiplier changes across step sizes for one anchor.
#[derive(Default)]
pub(super) struct Projection {
    storage: Vec<Vec<f64>>,
    feedback: Vec<Vec<f64>>,
    signals: Vec<Vec<f64>>,
}

impl Response {
    // Changing the Radau step modifies only charge and flux rows. For
    // A' = A + E B, factor I + B A^-1 E and retain the original sparse
    // drives. Only nonlinear terminal differences are needed during Newton.
    fn project(&self, multiplier: f64, x: &[f64], rhs: &mut [f64]) {
        let n = x.len() / 2;
        for (v, d) in rhs
            .iter_mut()
            .zip(self.drives.iter().filter(|d| !d.history.is_empty()))
        {
            let (a, b) = if d.stage == 0 {
                (0.75, 0.25)
            } else {
                (2.25, -1.25)
            };
            *v = multiplier
                * d.history
                    .iter()
                    .map(|&(j, q)| q * (a * x[j] + b * x[j + n]))
                    .sum::<f64>();
        }
    }
    pub(super) fn correct(&self, x: &mut [f64]) -> Result<()> {
        if let Some(system) = &self.correction {
            let mut rhs = [0.; 64];
            let size = self.drives.iter().filter(|d| !d.history.is_empty()).count();
            self.project(self.scale - 1., x, &mut rhs[..size]);
            let w = system.solve(&rhs[..size])?;
            for (d, &weight) in self.drives.iter().filter(|d| !d.history.is_empty()).zip(&w) {
                if weight != 0. {
                    for &(j, v) in &d.column {
                        x[j] -= weight * v;
                    }
                }
            }
        }
        Ok(())
    }
    pub(super) fn retime(&self, n: usize, scale: f64) -> Result<Arc<Self>> {
        if let Some((_, plan)) = self
            .refinements
            .lock()
            .unwrap()
            .iter()
            .find(|(k, _)| *k == scale)
        {
            return Ok(plan.clone());
        }
        let storage: Vec<_> = self
            .drives
            .iter()
            .filter(|d| !d.history.is_empty())
            .collect();
        let size = storage.len();
        if size > 64 || self.correction.is_some() {
            return decline("Unsupported storage update");
        }
        let mut next = Self {
            offsets: self.offsets.clone(),
            drives: self.drives.clone(),
            feedback: self.feedback.clone(),
            columns: self.columns.clone(),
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
            let mut signals = vec![vec![0.; size]; 3 * self.feedback.len()];
            let mut project_column = |column: &[(usize, f64)], slot: Option<usize>| {
                x.fill(0.);
                for &(r, v) in column {
                    x[r] = v;
                }
                if let Some(j) = slot {
                    for (row, s) in signals
                        .iter_mut()
                        .zip(self.feedback.iter().flat_map(|p| &p.inputs))
                    {
                        row[j] = s.read(&x);
                    }
                }
                let mut rhs = vec![0.; size];
                self.project(1., &x, &mut rhs);
                rhs
            };
            Projection {
                storage: storage
                    .iter()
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
        system.refactor(&mut vec![0.; size], |matrix, _| {
            for (j, col) in basis.storage.iter().enumerate() {
                for (i, &value) in col.iter().enumerate() {
                    matrix[i * size + j] = (scale - 1.) * value + f64::from(i == j);
                }
            }
        })?;
        let mut loads = vec![[0.; 8]; size];
        let mut weights = vec![[0.; 8]; size];
        for (batch, columns) in basis.feedback.chunks(8).enumerate() {
            for (lane, col) in columns.iter().enumerate() {
                for (load, &value) in loads.iter_mut().zip(col) {
                    load[lane] = (scale - 1.) * value;
                }
            }
            system.solve_panel(&loads, &mut weights)?;
            for (row, s) in basis
                .signals
                .iter()
                .zip(next.feedback.iter_mut().flat_map(|p| &mut p.inputs))
            {
                if s.nodes == [None, None] {
                    continue;
                }
                let mut change = [0.; 8];
                for (&a, w) in row.iter().zip(&weights) {
                    if a == 0. {
                        continue;
                    }
                    for lane in 0..8 {
                        change[lane] += a * w[lane];
                    }
                }
                for (v, correction) in s.sensitivity[batch * 8..].iter_mut().zip(change) {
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
        if cache.len() < 36 {
            cache.push((scale, plan.clone()));
        }
        Ok(plan)
    }

    pub(super) async fn compile(c: &TransientCircuit, half: f64) -> Result<Arc<Self>> {
        Self::collocation(c, half, None).await
    }

    pub(super) async fn collocation(
        c: &TransientCircuit,
        half: f64,
        node: Option<f64>,
    ) -> Result<Arc<Self>> {
        let mut key = Key::matrix(&c.branches, &c.layout);
        key.bias(half);
        if let Some(node) = node {
            key.bias(node);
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
                    Element::Rectifier(_) | Element::Diode { .. } | Element::Insulation(_) => {
                        shunt = -stamp.residual_jacobian[2 * map.len()];
                        // Scale the open network before condensation. The exact
                        // same current is subtracted in the port equation, so this
                        // admittance contributes neither leakage nor heating.
                        if matches!(b.element, Element::Rectifier(_)) {
                            shunt = 0.01;
                            stamp.residual_jacobian[2 * map.len()] = -shunt;
                            stamp.residual_jacobian[2 * map.len() + 1] = shunt;
                        }
                        1
                    }
                    Element::ThermalResistor(m) if m.coefficient_per_kelvin != 0. => 1,
                    Element::FieldAcShaft { .. } => {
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
                            let diagonal = 0.25 / d.powi(2);
                            [
                                [diagonal, d.recip() - diagonal],
                                [-d.recip() - diagonal, diagonal],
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
                            column: Vec::new(),
                        });
                    }
                }
            }
        }
        if ports.len() > MAX {
            return decline("Port count outside reduced solve");
        }
        let symbolic = matrix.analyze()?;
        let factor = PreparedMatrix::new(matrix, &symbolic).await?;
        let loads: Vec<_> = drives.iter().map(|d| d.row).chain(ports).collect();
        // A controlled storage equation may be both a drive and a port.
        // Its bias must be removed exactly once.
        let offsets = Arc::new(
            loads
                .iter()
                .map(|&row| std::mem::take(&mut static_rows[row]))
                .collect(),
        );
        let mut responses = factor.unit_columns(&loads, &symbolic).await?.into_iter();
        let sparse = |x: Vec<f64>| {
            x.into_iter()
                .enumerate()
                .filter(|(_, v)| *v != 0.)
                .collect::<Vec<_>>()
        };
        for d in &mut drives {
            d.column = sparse(responses.next().unwrap());
        }
        let mut columns = Vec::new();
        for x in responses {
            for p in &mut feedback {
                for s in &mut p.inputs {
                    s.sensitivity.push(s.read(&x));
                }
            }
            columns.push(sparse(x));
        }
        for s in feedback.iter_mut().flat_map(|p| &mut p.inputs) {
            s.index_columns();
        }
        // Include storage retiming panels and the bounded set of refinements
        // in the reservation even before the first subdivision.
        let storage = drives
            .iter()
            .filter(|d| !d.history.is_empty())
            .count()
            .min(64);
        let width = columns.len();
        let heap_bytes = loads.len() * (128 + 2 * n * 32)
            + 37 * (feedback.len() * (size_of::<Feedback>() + 48 * width)
                + storage * (32 + 16 * storage)
                + 512)
            + (storage + width + 3 * feedback.len()) * (32 + 8 * storage);
        let plan = SHARED.publish_sized(
            key.clone(),
            Self {
                offsets,
                drives: Arc::new(drives),
                feedback,
                columns: Arc::new(columns),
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
