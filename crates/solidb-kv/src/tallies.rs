//! Optional in-memory counts of projected values under a physical prefix.
//! A writer invalidates the view before the store can publish its batch.
//! Overlapping writers discard it rather than guessing their commit order.
use super::{Kv, KvCf};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

pub type Counts = HashMap<String, u64>;
pub const MAX_VALUES: usize = 4096;
pub const MAX_VALUE_BYTES: usize = 256;
type Project = fn(&[u8], &str) -> Result<Option<String>, ()>;

#[derive(Debug, Default)]
struct State {
    epoch: u64,
    writers: usize,
    counts: Option<Counts>,
}

#[derive(Debug)]
pub struct Tally {
    cf: String,
    prefix: Vec<u8>,
    end: Vec<u8>,
    pub field: String,
    project: Project,
    state: Mutex<State>,
}

impl Tally {
    /// A miss returns a ticket for publishing a snapshot scan.
    pub fn lookup(&self, value: &str) -> Result<u64, u64> {
        let state = self.state.lock().unwrap();
        match &state.counts {
            Some(m) if state.writers == 0 => Ok(m.get(value).copied().unwrap_or(0)),
            _ => Err(state.epoch),
        }
    }

    pub fn install(&self, epoch: u64, counts: Counts) {
        let mut s = self.state.lock().unwrap();
        if s.epoch == epoch && s.writers == 0 && counts.len() <= MAX_VALUES {
            s.counts = Some(counts);
        }
    }
}

pub(super) type Registry = OnceLock<RwLock<Vec<Weak<Tally>>>>;
impl Kv {
    pub fn register_tally(
        &self,
        cf: &KvCf<'_>,
        prefix: Vec<u8>,
        end: Vec<u8>,
        field: String,
        project: Project,
    ) -> Arc<Tally> {
        let tally = Arc::new(Tally {
            cf: cf.0.name().to_owned(),
            prefix,
            end,
            field,
            project,
            state: Mutex::default(),
        });
        let mut registry = self.tallies.get_or_init(Default::default).write().unwrap();
        registry.retain(|w| w.strong_count() > 0);
        registry.push(Arc::downgrade(&tally));
        tally
    }
}

struct Pending {
    tally: Arc<Tally>,
    keys: Option<HashSet<Vec<u8>>>,
}

#[derive(Default)]
pub(super) struct Changes(Vec<Pending>);

impl Changes {
    pub fn record(&mut self, cf: &KvCf<'_>, key: &[u8], end: Option<&[u8]>) {
        let Some(registry) = cf.1.get() else { return };
        for tally in registry.read().unwrap().iter().filter_map(Weak::upgrade) {
            if tally.cf != cf.0.name()
                || end.map_or_else(
                    || !key.starts_with(&tally.prefix),
                    |hi| hi <= tally.prefix.as_slice() || key >= tally.end.as_slice(),
                )
            {
                continue;
            }
            let pending = match self.0.iter_mut().find(|p| Arc::ptr_eq(&p.tally, &tally)) {
                Some(p) => p,
                None => {
                    self.0.push(Pending {
                        tally,
                        keys: Some(HashSet::new()),
                    });
                    self.0.last_mut().unwrap()
                }
            };
            if let Some(keys) = &mut pending.keys {
                if end.is_some() || keys.len() >= 65536 {
                    pending.keys = None;
                } else {
                    keys.insert(key.to_vec());
                }
            }
        }
    }

    pub fn append(&mut self, other: Self) {
        for p in other.0 {
            if let Some(prev) = self.0.iter_mut().find(|v| Arc::ptr_eq(&p.tally, &v.tally)) {
                match (&mut prev.keys, p.keys) {
                    (Some(a), Some(b)) if a.len() + b.len() <= 65536 => a.extend(b),
                    _ => prev.keys = None,
                }
            } else {
                self.0.push(p);
            }
        }
    }

    pub fn around<R>(self, db: &Kv, write: impl FnOnce() -> R) -> R {
        if self.0.is_empty() {
            return write();
        }
        let mut active = Vec::new();
        for p in self.0 {
            let epoch = {
                let mut s = p.tally.state.lock().unwrap();
                s.epoch = s.epoch.wrapping_add(1);
                s.writers += 1;
                if s.writers > 1 || p.keys.is_none() {
                    s.counts = None;
                }
                s.counts.as_ref().map(|_| s.epoch)
            };
            active.push((p, epoch));
        }
        let before = db.snapshot();
        let result = write();
        let after = db.snapshot();
        for (p, epoch) in active {
            let delta = epoch.and_then(|_| p.delta(db, before.as_ref()?, after.as_ref()?));
            let mut s = p.tally.state.lock().unwrap();
            s.writers -= 1;
            s.counts = match (s.counts.take(), delta) {
                (Some(mut m), Some(changes)) if Some(s.epoch) == epoch => {
                    let valid = changes.into_iter().all(|(k, change)| {
                        let Some(n) = m.get(&k).copied().unwrap_or(0).checked_add_signed(change)
                        else {
                            return false;
                        };
                        if n == 0 {
                            m.remove(&k);
                        } else {
                            m.insert(k, n);
                        }
                        true
                    });
                    (valid && m.len() <= MAX_VALUES).then_some(m)
                }
                _ => None,
            };
            s.epoch = s.epoch.wrapping_add(1);
        }
        result
    }
}

impl Pending {
    fn delta(
        &self,
        db: &Kv,
        before: &super::KvSnapshot<'_>,
        after: &super::KvSnapshot<'_>,
    ) -> Option<HashMap<String, i64>> {
        let cf = db.cf_handle(&self.tally.cf)?;
        let keys: Vec<_> = self.keys.as_ref()?.iter().collect();
        let mut changes = HashMap::new();
        for batch in keys.chunks(512) {
            for (snapshot, sign) in [(before, -1), (after, 1)] {
                for bytes in snapshot
                    .multi_get_cf(&cf, batch)
                    .ok()?
                    .into_iter()
                    .flatten()
                {
                    if let Some(v) = (self.tally.project)(&bytes, &self.tally.field).ok()? {
                        if v.len() > MAX_VALUE_BYTES {
                            return None;
                        }
                        *changes.entry(v).or_default() += sign;
                        if changes.len() > MAX_VALUES * 2 {
                            return None;
                        }
                    }
                }
            }
        }
        Some(changes)
    }
}
