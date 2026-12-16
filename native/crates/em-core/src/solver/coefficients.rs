//! Ordered terminal roles and equation parameters identify immutable numerical plans.
//! UUIDs, source histories, and accepted states are owned by the binding circuit.
use super::dc::DcBranch;
use crate::{model::element::Element, topology::Layout};
use std::{
    any::{Any, TypeId},
    collections::{HashMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    marker::PhantomData,
    sync::{Arc, LazyLock, Mutex},
};

#[derive(Clone, Hash, Eq, PartialEq)]
pub(crate) struct Key(Vec<u64>);

#[derive(Clone, Copy, PartialEq)]
enum Coefficients {
    Full,
    Matrix,
    PortResponse,
}

// Use a fixed 1:1 basis only for a drive sharing a device and return
// with its shaft. The motor controller varies gain from idle to full drive.
// Other transformers keep their original stamp and fully keyed ratio.
pub(crate) fn motor_drive(branch: &DcBranch, branches: &[DcBranch]) -> bool {
    let Element::IdealTransformer { gain } = branch.element else {
        return false;
    };
    (0.0..=1.0).contains(&gain)
        && branch.additional_ports.get(1) == Some(&branch.negative)
        && branch.ports().all(|p| p.device == branch.positive.device)
        && branches.iter().any(|shaft| {
            shaft.positive.device == branch.positive.device
                && shaft.negative == branch.negative
                && matches!(shaft.element, Element::ShaftBoundary { .. })
        })
}

impl Key {
    pub(crate) fn new(branches: &[DcBranch], layout: &Layout) -> Self {
        Self::build(branches, layout, Coefficients::Full)
    }

    pub(crate) fn matrix(branches: &[DcBranch], layout: &Layout) -> Self {
        Self::build(branches, layout, Coefficients::Matrix)
    }

    pub(super) fn port_response(
        branches: &[DcBranch],
        layout: &Layout,
        open_insulation: bool,
    ) -> Self {
        let mut key = Self::build(branches, layout, Coefficients::PortResponse);
        key.0.push(u64::from(open_insulation));
        key
    }

    fn build(branches: &[DcBranch], layout: &Layout, coefficients: Coefficients) -> Self {
        // Identical devices can use full coordinates in a small independent
        // island and compact coordinates in a coupled solve.
        let mut key = Self::components(
            branches,
            &layout.mappings,
            layout.node_count,
            layout.size,
            coefficients,
        );
        if let Some(series) = &layout.series {
            key.0.push(1);
            key.0.push(series.kept.len() as u64);
            key.0.extend(series.kept.iter().map(|&i| i as u64));
            for rows in &series.coordinates.mappings {
                key.rows(rows);
            }
            key.0.push(series.paths.len() as u64);
            for path in &series.paths {
                key.0
                    .extend([path.current as u64, path.segments.len() as u64]);
                for segment in &path.segments {
                    key.0
                        .extend([segment.branch as u64, segment.sign.to_bits()]);
                }
            }
        } else {
            key.0.push(0);
        }
        key
    }

    fn rows(&mut self, rows: &[Option<usize>]) {
        self.0.push(rows.len() as u64);
        self.0
            .extend(rows.iter().map(|r| r.map_or(u64::MAX, |i| i as u64)));
    }

    pub(crate) fn topology(
        branches: &[DcBranch],
        mappings: &[Vec<Option<usize>>],
        nodes: usize,
        size: usize,
    ) -> Self {
        Self::components(branches, mappings, nodes, size, Coefficients::Full)
    }

    fn components(
        branches: &[DcBranch],
        mappings: &[Vec<Option<usize>>],
        nodes: usize,
        size: usize,
        coefficients: Coefficients,
    ) -> Self {
        let rhs_independent = coefficients != Coefficients::Full;
        let mut words = Vec::with_capacity(3 + 20 * branches.len());
        words.extend([nodes as u64, size as u64, branches.len() as u64]);
        let mut ports = HashMap::with_capacity(branches.len() * 2);
        for (branch, rows) in branches.iter().zip(mappings) {
            // The Newton stamp for audio has the same coefficients for every sample block.
            let (kind, parameters) = match &branch.element {
                Element::DcVoltageSource { .. } if rhs_independent => (2, vec![]),
                Element::SineVoltageSource { .. } if rhs_independent => (6, vec![]),
                Element::AcShaft { .. } if rhs_independent => (18, vec![]),
                Element::ShaftBoundary { .. } if rhs_independent => (15, vec![]),
                // Port condensation moves the entire field-to-armature
                // coefficient into the live feedback law. The full Newton
                // matrix still depends on shaft speed and electrical phase.
                Element::FieldAcShaft { .. } if coefficients == Coefficients::PortResponse => {
                    (28, vec![])
                }
                Element::IdealTransformer { .. }
                    if coefficients == Coefficients::PortResponse
                        && motor_drive(branch, branches) =>
                {
                    (36, vec![])
                }
                Element::Windings(model) => (11, model.parameters()),
                Element::Broadcast(station) => {
                    // Spatial propagation is compiled separately by Routes.
                    use crate::model::broadcast::Role;
                    match &station.role {
                        Role::Antenna { ohms } => (31, vec![*ohms]),
                        Role::Receiver { hertz } => (32, vec![*hertz]),
                        Role::Transmitter { hertz, audio } => {
                            (33, vec![*hertz, audio.ohms, audio.volts])
                        }
                    }
                }
                Element::Audio(audio) => (24, vec![audio.ohms]),
                Element::RadioTransmitter {
                    hertz,
                    phase,
                    audio,
                } => (26, vec![*hertz, *phase, audio.ohms, audio.volts]),
                element => element.parameters(),
            };
            words.extend([kind as u64, parameters.len() as u64]);
            words.extend(parameters.into_iter().map(f64::to_bits));
            let edges = branch.element.electrical_edges();
            words.push(edges.len() as u64);
            for (a, b) in edges {
                words.extend([a as u64, b as u64]);
            }
            words.push(branch.element.port_count() as u64);
            for port in branch.ports() {
                let next = ports.len() as u64;
                words.push(*ports.entry(port).or_insert(next));
            }
            words.push(rows.len() as u64);
            words.extend(rows.iter().map(|row| row.map_or(u64::MAX, |r| r as u64)));
        }
        Self(words)
    }

    pub(super) fn dense(matrix: &[f64]) -> Self {
        Self(matrix.iter().map(|x| x.to_bits()).collect())
    }

    pub(crate) fn bias(&mut self, value: f64) {
        self.0.push(value.to_bits());
    }
}

const SHARDS: usize = 16;
const SHARD_BYTES: usize = 256 * 1024 * 1024 / SHARDS;

struct Entry {
    key: Key,
    plan: Arc<dyn Any + Send + Sync>,
    bytes: usize,
    recent: bool,
}

#[derive(Default)]
struct Shard {
    entries: HashMap<u64, Entry>,
    clock: VecDeque<u64>,
    stats: CacheStats,
}

#[derive(Default, Clone, Copy, Debug)]
pub struct CacheStats {
    pub charged_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

static POOL: LazyLock<[Mutex<Shard>; SHARDS]> =
    LazyLock::new(|| std::array::from_fn(|_| Mutex::default()));

pub fn cache_stats() -> CacheStats {
    let mut total = CacheStats::default();
    for shard in POOL.iter() {
        let s = shard.lock().unwrap().stats;
        total.charged_bytes += s.charged_bytes;
        total.hits += s.hits;
        total.misses += s.misses;
        total.evictions += s.evictions;
    }
    total
}

// The digest selects a slot only. A collision never authorizes reuse.
// Compile outside the lock (solvers can suspend), then reconcile concurrent publishers.
pub(crate) struct Cache<T>(PhantomData<T>);

impl<T: Any + Send + Sync> Cache<T> {
    pub(crate) const fn new() -> Self {
        Self(PhantomData)
    }

    fn slot(key: &Key) -> (u64, &'static Mutex<Shard>) {
        let mut h = DefaultHasher::new();
        TypeId::of::<T>().hash(&mut h);
        key.hash(&mut h);
        let hash = h.finish();
        (hash, &POOL[hash as usize % SHARDS])
    }

    fn lookup(shard: &mut Shard, hash: u64, key: &Key) -> Option<Arc<T>> {
        let entry = shard.entries.get_mut(&hash)?;
        if &entry.key != key {
            return None;
        }
        let plan = entry.plan.clone().downcast::<T>().ok()?;
        entry.recent = true;
        Some(plan)
    }

    pub(crate) fn get(&self, key: &Key) -> Option<Arc<T>> {
        let (hash, lock) = Self::slot(key);
        let mut shard = lock.lock().unwrap();
        let result = Self::lookup(&mut shard, hash, key);
        if result.is_some() {
            shard.stats.hits += 1;
        } else {
            shard.stats.misses += 1;
        }
        result
    }

    pub(crate) fn publish(&self, key: Key, value: T) -> Arc<T> {
        // Reserve space for sparse rows, factor fill and lazy work per coordinate.
        let reserve = key.0[1] as usize * 4096 + key.0.len() * 64;
        self.publish_sized(key, value, reserve)
    }

    pub(crate) fn publish_sized(&self, key: Key, value: T, heap_bytes: usize) -> Arc<T> {
        let bytes = heap_bytes + key.0.capacity() * 8 + size_of::<T>() + size_of::<Entry>() + 128;
        let plan = Arc::new(value);
        if bytes > SHARD_BYTES {
            return plan;
        }
        let (hash, lock) = Self::slot(&key);
        let mut retired = Vec::new();
        let mut shard = lock.lock().unwrap();
        if let Some(existing) = Self::lookup(&mut shard, hash, &key) {
            return existing;
        }
        if shard.entries.contains_key(&hash) {
            return plan;
        }
        while shard.stats.charged_bytes + bytes > SHARD_BYTES {
            let victim = shard.clock.pop_front().unwrap();
            if std::mem::take(&mut shard.entries.get_mut(&victim).unwrap().recent) {
                shard.clock.push_back(victim);
                continue;
            }
            let old = shard.entries.remove(&victim).unwrap();
            shard.stats.charged_bytes -= old.bytes;
            shard.stats.evictions += 1;
            retired.push(old);
        }
        shard.clock.push_back(hash);
        shard.stats.charged_bytes += bytes;
        shard.entries.insert(
            hash,
            Entry {
                key,
                plan: plan.clone(),
                bytes,
                recent: false,
            },
        );
        drop(shard);
        plan
    }
}
