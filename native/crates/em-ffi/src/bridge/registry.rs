use super::*;

// Allow three 128-domain dimensions and one additional set of staging
// handles while a world is being restored.
pub(super) const MAX_LIVE_SESSIONS: usize = 512;

pub(super) struct Entry {
    pub(super) repartition_key: Option<u64>,
    pub(super) identity: Id,
    pub(super) session: Mutex<CircuitSession>,
    pub(super) continuation:
        Mutex<Option<(Vec<u8>, em_protocol::contract::Revision, TickContinuation)>>,
    pub(super) staged: Mutex<Option<(em_protocol::contract::Revision, CircuitSession)>>,
    pub(super) retained: Mutex<
        Option<(
            em_protocol::contract::Revision,
            CircuitSession,
            Option<(Vec<u8>, Vec<u8>)>,
        )>,
    >,
    pub(super) decision: Mutex<
        Option<(
            em_protocol::contract::Revision,
            em_protocol::contract::Revision,
            bool,
        )>,
    >,
    pub(super) tick_receipt: Mutex<Option<(Vec<u8>, Vec<u8>)>>,
    pub(super) cancelled: AtomicBool,
    pub(super) closed: AtomicBool,
}
#[derive(Default)]
pub(super) struct Registry {
    pub(super) repartitions: HashMap<u64, RepartitionReceipt>,
    pub(super) next: u64,
    pub(super) entries: HashMap<u64, Arc<Entry>>,
}
static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
pub(super) fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

impl Entry {
    pub(super) fn new(session: CircuitSession, repartition_key: Option<u64>) -> Self {
        Self {
            identity: session.revision().session,
            session: Mutex::new(session),
            continuation: Mutex::default(),
            staged: Mutex::default(),
            retained: Mutex::default(),
            decision: Mutex::default(),
            tick_receipt: Mutex::default(),
            cancelled: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            repartition_key,
        }
    }
}

// The first source handle is never reused. The registry retains one exact response
// per unacknowledged migration, bounded by the number of live destination sessions.
pub(super) struct RepartitionReceipt {
    pub(super) request: Vec<u8>,
    pub(super) response: Vec<u8>,
}

impl RepartitionReceipt {
    pub(super) fn replay(&self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        if self.request != bytes {
            return Err("Conflicting repartition replay".into());
        }
        Ok(self.response.clone())
    }
}

impl Registry {
    // Using any destination handle proves the owner received the complete mapping.
    // This runs under the registry lock before removing or issuing a destination.
    pub(super) fn forget_repartition(&mut self, entry: &Entry) {
        if let Some(key) = entry.repartition_key {
            self.repartitions.remove(&key);
        }
    }
}
