//! Pure-Rust in-memory [`Kv`] backend for `wasm32-unknown-unknown` and
//! embedded/test builds (`--no-default-features --features engine-memory`).

use std::collections::{BTreeMap, HashMap};
use std::marker::PhantomData;
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::RwLock;

use super::{
    revisions, tallies, Direction, IterMode, KvError, KvMemory, KvReadOptions, KvWriteOptions,
};

/// Which engine backs a [`Kv`] instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineKind {
    Memory,
}

impl EngineKind {
    pub fn as_str(self) -> &'static str {
        "memory"
    }
}

/// Open (or create) an in-memory database, pre-creating `required` column families.
pub fn open(_path: &Path, required: &[&str]) -> Result<Kv, KvError> {
    let kv = Kv::new();
    for name in required {
        kv.create_cf(name)?;
    }
    Ok(kv)
}

/// Open (or create) an in-memory replication log database.
pub fn open_sync_log(_path: &Path) -> Result<Kv, KvError> {
    Ok(Kv::new())
}

/// A value read without copying it out of the store (`Bytes` is ref-counted).
pub struct KvPinned<'a>(Bytes, PhantomData<&'a ()>);

impl Deref for KvPinned<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl AsRef<[u8]> for KvPinned<'_> {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

type CfMap = BTreeMap<Vec<u8>, Bytes>;

#[derive(Default)]
struct Inner {
    cfs: HashMap<String, CfMap>,
}

/// Pure-Rust in-memory storage engine matching the `solistore`-backed [`Kv`] API.
pub struct Kv {
    pub(crate) revisions: revisions::Registry,
    pub(crate) change_limit: std::sync::atomic::AtomicUsize,
    pub(crate) tallies: tallies::Registry,
    inner: Arc<RwLock<Inner>>,
}

impl Default for Kv {
    fn default() -> Self {
        Self::new()
    }
}

impl Kv {
    pub fn new() -> Self {
        let mut inner = Inner::default();
        inner.cfs.insert("default".to_string(), BTreeMap::new());
        Self {
            revisions: Default::default(),
            change_limit: Default::default(),
            tallies: Default::default(),
            inner: Arc::new(RwLock::new(inner)),
        }
    }

    pub fn engine_kind(&self) -> EngineKind {
        EngineKind::Memory
    }

    pub fn cf_handle(&self, name: &str) -> Option<KvCf<'_>> {
        if self.inner.read().cfs.contains_key(name) {
            Some(KvCf(name.to_string(), &self.tallies, &self.change_limit))
        } else {
            None
        }
    }

    pub fn default_cf(&self) -> KvCf<'_> {
        KvCf("default".to_string(), &self.tallies, &self.change_limit)
    }

    pub fn cf_names(&self) -> Vec<String> {
        self.inner.read().cfs.keys().cloned().collect()
    }

    pub fn get<K: AsRef<[u8]>>(&self, key: K) -> Result<Option<Vec<u8>>, KvError> {
        self.get_cf(&self.default_cf(), key)
    }

    pub fn get_cf<K: AsRef<[u8]>>(&self, cf: &KvCf, key: K) -> Result<Option<Vec<u8>>, KvError> {
        let inner = self.inner.read();
        let Some(map) = inner.cfs.get(&cf.0) else {
            return Err(KvError::new(format!("column family '{}' not found", cf.0)));
        };
        Ok(map.get(key.as_ref()).map(|v| v.to_vec()))
    }

    pub fn get_pinned_cf<K: AsRef<[u8]>>(
        &self,
        cf: &KvCf,
        key: K,
    ) -> Result<Option<KvPinned<'_>>, KvError> {
        let inner = self.inner.read();
        let Some(map) = inner.cfs.get(&cf.0) else {
            return Err(KvError::new(format!("column family '{}' not found", cf.0)));
        };
        Ok(map
            .get(key.as_ref())
            .cloned()
            .map(|v| KvPinned(v, PhantomData)))
    }

    pub fn multi_get_pinned_cf<K: AsRef<[u8]>>(
        &self,
        cf: &KvCf,
        keys: &[K],
    ) -> Vec<Result<Option<KvPinned<'_>>, KvError>> {
        let inner = self.inner.read();
        let Some(map) = inner.cfs.get(&cf.0) else {
            let err = KvError::new(format!("column family '{}' not found", cf.0));
            return keys.iter().map(|_| Err(err.clone())).collect();
        };
        keys.iter()
            .map(|k| {
                Ok(map
                    .get(k.as_ref())
                    .cloned()
                    .map(|v| KvPinned(v, PhantomData)))
            })
            .collect()
    }

    pub fn multi_get_cf<'c, 'h: 'c, K: AsRef<[u8]>>(
        &self,
        keys: impl IntoIterator<Item = (&'c KvCf<'h>, K)>,
    ) -> Vec<Result<Option<Vec<u8>>, KvError>> {
        let inner = self.inner.read();
        keys.into_iter()
            .map(|(cf, k)| {
                let map = inner
                    .cfs
                    .get(&cf.0)
                    .ok_or_else(|| KvError::new(format!("column family '{}' not found", cf.0)))?;
                Ok(map.get(k.as_ref()).map(|v| v.to_vec()))
            })
            .collect()
    }

    pub fn put<K: AsRef<[u8]>, V: AsRef<[u8]>>(&self, key: K, value: V) -> Result<(), KvError> {
        self.put_cf(&self.default_cf(), key, value)
    }

    pub fn put_cf<K: AsRef<[u8]>, V: AsRef<[u8]>>(
        &self,
        cf: &KvCf,
        key: K,
        value: V,
    ) -> Result<(), KvError> {
        self.put_cf_opt(cf, key, value, &KvWriteOptions::default())
    }

    pub fn put_cf_opt<K: AsRef<[u8]>, V: AsRef<[u8]>>(
        &self,
        cf: &KvCf,
        key: K,
        value: V,
        _opts: &KvWriteOptions,
    ) -> Result<(), KvError> {
        let mut inner = self.inner.write();
        let map = inner
            .cfs
            .get_mut(&cf.0)
            .ok_or_else(|| KvError::new(format!("column family '{}' not found", cf.0)))?;
        map.insert(
            key.as_ref().to_vec(),
            Bytes::copy_from_slice(value.as_ref()),
        );
        Ok(())
    }

    pub fn delete<K: AsRef<[u8]>>(&self, key: K) -> Result<(), KvError> {
        self.delete_cf(&self.default_cf(), key)
    }

    pub fn delete_cf<K: AsRef<[u8]>>(&self, cf: &KvCf, key: K) -> Result<(), KvError> {
        let mut inner = self.inner.write();
        let map = inner
            .cfs
            .get_mut(&cf.0)
            .ok_or_else(|| KvError::new(format!("column family '{}' not found", cf.0)))?;
        map.remove(key.as_ref());
        Ok(())
    }

    pub fn write(&self, batch: KvBatch) -> Result<(), KvError> {
        self.write_opt(batch, &KvWriteOptions::default())
    }

    pub fn write_opt(&self, batch: KvBatch, _opts: &KvWriteOptions) -> Result<(), KvError> {
        let mut inner = self.inner.write();
        for op in batch.ops {
            match op {
                BatchOp::Put(cf, k, v) => {
                    let map = inner
                        .cfs
                        .get_mut(&cf)
                        .ok_or_else(|| KvError::new(format!("column family '{cf}' not found")))?;
                    map.insert(k, v);
                }
                BatchOp::Delete(cf, k) => {
                    let map = inner
                        .cfs
                        .get_mut(&cf)
                        .ok_or_else(|| KvError::new(format!("column family '{cf}' not found")))?;
                    map.remove(&k);
                }
                BatchOp::DeleteRange(cf, from, to) => {
                    let map = inner
                        .cfs
                        .get_mut(&cf)
                        .ok_or_else(|| KvError::new(format!("column family '{cf}' not found")))?;
                    let keys: Vec<Vec<u8>> = map.range(from..to).map(|(k, _)| k.clone()).collect();
                    for k in keys {
                        map.remove(&k);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn write_unsynced(&self, batch: KvBatch) -> Result<(), KvError> {
        self.write(batch)
    }

    pub fn iterator(&self, mode: IterMode) -> KvIter<'_> {
        self.iterator_cf(&self.default_cf(), mode)
    }

    pub fn prefix_iterator<P: AsRef<[u8]>>(&self, prefix: P) -> KvIter<'_> {
        self.prefix_iterator_cf(&self.default_cf(), prefix)
    }

    pub fn iterator_cf(&self, cf: &KvCf, mode: IterMode) -> KvIter<'_> {
        self.iterator_cf_opt(cf, KvReadOptions::default(), mode)
    }

    pub fn iterator_cf_opt<'a>(
        &'a self,
        cf: &KvCf<'_>,
        opts: KvReadOptions,
        mode: IterMode,
    ) -> KvIter<'a> {
        self.iterator_cf_opt_at(cf, opts, mode, None)
    }

    pub fn iterator_cf_opt_at<'a>(
        &'a self,
        cf: &KvCf<'_>,
        opts: KvReadOptions,
        mode: IterMode,
        snapshot: Option<&KvSnapshot<'_>>,
    ) -> KvIter<'a> {
        let mut items: Vec<(Bytes, Bytes)> = if let Some(snap) = snapshot {
            let Some(map) = snap.0.get(&cf.0) else {
                return KvIter(
                    Err(KvError::new(format!("column family '{}' not found", cf.0))),
                    PhantomData,
                );
            };
            map.iter()
                .filter(|(k, _)| {
                    let kb = k.as_slice();
                    if let Some(ref lo) = opts.lower {
                        if kb < lo.as_slice() {
                            return false;
                        }
                    }
                    if let Some(ref hi) = opts.upper {
                        if kb >= hi.as_slice() {
                            return false;
                        }
                    }
                    true
                })
                .map(|(k, v)| (Bytes::copy_from_slice(k), v.clone()))
                .collect()
        } else {
            let inner = self.inner.read();
            let Some(map) = inner.cfs.get(&cf.0) else {
                return KvIter(
                    Err(KvError::new(format!("column family '{}' not found", cf.0))),
                    PhantomData,
                );
            };
            map.iter()
                .filter(|(k, _)| {
                    let kb = k.as_slice();
                    if let Some(ref lo) = opts.lower {
                        if kb < lo.as_slice() {
                            return false;
                        }
                    }
                    if let Some(ref hi) = opts.upper {
                        if kb >= hi.as_slice() {
                            return false;
                        }
                    }
                    true
                })
                .map(|(k, v)| (Bytes::copy_from_slice(k), v.clone()))
                .collect()
        };
        match mode {
            IterMode::Start => {}
            IterMode::End => items.reverse(),
            IterMode::From(key, Direction::Forward) => {
                items.retain(|(k, _)| k.as_ref() >= key);
            }
            IterMode::From(key, Direction::Reverse) => {
                items.retain(|(k, _)| k.as_ref() <= key);
                items.reverse();
            }
        }
        KvIter(Ok(items.into_iter()), PhantomData)
    }

    pub fn for_each_cf_opt(
        &self,
        cf: &KvCf<'_>,
        opts: KvReadOptions,
        start: &[u8],
        snapshot: Option<&KvSnapshot<'_>>,
        mut f: impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<(), KvError> {
        let mode = IterMode::From(start, Direction::Forward);
        for item in self.iterator_cf_opt_at(cf, opts, mode, snapshot) {
            let (k, v) = item?;
            if !f(&k, &v) {
                break;
            }
        }
        Ok(())
    }

    pub fn prefix_iterator_cf<'a, P: AsRef<[u8]>>(&'a self, cf: &KvCf, prefix: P) -> KvIter<'a> {
        let p = prefix.as_ref();
        let inner = self.inner.read();
        let Some(map) = inner.cfs.get(&cf.0) else {
            return KvIter(
                Err(KvError::new(format!("column family '{}' not found", cf.0))),
                PhantomData,
            );
        };
        let items: Vec<(Bytes, Bytes)> = map
            .iter()
            .filter(|(k, _)| k.starts_with(p))
            .map(|(k, v)| (Bytes::copy_from_slice(k), v.clone()))
            .collect();
        KvIter(Ok(items.into_iter()), PhantomData)
    }

    pub fn compact_range<S: AsRef<[u8]>, E: AsRef<[u8]>>(
        &self,
        _start: Option<S>,
        _end: Option<E>,
    ) {
    }

    pub fn compact_range_cf<S: AsRef<[u8]>, E: AsRef<[u8]>>(
        &self,
        _cf: &KvCf,
        _start: Option<S>,
        _end: Option<E>,
    ) {
    }

    pub fn approximate_size_cf(&self, _cf: &KvCf, _start: &[u8], _end: &[u8]) -> u64 {
        0
    }

    pub fn approximate_sizes_cf(&self, _cf: &KvCf, ranges: &[(Vec<u8>, Vec<u8>)]) -> Vec<u64> {
        vec![0; ranges.len()]
    }

    pub fn supports_snapshot(&self) -> bool {
        true
    }

    pub fn snapshot(&self) -> Option<KvSnapshot<'_>> {
        Some(KvSnapshot(
            Arc::new(self.inner.read().cfs.clone()),
            PhantomData,
        ))
    }

    pub fn split_points_cf(
        &self,
        _cf: &KvCf,
        _lo: &[u8],
        _hi: &[u8],
        _n: usize,
        _snapshot: Option<&KvSnapshot<'_>>,
    ) -> Option<Vec<Vec<u8>>> {
        None
    }

    pub fn sync_wal(&self) -> Result<(), KvError> {
        Ok(())
    }

    pub fn syncs_every_write(&self) -> bool {
        true
    }

    pub fn flush(&self) -> Result<(), KvError> {
        Ok(())
    }

    pub fn flush_cf(&self, _cf: &KvCf) -> Result<(), KvError> {
        Ok(())
    }

    pub fn drop_cf(&self, name: &str) -> Result<(), KvError> {
        self.inner.write().cfs.remove(name);
        Ok(())
    }

    pub fn create_cf(&self, name: &str) -> Result<(), KvError> {
        self.inner.write().cfs.entry(name.to_string()).or_default();
        Ok(())
    }

    pub fn memory(&self, _cfs: &[String]) -> KvMemory {
        KvMemory::default()
    }

    pub fn engine_counters(&self) -> Vec<(&'static str, &'static str, u64)> {
        Vec::new()
    }

    pub fn checkpoint(&self, _target: &Path) -> Result<(), KvError> {
        Err(KvError::new(
            "checkpoint is not supported on in-memory engine",
        ))
    }
}

/// A point-in-time snapshot of the in-memory store.
pub struct KvSnapshot<'a>(Arc<HashMap<String, CfMap>>, PhantomData<&'a ()>);

impl KvSnapshot<'_> {
    pub fn multi_get_cf<K: AsRef<[u8]>>(
        &self,
        cf: &KvCf<'_>,
        keys: &[K],
    ) -> Result<Vec<Option<Bytes>>, KvError> {
        let map = self
            .0
            .get(&cf.0)
            .ok_or_else(|| KvError::new(format!("column family '{}' not found", cf.0)))?;
        Ok(keys.iter().map(|k| map.get(k.as_ref()).cloned()).collect())
    }
}

/// A handle on one column family.
pub struct KvCf<'a>(
    pub(crate) String,
    pub(crate) &'a tallies::Registry,
    pub(crate) &'a std::sync::atomic::AtomicUsize,
);

impl KvCf<'_> {
    pub(crate) fn name(&self) -> &str {
        &self.0
    }
}

enum BatchOp {
    Put(String, Vec<u8>, Bytes),
    Delete(String, Vec<u8>),
    DeleteRange(String, Vec<u8>, Vec<u8>),
}

/// Writes applied atomically by [`Kv::write`].
#[derive(Default)]
pub struct KvBatch {
    ops: Vec<BatchOp>,
    bytes: usize,
    tallies: tallies::Changes,
    revisions: revisions::Changes,
}

impl KvBatch {
    pub fn append(&mut self, mut other: KvBatch) -> Result<(), KvBatch> {
        self.bytes += other.bytes;
        self.ops.append(&mut other.ops);
        self.tallies.append(other.tallies);
        self.revisions.append(other.revisions);
        Ok(())
    }

    pub fn put_cf<K: AsRef<[u8]>, V: AsRef<[u8]>>(&mut self, cf: &KvCf, key: K, value: V) {
        self.revisions.record(cf, key.as_ref(), true);
        self.tallies.record(cf, key.as_ref(), None);
        let k = key.as_ref().to_vec();
        let v = Bytes::copy_from_slice(value.as_ref());
        self.bytes += k.len() + v.len();
        self.ops.push(BatchOp::Put(cf.0.clone(), k, v));
    }

    pub fn delete_cf<K: AsRef<[u8]>>(&mut self, cf: &KvCf, key: K) {
        self.revisions.record(cf, key.as_ref(), false);
        self.tallies.record(cf, key.as_ref(), None);
        let k = key.as_ref().to_vec();
        self.bytes += k.len();
        self.ops.push(BatchOp::Delete(cf.0.clone(), k));
    }

    pub fn delete_range_cf<K: AsRef<[u8]>>(&mut self, cf: &KvCf, from: K, to: K) {
        self.revisions.range(cf, from.as_ref(), to.as_ref());
        self.tallies.record(cf, from.as_ref(), Some(to.as_ref()));
        let f = from.as_ref().to_vec();
        let t = to.as_ref().to_vec();
        self.bytes += f.len() + t.len();
        self.ops.push(BatchOp::DeleteRange(cf.0.clone(), f, t));
    }

    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn size_in_bytes(&self) -> usize {
        self.bytes
    }
}

/// Iterator over one column family.
pub struct KvIter<'a>(
    Result<std::vec::IntoIter<(Bytes, Bytes)>, KvError>,
    PhantomData<&'a ()>,
);

impl Iterator for KvIter<'_> {
    type Item = Result<(Bytes, Bytes), KvError>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            Ok(it) => it.next().map(Ok),
            Err(e) => {
                let err = e.clone();
                self.0 = Ok(Vec::new().into_iter());
                Some(Err(err))
            }
        }
    }
}
