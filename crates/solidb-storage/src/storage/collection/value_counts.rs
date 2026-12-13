//! Optional, disposable counts of string values. No storage format change.
use super::Collection;
use crate::error::DbResult;
use crate::storage::keyspace::KsDbExt;
use crate::storage::kv::tallies::{Counts, MAX_VALUES, MAX_VALUE_BYTES};
use crate::storage::serializer::deserialize_doc_projected;
use std::sync::OnceLock;

fn project(bytes: &[u8], field: &str) -> Result<Option<String>, ()> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let doc = deserialize_doc_projected(bytes, &[field.to_owned()]).map_err(|_| ())?;
    Ok(doc.get(field).and_then(|v| v.as_str()).map(str::to_owned))
}

impl Collection {
    pub(super) fn configure_counts(&self) {
        static CONFIG: OnceLock<String> = OnceLock::new();
        let config =
            CONFIG.get_or_init(|| std::env::var("SOLIDB_COUNT_FIELDS").unwrap_or_default());
        if config.is_empty() {
            return;
        }
        for item in config.split(',') {
            if let Some((collection, field)) = item.trim().split_once('.') {
                if (collection == self.name
                    || self
                        .name
                        .split_once(':')
                        .is_some_and(|(_, name)| name == collection))
                    && !field.is_empty()
                    && !field.starts_with('_')
                    && field
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    self.enable_counts(field);
                    break;
                }
            }
        }
    }

    fn enable_counts(&self, field: &str) {
        let Some(cf) = self.ks.handle(&self.db) else {
            return;
        };
        self.ks.state().tally.get_or_init(|| {
            let tally = self.db.register_tally(
                &cf.cf,
                cf.key(b"doc:"),
                cf.key(b"doc;"),
                field.to_owned(),
                project,
            );
            // Certify emptiness from the store. A cached row count may lag.
            let epoch = tally.lookup("").unwrap_err();
            let mut empty = true;
            if self
                .db
                .for_each_ks(&cf, b"doc:", b"doc;", 0, None, |_, _| {
                    empty = false;
                    false
                })
                .is_ok()
                && empty
            {
                tally.install(epoch, Counts::new());
            }
            tally
        });
    }

    /// The caller checks policy, staged writes, source and predicate shape.
    pub fn count_string_value(
        &self,
        field: &str,
        value: &str,
        mut check: impl FnMut() -> DbResult<()>,
    ) -> DbResult<Option<u64>> {
        let Some(tally) = self.ks.state().tally.get().filter(|t| t.field == field) else {
            return Ok(None);
        };
        let cf = self.live_cf()?;
        self.note_range_read();
        check()?;
        let epoch = match tally.lookup(value) {
            Ok(n) => return Ok(Some(n)),
            Err(e) => e,
        };
        let Some(snapshot) = self.scan_snapshot() else {
            return Ok(None);
        };
        let mut counts = Counts::new();
        let mut rows = 0usize;
        let mut error = None;
        let mut eligible = true;
        self.db.for_each_ks(
            &cf,
            b"doc:",
            b"doc;",
            256 * 1024,
            Some(&snapshot),
            |_, v| {
                rows += 1;
                if rows.is_multiple_of(4096) {
                    if let Err(e) = check() {
                        error = Some(e);
                        return false;
                    }
                }
                match project(v, field) {
                    Ok(Some(s)) if s.len() <= MAX_VALUE_BYTES => {
                        *counts.entry(s).or_default() += 1;
                        eligible = counts.len() <= MAX_VALUES;
                    }
                    Ok(None) => {}
                    _ => eligible = false,
                }
                eligible
            },
        )?;
        if let Some(e) = error {
            return Err(e);
        }
        if !eligible {
            return Ok(None);
        }
        check()?;
        let n = counts.get(value).copied().unwrap_or_default();
        tally.install(epoch, counts);
        Ok(Some(n))
    }
}

#[cfg(test)]
mod tests {
    use crate::storage::StorageEngine;
    use serde_json::json;

    #[test]
    fn counts_track_changes_and_rebuild_from_one_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let db = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        db.create_collection("events".into(), None).unwrap();
        let c = db.get_collection("events").unwrap();
        c.enable_counts("tenant");
        let tally = c.ks.state().tally.get().unwrap();
        let count = |v: &str| {
            c.count_string_value("tenant", v, || Ok(()))
                .unwrap()
                .unwrap()
        };
        c.insert_batch(vec![
            json!({"_key":"x","tenant":"a"}),
            json!({"_key":"y","tenant":"b"}),
            json!({"_key":"z","tenant":null}),
        ])
        .unwrap();
        assert_eq!(tally.lookup("a"), Ok(1));
        assert!(c.insert(json!({"_key":"x","tenant":"b"})).is_err());
        assert_eq!(count("b"), 1);
        c.update_batch(&[
            ("x".into(), json!({"tenant":"b"})),
            ("z".into(), json!({"tenant":"b"})),
        ])
        .unwrap();
        assert_eq!(tally.lookup("b"), Ok(3));
        assert_eq!(count("a"), 0);
        c.delete("x").unwrap();
        assert_eq!(tally.lookup("b"), Ok(2));
        c.truncate().unwrap();
        assert_eq!(count("b"), 0);
        c.insert(json!({"tenant":"a"})).unwrap();
        assert_eq!(count("a"), 1);
    }

    #[test]
    fn concurrent_changes_do_not_publish_old_counts() {
        let dir = tempfile::tempdir().unwrap();
        let db = StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        db.create_collection("records".into(), None).unwrap();
        let c = db.get_collection("records").unwrap();
        c.insert(json!({"_key":"old","tenant":"a"})).unwrap();
        c.enable_counts("tenant");
        let old = c.ks.state().tally.get().unwrap().lookup("a").unwrap_err();
        std::thread::scope(|scope| {
            for n in 0..4 {
                let c = c.clone();
                scope.spawn(move || {
                    for i in 0..25 {
                        c.insert(json!({"_key":format!("k{n}_{i}"),"tenant":"a"}))
                            .unwrap();
                    }
                });
            }
        });
        c.ks.state()
            .tally
            .get()
            .unwrap()
            .install(old, Default::default());
        assert_eq!(
            c.count_string_value("tenant", "a", || Ok(())).unwrap(),
            Some(101)
        );
        assert_eq!(c.ks.state().tally.get().unwrap().lookup("a"), Ok(101));
    }
}
