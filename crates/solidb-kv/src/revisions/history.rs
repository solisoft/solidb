//! Optional, engine-local history. A batch that cannot be described in
//! full becomes a gap. Never serve a suffix of a transaction as a delta.
use super::{Kv, Revision, DOC_PREFIX, SHARED_CF};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
pub struct CollectionChanges {
    pub revision: String,
    pub inserted: Vec<String>,
    pub updated: Vec<String>,
    pub deleted: Vec<String>,
    pub reset_required: bool,
}

struct Event {
    generation: u64,
    key: String,
    before: bool,
    after: bool,
}

#[derive(Default)]
pub(super) struct History(VecDeque<Event>);

impl Revision {
    fn changes(&self, since: &str) -> CollectionChanges {
        let mut out = CollectionChanges {
            revision: self.token(),
            ..Default::default()
        };
        if since == out.revision {
            return out;
        }
        out.reset_required = true;
        let Some(history) = &self.history else {
            return out;
        };
        if since.len() != out.revision.len() {
            return out;
        }
        let Some((prefix, seq)) = since.split_once('-') else {
            return out;
        };
        if prefix != &out.revision[..32]
            || seq.len() != 16
            || !seq
                .bytes()
                .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
        {
            return out;
        }
        let Ok(start) = u64::from_str_radix(seq, 16) else {
            return out;
        };
        if start >= self.generation.load(Ordering::Relaxed)
            || history
                .0
                .front()
                .is_none_or(|first| first.generation > start + 1)
        {
            return out;
        }
        // Walk only the requested suffix. Each key gets its earliest
        // pre-image and final existence, irrespective of intermediate puts.
        let mut net = BTreeMap::new();
        for change in history.0.iter().rev().take_while(|e| e.generation > start) {
            net.entry(&change.key)
                .or_insert((change.before, change.after))
                .0 = change.before;
        }
        for (key, pair) in net {
            match pair {
                (false, true) => out.inserted.push(key.clone()),
                (true, true) => out.updated.push(key.clone()),
                (true, false) => out.deleted.push(key.clone()),
                (false, false) => {}
            }
        }
        out.reset_required = false;
        out
    }
}

impl Kv {
    /// Configure at startup. Changing the limit invalidates issued tokens
    /// so no caller can bridge a period in which changes were not tracked.
    pub fn set_change_history_limit(&self, limit: usize) {
        let mut registry = self.revisions.write();
        if self.change_limit.swap(limit, Ordering::Relaxed) != limit {
            registry.clear();
        }
    }

    /// Check authorization while publication is excluded, before reading keys.
    /// The caller can distinguish disabled history from an expired token.
    pub fn collection_changes<E>(
        &self,
        id: u64,
        since: &str,
        authorize: impl FnOnce() -> Result<(), E>,
    ) -> Result<Option<CollectionChanges>, E> {
        self.read_revision(id, |rev| {
            authorize()?;
            Ok((self.change_limit.load(Ordering::Relaxed) > 0).then(|| rev.changes(since)))
        })
    }
}

// Bounded by the configured number of document operations per batch.
// Capture owns the keys because the engine consumes its write batch.
#[derive(Default)]
pub(super) enum Capture {
    #[default]
    Empty,
    Gap,
    Keys(Box<Keys>),
}

pub(super) struct Keys {
    limit: usize,
    entries: Vec<(u64, String, bool)>,
}

impl Capture {
    #[inline]
    pub(super) fn record(&mut self, config: &AtomicUsize, id: u64, key: &[u8], put: bool) {
        if matches!(self, Self::Gap) {
            return;
        }
        if matches!(self, Self::Empty) {
            let limit = config.load(Ordering::Relaxed);
            if limit == 0 {
                *self = Self::Gap;
                return;
            }
            *self = Self::Keys(Box::new(Keys {
                limit,
                entries: Vec::new(),
            }));
        }
        if let Self::Keys(keys) = self {
            if keys.entries.len() < keys.limit && key.len() <= 1024 {
                if let Ok(key) = std::str::from_utf8(key) {
                    keys.entries.push((id, key.to_owned(), put));
                    return;
                }
            }
            *self = Self::Gap;
        }
    }

    pub(super) fn append(&mut self, other: Self) {
        match (&mut *self, other) {
            (_, Self::Empty) | (Self::Gap, _) => {}
            (Self::Empty, other) => *self = other,
            (Self::Keys(a), Self::Keys(b)) if b.entries.len() <= a.limit - a.entries.len() => {
                a.entries.extend(b.entries)
            }
            _ => *self = Self::Gap,
        }
    }

    pub(super) fn publish<T, E>(
        self,
        db: &Kv,
        limit: usize,
        mut watched: Vec<(u64, &parking_lot::RwLock<Revision>)>,
        write: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        // Exclude other publishers between the before-image and the write.
        // Lock all watched keyspaces in the same order across transactions.
        watched.sort_unstable_by_key(|&(id, _)| id);
        let mut guards: Vec<_> = watched.into_iter().map(|(id, r)| (id, r.write())).collect();
        let mut keys = BTreeMap::new();
        if let Self::Keys(capture) = self {
            if capture.entries.len() <= limit {
                for (id, key, put) in capture.entries {
                    keys.entry(id)
                        .or_insert_with(BTreeMap::new)
                        .insert(key, put);
                }
            }
        }
        let cf = db.cf_handle(SHARED_CF);
        let events = guards
            .iter()
            .map(|(id, _)| {
                let cf = cf.as_ref()?;
                keys.remove(id)?
                    .into_iter()
                    .map(|(key, after)| {
                        let physical = [
                            id.to_be_bytes().as_slice(),
                            DOC_PREFIX.as_bytes(),
                            key.as_bytes(),
                        ]
                        .concat();
                        let before = db.get_pinned_cf(cf, physical).ok()?.is_some();
                        Some(Event {
                            generation: 0,
                            key,
                            before,
                            after,
                        })
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .collect::<Vec<_>>();
        let result = write();
        for ((_, guard), events) in guards.iter_mut().zip(events) {
            let rev = &mut **guard;
            let generation = rev.generation.get_mut();
            *generation = generation.saturating_add(1);
            let Some(events) = events.filter(|_| result.is_ok()) else {
                rev.history = None;
                continue;
            };
            let history = &mut rev.history.get_or_insert_with(Default::default).0;
            while history.len() + events.len() > limit {
                let oldest = history[0].generation;
                while history.front().is_some_and(|e| e.generation == oldest) {
                    history.pop_front();
                }
            }
            history.extend(events.into_iter().map(|e| Event {
                generation: *generation,
                ..e
            }));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KvBatch;

    fn changes(db: &Kv, id: u64, since: &str) -> CollectionChanges {
        db.collection_changes(id, since, || Ok::<(), ()>(()))
            .unwrap()
            .unwrap()
    }

    fn key(id: u64, s: &str) -> Vec<u8> {
        [id.to_be_bytes().as_slice(), b"doc:", s.as_bytes()].concat()
    }

    #[test]
    fn prebuilt_batches_and_failures_never_leave_a_partial_history() {
        let d = tempfile::tempdir().unwrap();
        let db = crate::open(d.path(), &[SHARED_CF]).unwrap();
        let cf = db.cf_handle(SHARED_CF).unwrap();
        let mut batch = KvBatch::default();
        batch.put_cf(&cf, key(1, "a"), b"1");
        db.set_change_history_limit(10);
        let before = db.with_revision(1, |r| r);
        batch.put_cf(&cf, key(1, "b"), b"1");
        db.write(batch).unwrap();
        let initial = changes(&db, 1, &before);
        assert!(initial.reset_required && initial.inserted.is_empty());
        let mut bad = super::super::Changes::default();
        bad.record(&cf, &key(1, "a"), false);
        assert!(bad.around(&db, || Err::<(), _>("ambiguous")).is_err());
        assert!(changes(&db, 1, &initial.revision).reset_required);
    }

    #[test]
    fn concurrent_appends_are_atomic_and_lock_keyspaces_in_order() {
        let d = tempfile::tempdir().unwrap();
        let db = crate::open(d.path(), &[SHARED_CF]).unwrap();
        db.set_change_history_limit(1000);
        let start = db.with_revision(1, |r| r);
        let other = db.with_revision(2, |r| r);
        let kv = &db;
        std::thread::scope(|s| {
            for n in 0..4 {
                s.spawn(move || {
                    let cf = kv.cf_handle(SHARED_CF).unwrap();
                    for i in 0..25 {
                        let mut batch = KvBatch::default();
                        for id in if n % 2 == 0 { [1, 2] } else { [2, 1] } {
                            let mut part = KvBatch::default();
                            part.put_cf(&cf, key(id, &format!("{n}-{i}")), b"1");
                            part.put_cf(&cf, key(id, "shared"), b"2");
                            part.delete_cf(&cf, key(id, "shared"));
                            part.put_cf(&cf, key(id, "shared"), b"3");
                            batch.append(part).ok().unwrap();
                        }
                        kv.write_unsynced(batch).unwrap();
                    }
                });
            }
        });
        let result = changes(&db, 1, &start);
        assert!(!result.reset_required);
        assert_eq!(result.inserted.len(), 101);
        assert_eq!(result.inserted, changes(&db, 2, &other).inserted);
        assert!(result.updated.is_empty() && result.deleted.is_empty());
    }
}
