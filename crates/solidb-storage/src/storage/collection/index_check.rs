//! Checking an index against the documents it is supposed to describe.
//!
//! Every write keeps a document and its index entries in one batch, so on
//! the node that wrote they agree. They can stop agreeing where a write did
//! not go through that path's checks: a replicated write is applied without
//! them, so two nodes can each accept the same unique value; a migration or
//! a restore can leave entries behind. [`Collection::check_indexes`] reads
//! everything and says what it found. It changes nothing:
//! `rebuild_all_indexes` repairs entries, and a duplicated unique value is
//! the application's to settle.

use super::*;
use crate::error::{DbError, DbResult};
use crate::storage::index::extract_field_value;
use crate::storage::kv::{Direction, IterMode};
use std::collections::{HashMap, HashSet};
use std::hash::Hasher;

/// Findings listed per kind and per index.
const SAMPLE: usize = 20;

/// A count, and the first cases found.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Finding {
    pub count: usize,
    pub sample: Vec<Value>,
}

impl Finding {
    fn add(&mut self, case: impl FnOnce() -> Value) {
        self.count += 1;
        if self.sample.len() < SAMPLE {
            self.sample.push(case());
        }
    }
}

/// One index compared with the collection's documents.
#[derive(Debug, Clone, serde::Serialize)]
pub struct IndexCheck {
    pub name: String,
    /// The index's kind as its definition names it ("Hash", "Persistent",
    /// "Vector", "TTL"…), and "Geo" for a geo index.
    pub index_type: String,
    pub fields: Vec<String>,
    pub unique: bool,
    /// Entries stored for the index.
    pub entries: usize,
    /// Entries the documents should have and that are not stored:
    /// `{"_key", "values"}`. A read through the index misses these
    /// documents.
    pub missing: Finding,
    /// Entries stored that no document accounts for: `{"_key"}`, the
    /// document the entry names (gone, or holding another value now).
    pub stale: Finding,
    /// Unique indexes only: values held by more than one document:
    /// `{"values", "keys"}` (the first two documents found).
    pub duplicates: Finding,
    /// Vector indexes generated from text only: documents holding a text
    /// and no vector yet, each marked as awaiting its embedding. Not a
    /// fault: the embedding worker fills them in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub awaiting_embedding: Option<usize>,
}

impl IndexCheck {
    /// Whether the index describes its documents exactly.
    pub fn is_consistent(&self) -> bool {
        self.missing.count == 0 && self.stale.count == 0 && self.duplicates.count == 0
    }
}

/// What [`Collection::check_indexes`] found.
#[derive(Debug, Clone, serde::Serialize)]
pub struct IndexReport {
    pub documents: usize,
    pub consistent: bool,
    pub indexes: Vec<IndexCheck>,
    /// Indexes this does not read. Empty since every vector index is read
    /// (card #1223); kept for the clients that look at it.
    pub not_checked: Vec<String>,
}

/// An index kind as it is written in JSON.
fn kind_name(kind: &IndexType) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{kind:?}"))
}

fn hash(bytes: &[u8]) -> u64 {
    let mut hasher = seahash::SeaHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

/// What one index needs while the documents are read.
struct Expected {
    /// Hashes of the entry keys the documents call for.
    entries: HashSet<u64>,
    /// Unique indexes: hash of a value -> the first document holding it.
    holders: HashMap<u64, String>,
}

impl Collection {
    /// Compare every regular index (hash, persistent, trigram, bloom,
    /// cuckoo), every geo, TTL and fulltext index and every plain vector
    /// index with the documents. Reads the whole collection, twice when
    /// an entry is missing, and every index entry: for an operator, not for
    /// a request path. Writes running meanwhile can show up as findings.
    pub fn check_indexes(&self) -> DbResult<IndexReport> {
        let meta = self.index_meta().unwrap_or_default();
        let cf = self.live_cf()?;
        let mut checks: Vec<IndexCheck> = meta
            .indexes
            .iter()
            .map(|index| IndexCheck {
                name: index.name.clone(),
                index_type: kind_name(&index.index_type),
                fields: index.fields.clone(),
                unique: index.unique,
                entries: 0,
                missing: Finding::default(),
                stale: Finding::default(),
                duplicates: Finding::default(),
                awaiting_embedding: None,
            })
            .collect();
        let mut expected: Vec<Expected> = meta
            .indexes
            .iter()
            .map(|_| Expected {
                entries: HashSet::new(),
                holders: HashMap::new(),
            })
            .collect();

        // What the documents call for.
        let documents = self.for_each_value(None, |doc| {
            let Some(doc_key) = doc.get("_key").and_then(Value::as_str) else {
                return Ok(());
            };
            for ((index, want), check) in meta.indexes.iter().zip(&mut expected).zip(&mut checks) {
                let values: Vec<Value> = index
                    .fields
                    .iter()
                    .map(|field| extract_field_value(&doc, field))
                    .collect();
                if !index.holds(&values) {
                    continue;
                }
                for entry in Self::index_entry_keys(index, &values, doc_key) {
                    want.entries.insert(hash(&entry));
                }
                // A unique index never constrains a value that is all null.
                if index.unique && !values.iter().all(Value::is_null) {
                    let value = hash(&Self::idx_entry_key(&index.name, &values, ""));
                    match want.holders.get(&value) {
                        Some(first) => {
                            let first = first.clone();
                            check.duplicates.add(
                                || serde_json::json!({"values": values, "keys": [first, doc_key]}),
                            );
                        }
                        None => {
                            want.holders.insert(value, doc_key.to_string());
                        }
                    }
                }
            }
            Ok(())
        })?;

        // What is stored.
        let mut stored: Vec<HashSet<u64>> = Vec::with_capacity(checks.len());
        for ((index, want), check) in meta.indexes.iter().zip(&expected).zip(&mut checks) {
            let prefix = format!("{}{}:", IDX_PREFIX, index.name).into_bytes();
            let mut upper = prefix.clone();
            *upper.last_mut().expect("the prefix ends in ':'") += 1;
            let mut seen = HashSet::new();
            let entries = self.db.iterator_ks_bounded(
                &cf,
                IterMode::From(&prefix, Direction::Forward),
                None,
                Some(&upper),
            );
            for entry in entries {
                let (key, doc_key) = entry.map_err(|e| DbError::InternalError(e.to_string()))?;
                if !key.starts_with(&prefix) {
                    break;
                }
                check.entries += 1;
                let entry = hash(&key);
                if want.entries.contains(&entry) {
                    seen.insert(entry);
                } else {
                    check
                        .stale
                        .add(|| serde_json::json!({"_key": String::from_utf8_lossy(&doc_key)}));
                }
            }
            check.missing.count = want.entries.len() - seen.len();
            stored.push(seen);
        }

        // Which documents the missing entries belong to.
        if checks.iter().any(|check| check.missing.count > 0) {
            self.for_each_value(None, |doc| {
                let Some(doc_key) = doc.get("_key").and_then(Value::as_str) else {
                    return Ok(());
                };
                for ((index, seen), check) in meta.indexes.iter().zip(&stored).zip(&mut checks) {
                    if check.missing.count == 0 || check.missing.sample.len() >= SAMPLE {
                        continue;
                    }
                    let values: Vec<Value> = index
                        .fields
                        .iter()
                        .map(|field| extract_field_value(&doc, field))
                        .collect();
                    if !index.holds(&values) {
                        continue;
                    }
                    let absent = Self::index_entry_keys(index, &values, doc_key)
                        .iter()
                        .any(|entry| !seen.contains(&hash(entry)));
                    if absent {
                        check
                            .missing
                            .sample
                            .push(serde_json::json!({"_key": doc_key, "values": values}));
                    }
                }
                Ok(())
            })?;
        }

        let not_checked: Vec<String> = Vec::new();
        // A geo index holds an entry per document whose field is not null,
        // a TTL index one per document with a time, at the instant it
        // expires (card #1177).
        for geo in &meta.geo {
            checks.push(self.check_entry_keys(
                &geo.name,
                "Geo".to_string(),
                vec![geo.field.clone()],
                Self::geo_entry_key(&geo.name, "").as_slice(),
                |doc, doc_key| {
                    (!extract_field_value(doc, &geo.field).is_null())
                        .then(|| Self::geo_entry_key(&geo.name, doc_key))
                },
            )?);
        }
        for ttl in &meta.ttl {
            checks.push(self.check_entry_keys(
                &ttl.name,
                kind_name(&IndexType::TTL),
                vec![ttl.field.clone()],
                &Self::ttl_expiry_prefix(&ttl.name),
                |doc, doc_key| {
                    Self::extract_expiry_time(doc, &ttl.field).map(|at| {
                        Self::ttl_expiry_key(
                            &ttl.name,
                            at.saturating_add(ttl.expire_after_seconds),
                            doc_key,
                        )
                    })
                },
            )?);
        }
        // A fulltext index holds one `ft_term:` entry a word of each of its
        // fields, as the writes compute them (`ft_terms`: folding and
        // minimum length). The `ft:` n-grams of documents indexed before
        // P5 are left out.
        for index in &meta.fulltext {
            let prefix = format!("{}{}:", FT_TERM_PREFIX, index.name).into_bytes();
            checks.push(self.check_entry_keys(
                &index.name,
                kind_name(&IndexType::Fulltext),
                index.fields.clone(),
                &prefix,
                |doc, doc_key| {
                    let mut words = std::collections::BTreeSet::new();
                    for field in &index.fields {
                        if let Some(text) = extract_field_value(doc, field).as_str() {
                            words.extend(Self::ft_terms(index, text));
                        }
                    }
                    words
                        .into_iter()
                        .map(|word| Self::ft_term_key(&index.name, &word, doc_key))
                        .collect::<Vec<_>>()
                },
            )?);
        }
        // A vector index holds one node per document whose field is an
        // array of its dimension (card #1177), a multivector one a node per
        // vector of the field (card #1223).
        for config in &meta.vector {
            checks.push(self.check_vector_index(config)?);
        }

        Ok(IndexReport {
            documents,
            consistent: checks.iter().all(IndexCheck::is_consistent),
            indexes: checks,
            not_checked,
        })
    }
}

impl Collection {
    /// An index whose entries are keyed under `prefix`: the keys `entries`
    /// calls for, for each document (none, one, or one a word), against
    /// those stored. Missing entries name their document; stale ones the
    /// key.
    fn check_entry_keys<I: IntoIterator<Item = Vec<u8>>>(
        &self,
        name: &str,
        index_type: String,
        fields: Vec<String>,
        prefix: &[u8],
        entries: impl Fn(&Value, &str) -> I,
    ) -> DbResult<IndexCheck> {
        let cf = self.live_cf()?;
        // Entry hash -> the document calling for it (by number: a fulltext
        // index has an entry a word, and the key is not kept for each).
        let mut want: HashMap<u64, u32> = HashMap::new();
        let mut keys: Vec<String> = Vec::new();
        self.for_each_value(None, |doc| {
            let Some(doc_key) = doc.get("_key").and_then(Value::as_str) else {
                return Ok(());
            };
            let mut numbered = None;
            for key in entries(&doc, doc_key) {
                let n = *numbered.get_or_insert_with(|| {
                    keys.push(doc_key.to_string());
                    (keys.len() - 1) as u32
                });
                want.insert(hash(&key), n);
            }
            Ok(())
        })?;
        let mut check = IndexCheck {
            name: name.to_string(),
            index_type,
            fields,
            unique: false,
            entries: 0,
            missing: Finding::default(),
            stale: Finding::default(),
            duplicates: Finding::default(),
            awaiting_embedding: None,
        };
        let mut upper = prefix.to_vec();
        *upper.last_mut().expect("a prefix ends in ':'") += 1;
        let stored = self.db.iterator_ks_bounded(
            &cf,
            IterMode::From(prefix, Direction::Forward),
            None,
            Some(&upper),
        );
        for item in stored {
            let (key, _) = item.map_err(|e| DbError::InternalError(e.to_string()))?;
            if !key.starts_with(prefix) {
                break;
            }
            check.entries += 1;
            if want.remove(&hash(&key)).is_none() {
                check
                    .stale
                    .add(|| serde_json::json!({"key": String::from_utf8_lossy(&key)}));
            }
        }
        check.missing.count = want.len();
        // One sample a document, in document order.
        let mut absent: Vec<u32> = want.into_values().collect();
        absent.sort_unstable();
        absent.dedup();
        for n in absent.into_iter().take(SAMPLE) {
            check
                .missing
                .sample
                .push(serde_json::json!({"_key": keys[n as usize]}));
        }
        Ok(check)
    }

    /// One vector index against the documents: the nodes a document's
    /// field calls for (one, or one a vector of a multivector field, keyed
    /// `<key>\u{1f}<i>`) must be in it (`missing`, with how many of the
    /// document's are absent), and it must hold no other (`stale`, counted
    /// from its size). An index generated from text holds a document once
    /// its embedding is written into the field: until then, a document
    /// holding the text must be marked as awaiting it (`missing` if not).
    fn check_vector_index(
        &self,
        config: &crate::storage::VectorIndexConfig,
    ) -> DbResult<IndexCheck> {
        let index = self.get_vector_index(&config.name)?;
        let mut check = IndexCheck {
            name: config.name.clone(),
            index_type: kind_name(&IndexType::Vector),
            fields: vec![config.field.clone()],
            unique: false,
            entries: index.len(),
            missing: Finding::default(),
            stale: Finding::default(),
            duplicates: Finding::default(),
            awaiting_embedding: config.embedding_source.as_ref().map(|_| 0),
        };
        let mut held = 0usize;
        self.for_each_value(None, |doc| {
            let Some(doc_key) = doc.get("_key").and_then(Value::as_str) else {
                return Ok(());
            };
            let nodes = self.index_entries(config, doc_key, &doc);
            if nodes.is_empty() {
                if let Some(source) = &config.embedding_source {
                    let has_text = extract_field_value(&doc, source)
                        .as_str()
                        .is_some_and(|t| !t.trim().is_empty());
                    if has_text {
                        if self.is_embed_pending(&config.name, doc_key) {
                            if let Some(n) = check.awaiting_embedding.as_mut() {
                                *n += 1;
                            }
                        } else {
                            check.missing.add(
                                || serde_json::json!({"_key": doc_key, "awaiting_embedding": false}),
                            );
                        }
                    }
                }
                return Ok(());
            }
            let absent = nodes
                .iter()
                .filter(|(node, _)| !index.contains(node))
                .count();
            held += nodes.len() - absent;
            if absent > 0 {
                check.missing.add(|| {
                    if config.multivector {
                        serde_json::json!({"_key": doc_key, "vectors": nodes.len(), "absent": absent})
                    } else {
                        serde_json::json!({"_key": doc_key})
                    }
                });
            }
            Ok(())
        })?;
        check.stale.count = check.entries.saturating_sub(held);
        Ok(check)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::kv::KvBatch;
    use crate::storage::StorageEngine;
    use serde_json::json;

    fn collection() -> (tempfile::TempDir, Collection) {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
        engine.initialize().unwrap();
        engine.create_database("d".to_string()).unwrap();
        let db = engine.get_database("d").unwrap();
        db.create_collection("users".to_string(), None).unwrap();
        let users = db.get_collection("users").unwrap();
        users
            .create_index(
                "by_email".to_string(),
                vec!["email".to_string()],
                IndexType::Hash,
                true,
            )
            .unwrap();
        users
            .create_index(
                "by_city".to_string(),
                vec!["city".to_string(), "age".to_string()],
                IndexType::Persistent,
                false,
            )
            .unwrap();
        users
            .create_index(
                "grams".to_string(),
                vec!["name".to_string()],
                IndexType::Trigram,
                false,
            )
            .unwrap();
        users
            .create_ttl_index("ttl".to_string(), "expires".to_string(), 60)
            .unwrap();
        users
            .create_fulltext_index("words".to_string(), vec!["name".to_string()], Some(3))
            .unwrap();
        for i in 0..50 {
            users
                .insert(json!({
                    "_key": format!("u{i}"),
                    "email": format!("u{i}@example.com"),
                    "city": if i % 2 == 0 { json!("Lyon") } else { json!(null) },
                    "age": i,
                    "name": format!("User number {i}"),
                }))
                .unwrap();
        }
        // No email: a sparse unique index holds nothing for it.
        users.insert(json!({"_key": "anon", "name": "x"})).unwrap();
        (tmp, users)
    }

    fn check<'a>(report: &'a IndexReport, name: &str) -> &'a IndexCheck {
        report.indexes.iter().find(|c| c.name == name).unwrap()
    }

    #[test]
    fn indexes_kept_by_writes_are_consistent() {
        let (_tmp, users) = collection();
        users
            .update("u3", json!({"email": "three@example.com", "city": "Nice"}))
            .unwrap();
        users.delete("u4").unwrap();
        users
            .insert_batch(vec![
                json!({"_key": "b1", "email": "b1@example.com", "name": "Batch"}),
            ])
            .unwrap();

        let report = users.check_indexes().unwrap();
        assert!(report.consistent, "{report:?}");
        assert_eq!(report.documents, 51);
        assert_eq!(check(&report, "by_email").entries, 50);
        // The TTL and fulltext indexes are read too (card #1177): nothing is
        // left unchecked.
        assert!(report.not_checked.is_empty(), "{:?}", report.not_checked);
        assert!(check(&report, "ttl").is_consistent());
        let words = check(&report, "words");
        assert!(words.is_consistent(), "{words:?}");
        // "user", "number" and the number itself when it is three digits
        // long or more (none here) for 49 users, "Batch" for b1 ("x" is
        // too short): 49 * 2 + 1.
        assert_eq!(words.entries, 99);
    }

    /// A fulltext index is checked word by word (card #1177): a word its
    /// document no longer holds is stale, a word it holds with no entry is
    /// missing, and the document is named once however many words it lacks.
    #[test]
    fn a_fulltext_index_is_checked_word_by_word() {
        let (_tmp, users) = collection();
        let cf = users.live_cf().unwrap();
        let mut batch = KvBatch::default();
        batch.put_ks(&cf, Collection::ft_term_key("words", "ghost", "u1"), b"u1");
        batch.delete_ks(&cf, Collection::ft_term_key("words", "user", "u7"));
        batch.delete_ks(&cf, Collection::ft_term_key("words", "number", "u7"));
        users.db.write(batch).unwrap();

        let report = users.check_indexes().unwrap();
        let words = check(&report, "words");
        assert_eq!(words.stale.count, 1);
        assert_eq!(
            words.stale.sample[0]["key"],
            json!("ft_term:words:ghost:u1")
        );
        assert_eq!(words.missing.count, 2);
        assert_eq!(words.missing.sample, [json!({"_key": "u7"})]);
        assert!(!report.consistent);
    }

    #[test]
    fn what_writes_never_leave_is_found() {
        let (_tmp, users) = collection();
        let cf = users.live_cf().unwrap();

        // An entry whose document is gone, and one for a value its document
        // no longer holds.
        let mut batch = KvBatch::default();
        batch.put_ks(
            &cf,
            Collection::idx_entry_key("by_email", &[json!("ghost@example.com")], "ghost"),
            b"ghost",
        );
        batch.put_ks(
            &cf,
            Collection::idx_entry_key("by_city", &[json!("Paris"), json!(1)], "u1"),
            b"u1",
        );
        // A document that lost its entry.
        batch.delete_ks(
            &cf,
            Collection::idx_entry_key("by_email", &[json!("u7@example.com")], "u7"),
        );
        users.db.write(batch).unwrap();
        // Two documents with one unique value, written without the index
        // (what two nodes that each accepted it look like once replicated),
        // and so without their entries either.
        users
            .insert_no_index(json!({"_key": "twin1", "email": "same@example.com"}))
            .unwrap();
        users
            .insert_no_index(json!({"_key": "twin2", "email": "same@example.com"}))
            .unwrap();

        let report = users.check_indexes().unwrap();
        assert!(!report.consistent);

        let email = check(&report, "by_email");
        assert_eq!(email.stale.count, 1);
        assert_eq!(email.stale.sample, [json!({"_key": "ghost"})]);
        assert_eq!(email.missing.count, 3);
        let mut missing: Vec<&str> = email
            .missing
            .sample
            .iter()
            .map(|m| m["_key"].as_str().unwrap())
            .collect();
        missing.sort();
        assert_eq!(missing, ["twin1", "twin2", "u7"]);
        assert_eq!(email.duplicates.count, 1);
        assert_eq!(
            email.duplicates.sample,
            [json!({"values": ["same@example.com"], "keys": ["twin1", "twin2"]})]
        );

        let city = check(&report, "by_city");
        assert_eq!(city.stale.count, 1);
        assert_eq!(city.stale.sample, [json!({"_key": "u1"})]);
        assert_eq!(city.missing.count, 0);
        assert_eq!(city.duplicates.count, 0);

        // A rebuild repairs the entries; the duplicate is still the
        // application's to settle.
        users.rebuild_all_indexes().ok();
        let after = users.check_indexes().unwrap();
        assert_eq!(check(&after, "by_city").stale.count, 0);
        assert_eq!(check(&after, "by_email").stale.count, 0);
        assert_eq!(check(&after, "by_email").duplicates.count, 1);
    }

    /// A multivector index is checked node by node, an index generated
    /// from text by its documents and their embedding markers (card #1223).
    #[test]
    fn multivector_and_generated_vector_indexes_are_checked() {
        use crate::storage::VectorIndexConfig;
        let (_tmp, users) = collection();
        users
            .create_vector_index(
                VectorIndexConfig::new("tokens".into(), "toks".into(), 2).with_multivector(true),
            )
            .unwrap();
        let mut generated = VectorIndexConfig::new("emb".into(), "vec".into(), 2);
        generated.embedding_source = Some("bio".into());
        users.create_vector_index(generated).unwrap();
        users
            .insert(json!({
                "_key": "m1",
                "toks": [[1.0, 0.0], [0.0, 1.0], [0.5, 0.5]],
                "bio": "embedded already",
                "vec": [1.0, 0.0],
            }))
            .unwrap();
        users
            .insert(json!({"_key": "m2", "toks": [[1.0, 1.0]], "bio": "waiting"}))
            .unwrap();

        let report = users.check_indexes().unwrap();
        assert!(report.not_checked.is_empty(), "{:?}", report.not_checked);
        assert!(report.consistent, "{report:?}");
        let tokens = check(&report, "tokens");
        assert_eq!(tokens.entries, 4);
        assert_eq!(tokens.awaiting_embedding, None);
        let emb = check(&report, "emb");
        assert_eq!((emb.entries, emb.awaiting_embedding), (1, Some(1)));

        // A node lost, one no document accounts for, a marker dropped.
        let index = users.get_vector_index("tokens").unwrap();
        index.remove("m1\u{1f}2").unwrap();
        index.insert("ghost\u{1f}0", &[0.0, 1.0]).unwrap();
        users.clear_embed_pending("emb", "m2");

        let report = users.check_indexes().unwrap();
        assert!(!report.consistent);
        let tokens = check(&report, "tokens");
        assert_eq!(tokens.missing.count, 1);
        assert_eq!(
            tokens.missing.sample,
            vec![json!({"_key": "m1", "vectors": 3, "absent": 1})]
        );
        assert_eq!(tokens.stale.count, 1);
        let emb = check(&report, "emb");
        assert_eq!(emb.missing.count, 1);
        assert_eq!(
            emb.missing.sample,
            vec![json!({"_key": "m2", "awaiting_embedding": false})]
        );
        assert_eq!(emb.awaiting_embedding, Some(0));
    }

    /// A document without a vector that is given a text by an update
    /// awaits its embedding (card #1223: the update was taken for one that
    /// left the vectors alone, and no marker was written).
    #[test]
    fn text_given_by_an_update_awaits_its_embedding() {
        use crate::storage::VectorIndexConfig;
        let (_tmp, users) = collection();
        let mut generated = VectorIndexConfig::new("emb".into(), "vec".into(), 2);
        generated.embedding_source = Some("bio".into());
        users.create_vector_index(generated).unwrap();
        users.insert(json!({"_key": "t", "bio": ""})).unwrap();
        assert!(!users.is_embed_pending("emb", "t"));
        users.update("t", json!({"bio": "now a text"})).unwrap();
        assert!(users.is_embed_pending("emb", "t"));
        let report = users.check_indexes().unwrap();
        assert!(report.consistent, "{report:?}");
        assert_eq!(check(&report, "emb").awaiting_embedding, Some(1));
        // And the text gone, nothing awaits.
        users.update("t", json!({"bio": null})).unwrap();
        assert!(!users.is_embed_pending("emb", "t"));
    }
}
