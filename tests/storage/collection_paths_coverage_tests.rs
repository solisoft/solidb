//! Collection write, index, constraint and blob paths that the other storage
//! tests leave out: the direct index maintenance helpers, index drops that
//! have entries to clear, edge and time-series refusals, resumable blob
//! uploads, foreign-key declaration errors and the fallback scans.

use serde_json::{json, Value};
use solidb::error::DbError;
use solidb::storage::collection::references::ForeignKeySpec;
use solidb::storage::foreign_keys::OnDelete;
use solidb::storage::index::{IndexKind, IndexSpec};
use solidb::storage::schema::{CollectionSchema, SchemaValidationMode};
use solidb::storage::{Collection, IndexType, StorageEngine};
use tempfile::TempDir;

struct Env {
    engine: StorageEngine,
    _tmp: TempDir,
}

fn env() -> Env {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    engine.create_database("app".to_string()).unwrap();
    Env { engine, _tmp: tmp }
}

impl Env {
    fn coll(&self, name: &str, kind: Option<&str>) -> Collection {
        let db = self.engine.get_database("app").unwrap();
        db.create_collection(name.to_string(), kind.map(str::to_string))
            .unwrap();
        db.get_collection(name).unwrap()
    }
}

/// The storage keys (`doc:<key>`) an equality lookup on `field` finds, as
/// document keys.
fn index_keys(c: &Collection, field: &str, value: Value) -> Vec<String> {
    let (keys, _) = c
        .index_eq_doc_keys(field, &value, 0, usize::MAX, |_| Ok(()))
        .unwrap()
        .expect("an index serves the field");
    let mut out: Vec<String> = keys
        .into_iter()
        .map(|k| String::from_utf8(k[4..].to_vec()).unwrap())
        .collect();
    out.sort();
    out
}

fn err_text<T: std::fmt::Debug>(r: Result<T, DbError>) -> String {
    r.unwrap_err().to_string()
}

// ============================================================== fulltext

#[test]
fn fulltext_build_flushes_in_batches_and_drop_clears_every_term() {
    let e = env();
    let c = e.coll("articles", None);
    let docs: Vec<Value> = (0..700)
        .map(|i| {
            json!({
                "_key": format!("a{:04}", i),
                "title": format!("headline number{} zebra", i),
                "body": format!("body text word{} giraffe", i),
            })
        })
        .collect();
    c.insert_batch(docs).unwrap();

    // Two text fields per document: more than 1,000 field values, so the
    // build writes intermediate batches.
    c.create_fulltext_index(
        "ft".to_string(),
        vec!["title".to_string(), "body".to_string()],
        Some(3),
    )
    .unwrap();
    assert_eq!(c.get_fulltext_index_for_field("body").unwrap().name, "ft");
    assert!(c.get_fulltext_index_for_field("missing").is_none());

    let hits = c.fulltext_search("number42", None, 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].doc_key, "a0042");

    // A second index of the same name is refused.
    let again = c.create_fulltext_index("ft".to_string(), vec!["title".to_string()], None);
    assert!(err_text(again).contains("already exists"));

    // Several thousand term entries to clear: the drop flushes as it goes.
    c.drop_fulltext_index("ft").unwrap();
    assert!(c.list_fulltext_indexes().is_empty());
    assert!(err_text(c.drop_fulltext_index("ft")).contains("not found"));

    // A fresh index on one field finds only what that field holds: no term
    // of the dropped index survived to answer for `body`.
    c.create_fulltext_index("ft".to_string(), vec!["title".to_string()], Some(3))
        .unwrap();
    assert!(c.fulltext_search("giraffe", None, 10).unwrap().is_empty());
    assert_eq!(c.fulltext_search("zebra", None, 1000).unwrap().len(), 700);
}

#[test]
fn fulltext_direct_maintenance_removes_and_restores_a_document() {
    let e = env();
    let c = e.coll("notes", None);
    // Without an index both helpers are no-ops.
    c.update_fulltext_on_insert("n0", &json!({"text": "ignored"}))
        .unwrap();
    c.update_fulltext_on_delete("n0", &json!({"text": "ignored"}))
        .unwrap();

    c.create_fulltext_index("ft".to_string(), vec!["text".to_string()], Some(3))
        .unwrap();
    let doc = c
        .insert(json!({"_key": "n1", "text": "quick brown fox"}))
        .unwrap();
    let value = doc.to_value();
    assert_eq!(c.fulltext_search("brown", None, 10).unwrap().len(), 1);

    c.update_fulltext_on_delete("n1", &value).unwrap();
    assert!(c.fulltext_search("brown", None, 10).unwrap().is_empty());

    c.update_fulltext_on_insert("n1", &value).unwrap();
    let hits = c.fulltext_search("brown", None, 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].doc_key, "n1");
}

// ============================================================== regular indexes

#[test]
fn direct_index_maintenance_follows_insert_update_and_delete() {
    let e = env();
    let c = e.coll("places", None);
    c.create_index(
        "by_city".to_string(),
        vec!["city".to_string()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    c.create_index(
        "bloom_tag".to_string(),
        vec!["tag".to_string()],
        IndexType::Bloom,
        false,
    )
    .unwrap();
    c.create_index(
        "cuckoo_tag".to_string(),
        vec!["code".to_string()],
        IndexType::Cuckoo,
        false,
    )
    .unwrap();
    c.create_geo_index("geo".to_string(), "loc".to_string())
        .unwrap();

    let old = json!({"city": "paris", "tag": "t1", "code": "c1", "loc": [48.85, 2.35]});
    let new = json!({"city": "lyon", "tag": "t2", "code": "c2", "loc": [45.76, 4.83]});

    c.update_indexes_on_insert("ghost", &old).unwrap();
    assert_eq!(index_keys(&c, "city", json!("paris")), ["ghost"]);
    let mut geo_seen = Vec::new();
    c.geo_index_scan("loc", |k, v| {
        geo_seen.push((k.to_string(), v.clone()));
        true
    })
    .unwrap();
    assert_eq!(geo_seen, [("ghost".to_string(), json!([48.85, 2.35]))]);

    c.update_indexes_on_update("ghost", &old, &new).unwrap();
    assert!(index_keys(&c, "city", json!("paris")).is_empty());
    assert_eq!(index_keys(&c, "city", json!("lyon")), ["ghost"]);
    let mut geo_seen = Vec::new();
    c.geo_index_scan("loc", |_, v| {
        geo_seen.push(v.clone());
        true
    })
    .unwrap();
    assert_eq!(geo_seen, [json!([45.76, 4.83])]);

    c.update_indexes_on_delete("ghost", &new).unwrap();
    assert!(index_keys(&c, "city", json!("lyon")).is_empty());
    let mut entries = 0;
    c.geo_index_scan("loc", |_, _| {
        entries += 1;
        true
    })
    .unwrap();
    assert_eq!(entries, 0);
}

#[test]
fn projected_lookup_decodes_only_the_asked_fields() {
    let e = env();
    let c = e.coll("people", None);
    c.create_index(
        "by_team".to_string(),
        vec!["team".to_string()],
        IndexType::Hash,
        false,
    )
    .unwrap();
    for (k, team) in [("a", "red"), ("b", "red"), ("c", "blue")] {
        c.insert(json!({"_key": k, "team": team, "name": k.to_uppercase(), "age": 30}))
            .unwrap();
    }
    let fields = vec!["name".to_string()];
    let mut got = c
        .index_lookup_eq_projected("team", &json!("red"), &fields)
        .unwrap();
    got.sort_by_key(|v| v["name"].as_str().unwrap().to_string());
    assert_eq!(got.len(), 2);
    assert_eq!(got[0]["name"], json!("A"));
    assert_eq!(got[1]["name"], json!("B"));
    assert!(got[0].get("age").is_none(), "{:?}", got[0]);

    // No document holds the value.
    assert_eq!(
        c.index_lookup_eq_projected("team", &json!("green"), &fields),
        Some(vec![])
    );
    // A sparse index holds no null.
    assert_eq!(
        c.index_lookup_eq_projected("team", &Value::Null, &fields),
        None
    );
    // No index on the field.
    assert_eq!(
        c.index_lookup_eq_projected("name", &json!("A"), &fields),
        None
    );
}

#[test]
fn index_specs_round_trip_every_family_and_drops_route_by_kind() {
    let e = env();
    let src = e.coll("src", None);
    src.create_index(
        "by_a".to_string(),
        vec!["a".to_string()],
        IndexType::Persistent,
        true,
    )
    .unwrap();
    src.create_fulltext_index_with("ft_b".to_string(), vec!["b".to_string()], Some(2), true)
        .unwrap();
    src.create_geo_index("geo_c".to_string(), "c".to_string())
        .unwrap();
    src.create_ttl_index("ttl_d".to_string(), "d".to_string(), 60)
        .unwrap();

    let specs = src.index_specs();
    let names: Vec<&str> = specs.iter().map(|s| s.name()).collect();
    for want in ["by_a", "ft_b", "geo_c", "ttl_d"] {
        assert!(names.contains(&want), "{:?}", names);
    }
    let ft = specs
        .iter()
        .find(|s| s.name() == "ft_b")
        .expect("fulltext spec");
    match ft {
        IndexSpec::Fulltext {
            min_length,
            fold_accents,
            ..
        } => {
            assert_eq!(*min_length, Some(2));
            assert!(*fold_accents);
        }
        other => panic!("unexpected spec {:?}", other),
    }

    // Applying them elsewhere recreates every index; applying twice is fine.
    let dst = e.coll("dst", None);
    for spec in &specs {
        dst.apply_index_spec(spec).unwrap();
        dst.apply_index_spec(spec).unwrap();
    }
    assert_eq!(dst.index_specs().len(), specs.len());
    // The strict create refuses an existing index.
    assert!(dst.create_index_from_spec(&specs[0]).is_err());

    // Drops by kind. A fulltext index arrives as `Regular`.
    dst.drop_index_of_kind(IndexKind::Regular, "ft_b").unwrap();
    assert!(dst.get_fulltext_index("ft_b").is_none());
    dst.drop_index_of_kind(IndexKind::Geo, "geo_c").unwrap();
    assert!(dst.get_geo_index("geo_c").is_none());
    dst.drop_index_of_kind(IndexKind::Ttl, "ttl_d").unwrap();
    assert!(dst.get_ttl_index("ttl_d").is_none());
    dst.drop_index_of_kind(IndexKind::Regular, "by_a").unwrap();
    assert!(dst.index_specs().is_empty());

    // Strict drops of what is gone fail; the idempotent ones do not.
    assert!(dst.drop_index_of_kind(IndexKind::Geo, "geo_c").is_err());
    assert!(dst.drop_index_of_kind(IndexKind::Regular, "by_a").is_err());
    for kind in [IndexKind::Regular, IndexKind::Geo, IndexKind::Ttl] {
        dst.apply_index_drop(kind, "nothing").unwrap();
    }
}

#[test]
fn rebuild_restores_regular_geo_and_fulltext_entries() {
    let e = env();
    let c = e.coll("cities", None);
    // Nothing to rebuild without indexes.
    assert_eq!(c.rebuild_all_indexes().unwrap(), 0);
    assert_eq!(c.index_documents(&[]).unwrap(), 0);

    c.create_index(
        "by_country".to_string(),
        vec!["country".to_string()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    c.create_geo_index("geo".to_string(), "loc".to_string())
        .unwrap();
    c.create_fulltext_index("ft".to_string(), vec!["name".to_string()], Some(3))
        .unwrap();
    let rows = [
        ("paris", "fr", [48.8566, 2.3522]),
        ("lyon", "fr", [45.764, 4.8357]),
        ("berlin", "de", [52.52, 13.405]),
    ];
    for (name, country, loc) in rows {
        c.insert(
            json!({"_key": name, "name": format!("{} city", name), "country": country, "loc": loc}),
        )
        .unwrap();
    }

    // Wipe the entries behind the indexes' back, then rebuild.
    for doc in c.all() {
        let v = doc.to_value();
        c.update_indexes_on_delete(&doc.key, &v).unwrap();
        c.update_fulltext_on_delete(&doc.key, &v).unwrap();
    }
    assert!(index_keys(&c, "country", json!("fr")).is_empty());
    assert!(c.geo_near("loc", 48.0, 2.0, 5).unwrap().is_empty());

    assert_eq!(c.rebuild_all_indexes().unwrap(), 3);
    assert_eq!(index_keys(&c, "country", json!("fr")), ["lyon", "paris"]);
    let near = c.geo_near("loc", 48.85, 2.35, 1).unwrap();
    assert_eq!(near[0].0.key, "paris");
    assert_eq!(
        c.fulltext_search("berlin", None, 10).unwrap()[0].doc_key,
        "berlin"
    );
}

#[test]
fn index_documents_indexes_just_the_given_documents() {
    let e = env();
    let c = e.coll("things", None);
    c.create_index(
        "by_kind".to_string(),
        vec!["kind".to_string()],
        IndexType::Hash,
        false,
    )
    .unwrap();
    c.create_index(
        "bloom".to_string(),
        vec!["b".to_string()],
        IndexType::Bloom,
        false,
    )
    .unwrap();
    c.create_index(
        "cuckoo".to_string(),
        vec!["k".to_string()],
        IndexType::Cuckoo,
        false,
    )
    .unwrap();
    c.create_geo_index("geo".to_string(), "loc".to_string())
        .unwrap();
    c.create_fulltext_index("ft".to_string(), vec!["text".to_string()], Some(3))
        .unwrap();
    let docs = c
        .insert_batch(vec![
            json!({"_key": "x", "kind": "tool", "b": 1, "k": 2, "loc": [1.0, 1.0], "text": "hammer nails"}),
            json!({"_key": "y", "kind": "tool", "b": 3, "k": 4, "loc": [2.0, 2.0], "text": "saw wood"}),
        ])
        .unwrap();
    for d in &docs {
        let v = d.to_value();
        c.update_indexes_on_delete(&d.key, &v).unwrap();
        c.update_fulltext_on_delete(&d.key, &v).unwrap();
    }
    assert!(index_keys(&c, "kind", json!("tool")).is_empty());

    c.index_documents(&docs[..1]).unwrap();
    assert_eq!(index_keys(&c, "kind", json!("tool")), ["x"]);
    assert_eq!(c.geo_within("loc", 1.0, 1.0, 10.0).unwrap().len(), 1);
    assert_eq!(c.fulltext_search("hammer", None, 5).unwrap().len(), 1);
    assert!(c.fulltext_search("wood", None, 5).unwrap().is_empty());
}

// ============================================================== geo

#[test]
fn geo_index_drop_clears_entries_and_polygon_edge_cases() {
    let e = env();
    let c = e.coll("pois", None);
    for (k, lat, lon) in [("a", 1.0, 1.0), ("b", 5.0, 5.0), ("c", 20.0, 20.0)] {
        c.insert(json!({"_key": k, "loc": {"lat": lat, "lon": lon}}))
            .unwrap();
    }
    // No index yet: every query says so.
    assert!(c.geo_near("loc", 0.0, 0.0, 3).is_none());
    assert!(c
        .geo_within_polygon("loc", &[(0.0, 0.0), (1.0, 1.0)])
        .is_none());

    let stats = c
        .create_geo_index("geo".to_string(), "loc".to_string())
        .unwrap();
    assert_eq!(stats.indexed_documents, 3);
    assert_eq!(c.list_geo_indexes()[0].indexed_documents, 3);

    // Fewer than three vertices contain nothing.
    assert_eq!(
        c.geo_within_polygon("loc", &[(0.0, 0.0), (9.0, 9.0)])
            .unwrap()
            .len(),
        0
    );
    let inside: Vec<String> = c
        .geo_within_polygon("loc", &[(0.0, 0.0), (0.0, 10.0), (10.0, 10.0), (10.0, 0.0)])
        .unwrap()
        .into_iter()
        .map(|d| d.key)
        .collect();
    assert_eq!(inside, ["a", "b"]);
    // A limit of zero visits nothing.
    assert!(c.geo_near("loc", 0.0, 0.0, 0).unwrap().is_empty());

    c.drop_geo_index("geo").unwrap();
    assert!(c.list_geo_indexes().is_empty());
    assert!(c.geo_near("loc", 0.0, 0.0, 3).is_none());
    assert!(err_text(c.drop_geo_index("geo")).contains("not found"));
    // Re-creating starts from the documents, not from leftovers.
    c.delete("c").unwrap();
    let stats = c
        .create_geo_index("geo".to_string(), "loc".to_string())
        .unwrap();
    assert_eq!(stats.indexed_documents, 2);
}

// ============================================================== TTL

#[test]
fn ttl_index_duplicate_and_drop_with_entries() {
    let e = env();
    let c = e.coll("sessions", None);
    c.create_ttl_index("ttl".to_string(), "expires".to_string(), 0)
        .unwrap();
    assert!(
        err_text(c.create_ttl_index("ttl".to_string(), "expires".to_string(), 5))
            .contains("already exists")
    );

    // Already expired by the time the worker would look.
    for i in 0..5 {
        c.insert(json!({"_key": format!("s{}", i), "expires": 1_000}))
            .unwrap();
    }
    c.drop_ttl_index("ttl").unwrap();
    assert!(c.get_ttl_index("ttl").is_none());
    assert!(err_text(c.drop_ttl_index("ttl")).contains("not found"));
    // With the index and its expiry entries gone, nothing expires.
    assert_eq!(c.cleanup_all_expired_documents().unwrap(), 0);
    assert_eq!(c.count(), 5);
}

// ============================================================== blobs

#[test]
fn blob_operations_are_refused_outside_blob_collections() {
    let e = env();
    let c = e.coll("plain", None);
    for r in [
        c.put_blob_chunk("k", 0, b"x"),
        c.put_blob_chunk_tmp("u", 0, b"x"),
    ] {
        assert!(
            matches!(&r, Err(DbError::OperationNotSupported(m)) if m.contains("blob collections")),
            "{:?}",
            r
        );
    }
}

#[test]
fn resumable_upload_cleanup_spares_uploads_whose_id_extends_it() {
    let e = env();
    let c = e.coll("files", Some("blob"));
    c.put_blob_chunk_tmp("u1", 0, b"one-a").unwrap();
    c.put_blob_chunk_tmp("u1", 1, b"one-b").unwrap();
    c.put_blob_chunk_tmp("u10", 0, b"ten-a").unwrap();
    c.put_blob_chunk_tmp("u10", 1, b"ten-bb").unwrap();

    c.delete_upload_chunks("u1").unwrap();
    // Nothing to delete is fine.
    c.delete_upload_chunks("never").unwrap();

    let gone = c.finalize_blob_upload("u1", "blob1", 2);
    assert!(err_text(gone).contains("Missing temp chunk 0"));

    let sizes = c.finalize_blob_upload("u10", "blob10", 2).unwrap();
    assert_eq!(sizes, [5, 6]);
    assert_eq!(
        c.get_blob_chunk("blob10", 1).unwrap().as_deref(),
        Some(&b"ten-bb"[..])
    );
    assert_eq!(c.get_blob_chunk("blob10", 2).unwrap(), None);
    // The temp chunks went with the finalize.
    assert!(c.finalize_blob_upload("u10", "again", 1).is_err());
}

// ============================================================== edges & time series

#[test]
fn edge_documents_are_validated_on_every_write_path() {
    let e = env();
    let c = e.coll("links", Some("edge"));
    let cases = [
        (json!([1, 2]), "must be a JSON object"),
        (json!({"_to": "v/1"}), "must have a _from field"),
        (
            json!({"_from": "", "_to": "v/1"}),
            "_from field must be a non-empty string",
        ),
        (
            json!({"_from": 3, "_to": "v/1"}),
            "_from field must be a string",
        ),
        (json!({"_from": "v/1"}), "must have a _to field"),
        (
            json!({"_from": "v/1", "_to": ""}),
            "_to field must be a non-empty string",
        ),
        (
            json!({"_from": "v/1", "_to": false}),
            "_to field must be a string",
        ),
    ];
    for (doc, want) in &cases {
        let got = err_text(c.validate_edge_document(doc));
        assert!(got.contains(want), "{} -> {}", doc, got);
    }

    c.insert(json!({"_key": "e1", "_from": "v/1", "_to": "v/2"}))
        .unwrap();
    // Replace, the locked variants, an upsert and a batch all check.
    assert!(err_text(c.replace_existing("e1", None, json!({"_from": "v/1"}))).contains("_to"));
    assert!(err_text(
        c.with_write_lock("e1", || c.replace_while_locked("e1", json!({"_to": "v/1"})))
    )
    .contains("_from"));
    assert!(err_text(c.insert_batch(vec![json!({"_from": "v/1"})])).contains("_to"));
    let patch: solidb_types::JsonPatch =
        serde_json::from_value(json!([{"op": "remove", "path": "/_to"}])).unwrap();
    assert!(err_text(c.patch_document("e1", &patch)).contains("_to"));
    let stored = c.get("e1").unwrap();
    assert_eq!(stored.data["_to"], json!("v/2"));

    // A valid replace while locked goes through and keeps the creation time.
    let replaced = c
        .with_write_lock("e1", || {
            c.replace_while_locked("e1", json!({"_from": "v/3", "_to": "v/4", "w": 1}))
        })
        .unwrap();
    assert_eq!(replaced.created_at, stored.created_at);
    assert_eq!(c.get("e1").unwrap().data["_from"], json!("v/3"));
}

#[test]
fn time_series_documents_cannot_be_changed() {
    let e = env();
    let c = e.coll("metrics", Some("timeseries"));
    c.insert(json!({"_key": "m1", "v": 1})).unwrap();
    let patch: solidb_types::JsonPatch =
        serde_json::from_value(json!([{"op": "replace", "path": "/v", "value": 2}])).unwrap();
    let refusals = [
        c.replace_existing("m1", None, json!({"v": 2})).map(|_| ()),
        c.update("m1", json!({"v": 2})).map(|_| ()),
        c.patch_document("m1", &patch).map(|_| ()),
        c.update_while_locked("m1", json!({"v": 2})).map(|_| ()),
        c.replace_while_locked("m1", json!({"v": 2})).map(|_| ()),
        c.update_if_unchanged("m1", json!({"v": 2}), "x")
            .map(|_| ()),
    ];
    for r in refusals {
        assert!(
            matches!(&r, Err(DbError::OperationNotSupported(m)) if m.contains("timeseries")),
            "{:?}",
            r
        );
    }
    assert_eq!(c.get("m1").unwrap().data["v"], json!(1));
}

#[test]
fn schema_is_enforced_by_replace_and_patch() {
    let e = env();
    let c = e.coll("typed", None);
    c.insert(json!({"_key": "t", "n": 1})).unwrap();
    c.set_json_schema(CollectionSchema::new(
        "default".to_string(),
        json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
        SchemaValidationMode::Strict,
    ))
    .unwrap();
    assert!(err_text(c.replace_existing("t", None, json!({"n": "one"})))
        .contains("Schema validation failed"));
    assert!(
        err_text(c.with_write_lock("t", || c.replace_while_locked("t", json!({"n": "two"}))))
            .contains("Schema validation failed")
    );
    let patch: solidb_types::JsonPatch =
        serde_json::from_value(json!([{"op": "replace", "path": "/n", "value": "x"}])).unwrap();
    assert!(err_text(c.patch_document("t", &patch)).contains("Schema validation failed"));
    assert_eq!(c.get("t").unwrap().data["n"], json!(1));
}

#[test]
fn a_batch_kept_times_are_those_of_the_documents() {
    let e = env();
    let c = e.coll("restored", None);
    let docs = c
        .insert_batch_keeping_times(vec![
            json!({"_key": "a", "_created_at": "2020-01-02T03:04:05Z", "_updated_at": "2021-06-07T08:09:10Z"}),
            json!({"_key": "b", "_created_at": "not a time"}),
            json!({"_key": "c"}),
        ])
        .unwrap();
    assert_eq!(docs.len(), 3);
    let a = c.get("a").unwrap();
    assert_eq!(a.created_at.to_rfc3339(), "2020-01-02T03:04:05+00:00");
    assert_eq!(a.updated_at.to_rfc3339(), "2021-06-07T08:09:10+00:00");
    // An unreadable time is stamped now instead.
    let b = c.get("b").unwrap();
    assert!(b.created_at.timestamp() > 1_700_000_000);
    // A duplicate key within one batch is refused.
    assert!(err_text(
        c.insert_batch_keeping_times(vec![json!({"_key": "d"}), json!({"_key": "d"})])
    )
    .contains("Duplicate _key"));
    assert!(c.insert_batch_keeping_times(vec![]).unwrap().is_empty());
}

#[test]
fn doc_partitions_cover_every_document_once_and_in_order() {
    let e = env();
    let c = e.coll("parts", None);
    // Too few to cut, and an empty collection, give the whole range.
    assert_eq!(c.doc_partitions(4).len(), 1);
    assert_eq!(c.doc_partitions(1).len(), 1);
    let docs: Vec<Value> = (0..3000)
        .map(|i| json!({"_key": format!("{:08x}", i * 7919), "pad": "x".repeat(64)}))
        .collect();
    c.insert_batch(docs).unwrap();

    for n in [2usize, 4, 7] {
        let parts = c.doc_partitions(n);
        assert!(
            !parts.is_empty() && parts.len() <= n,
            "{} -> {}",
            n,
            parts.len()
        );
        // Contiguous, increasing, and every document falls in one of them.
        for w in parts.windows(2) {
            assert_eq!(w[0].1, w[1].0);
            assert!(w[0].0 < w[0].1);
        }
        let mut total = 0;
        for doc in c.all() {
            let key = [b"doc:".as_slice(), doc.key.as_bytes()].concat();
            let hits = parts
                .iter()
                .filter(|(lo, hi)| &key >= lo && &key < hi)
                .count();
            assert_eq!(hits, 1, "{} in {} ranges", doc.key, hits);
            total += 1;
        }
        assert_eq!(total, 3000);
    }
}

// ============================================================== foreign keys

#[test]
fn foreign_key_declarations_that_are_refused() {
    let e = env();
    let parents = e.coll("parents", None);
    let kids = e.coll("kids", None);
    let blobs = e.coll("blobs", Some("blob"));
    parents.insert(json!({"_key": "p"})).unwrap();

    let by_key_also = ForeignKeySpec {
        also: vec!["other".to_string()],
        ..ForeignKeySpec::new("parent", "parents", OnDelete::Restrict)
    };
    assert!(err_text(kids.add_foreign_key(by_key_also)).contains("by their _id only"));

    let also_self = ForeignKeySpec {
        also: vec!["parents".to_string()],
        by: Some(solidb::storage::foreign_keys::ReferenceBy::Id),
        ..ForeignKeySpec::new("parent", "parents", OnDelete::Restrict)
    };
    assert!(err_text(kids.add_foreign_key(also_self)).contains("'also' lists the others"));

    let unnamed = ForeignKeySpec {
        name: Some(String::new()),
        ..ForeignKeySpec::new("parent", "parents", OnDelete::Restrict)
    };
    assert!(err_text(kids.add_foreign_key(unnamed)).contains("name cannot be empty"));

    // A blob collection holds no documents a key could name.
    let to_blob = kids.add_foreign_key(ForeignKeySpec::new("file", "blobs", OnDelete::Restrict));
    assert!(err_text(to_blob).contains("is a blob collection"));
    let from_blob = blobs.add_foreign_key(ForeignKeySpec::new("p", "parents", OnDelete::Restrict));
    assert!(err_text(from_blob).contains("is a blob collection"));

    // A bloom filter cannot look children up.
    kids.create_index(
        "bloom_parent".to_string(),
        vec!["parent".to_string()],
        IndexType::Bloom,
        false,
    )
    .unwrap();
    let bloom = kids.add_foreign_key(ForeignKeySpec::new("parent", "parents", OnDelete::Restrict));
    assert!(err_text(bloom).contains("must be a persistent or hash index"));
    assert!(kids.foreign_keys().is_empty());

    // Orphans against a parent collection that does not exist.
    let missing =
        kids.foreign_key_orphans(&ForeignKeySpec::new("x", "nowhere", OnDelete::Restrict));
    assert!(matches!(missing, Err(DbError::CollectionNotFound(_))));
}

#[test]
fn keys_referencing_scans_when_no_index_serves_the_field() {
    let e = env();
    let c = e.coll("orders", None);
    for (k, who) in [
        ("o1", "alice"),
        ("o2", "bob"),
        ("o3", "alice"),
        ("o4", "carol"),
    ] {
        c.insert(json!({"_key": k, "customer": who})).unwrap();
    }
    c.insert(json!({"_key": "o5", "customer": 7})).unwrap();
    let values = vec!["alice".to_string(), "carol".to_string()];
    let mut scanned = c.keys_referencing("customer", &values).unwrap();
    scanned.sort();
    assert_eq!(scanned, ["o1", "o3", "o4"]);

    c.create_index(
        "by_customer".to_string(),
        vec!["customer".to_string()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    let mut indexed = c.keys_referencing("customer", &values).unwrap();
    indexed.sort();
    assert_eq!(indexed, scanned);
}

// ============================================================== versioning

#[test]
fn versioning_keeps_the_histories_of_keys_that_share_a_prefix_apart() {
    let e = env();
    let c = e.coll("hist", None);
    assert!(err_text(c.create_version_tag("t", None)).contains("enable versioning first"));
    assert!(err_text(c.restore_as_of(1, None)).contains("nothing to restore"));

    c.enable_versioning().unwrap();
    // Enabling twice does nothing.
    c.enable_versioning().unwrap();
    c.insert(json!({"_key": "a", "v": 1})).unwrap();
    c.insert(json!({"_key": "a:b", "v": 10})).unwrap();
    let t1 = c.create_version_tag("t1", None).unwrap();
    c.update("a", json!({"v": 2})).unwrap();
    c.update("a:b", json!({"v": 20})).unwrap();

    // `a`'s versions sort next to those of `a:b`: each read keeps to its own.
    assert_eq!(c.get_as_of("a", t1).unwrap().unwrap()["v"], json!(1));
    assert_eq!(c.get_as_of("a:b", t1).unwrap().unwrap()["v"], json!(10));
    assert_eq!(c.doc_history("a").len(), 2);
    assert_eq!(c.doc_history("a:b").len(), 2);
    assert_eq!(c.get_as_of("a", 1).unwrap(), None);
    let mut then: Vec<i64> = c
        .scan_as_of(t1)
        .unwrap()
        .iter()
        .map(|v| v["v"].as_i64().unwrap())
        .collect();
    then.sort();
    assert_eq!(then, [1, 10]);
    c.prune_versions("a");
    assert_eq!(c.doc_history("a").len(), 2);

    // Tags another node set or removed, and the payloads that are refused.
    for (payload, want) in [
        (None, "no payload"),
        (Some(&b"not json"[..]), "no payload"),
        (Some(&br#"{"micros": 5}"#[..]), "no `name`"),
        (Some(&br#"{"name": "x"}"#[..]), "no `micros`"),
    ] {
        assert!(err_text(c.apply_version_tag(payload)).contains(want));
    }
    c.apply_version_tag(Some(br#"{"name": "remote", "micros": 42}"#))
        .unwrap();
    assert_eq!(c.version_tag("remote"), Some(42));
    c.apply_version_tag(Some(br#"{"name": "remote", "deleted": true}"#))
        .unwrap();
    assert_eq!(c.version_tag("remote"), None);
    assert!(!c.delete_version_tag("remote").unwrap());
    assert!(err_text(c.create_version_tag("  ", None)).contains("1 to 128"));

    // Restoring to t1 puts both documents back.
    let restored = c.restore_as_of(t1, None).unwrap();
    assert_eq!(restored.written.len(), 2);
    assert_eq!(c.get("a").unwrap().data["v"], json!(1));
    assert_eq!(c.get("a:b").unwrap().data["v"], json!(10));
}

#[test]
fn reenabling_versioning_writes_tombstones_in_chunks() {
    let e = env();
    let c = e.coll("bulk", None);
    c.enable_versioning().unwrap();
    let docs: Vec<Value> = (0..1100)
        .map(|i| json!({"_key": format!("k{:05}", i), "n": i}))
        .collect();
    c.insert_batch(docs).unwrap();
    let before_delete = c.create_version_tag("full", None).unwrap();
    c.disable_versioning().unwrap();
    // Deleted while versioning is off: the history still shows them alive.
    let keys: Vec<String> = (0..1100).map(|i| format!("k{:05}", i)).collect();
    c.delete_batch(keys).unwrap();
    assert!(c.get_as_of("k00007", u64::MAX).unwrap().is_some());

    c.enable_versioning().unwrap();
    // The baseline recorded every one of them as gone.
    assert!(c.get_as_of("k00007", u64::MAX).unwrap().is_none());
    assert!(c.get_as_of("k01099", u64::MAX).unwrap().is_none());
    assert_eq!(c.scan_as_of(u64::MAX).unwrap().len(), 0);
    // Earlier instants still read them.
    assert_eq!(c.scan_as_of(before_delete).unwrap().len(), 1100);
}

// ============================================================== counters

fn counter_spec(body: Value) -> solidb::storage::collection::counters::CounterSpec {
    serde_json::from_value(body).unwrap()
}

#[test]
fn counter_declarations_and_changes_that_are_refused() {
    let e = env();
    let c = e.coll("invoices", None);

    // An index on the field that is not unique cannot serve.
    c.create_index(
        "by_no".to_string(),
        vec!["no".to_string()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    assert!(
        err_text(c.add_counter(counter_spec(json!({"field": "no"}))))
            .contains("cannot serve a counter")
    );

    // A unique one is reused rather than doubled.
    c.create_index(
        "uniq_number".to_string(),
        vec!["number".to_string()],
        IndexType::Hash,
        true,
    )
    .unwrap();
    c.add_counter(counter_spec(json!({"field": "number"})))
        .unwrap();
    assert_eq!(c.counter_defs()[0].index, "uniq_number");
    assert_eq!(
        c.counter_using_index("uniq_number").as_deref(),
        Some("number")
    );

    assert!(err_text(c.set_counter_next("number", 0)).contains("1 or more"));
    assert!(matches!(
        c.counter_record("nothing"),
        Err(DbError::DocumentNotFound(_))
    ));
    assert!(matches!(
        c.take_over_counter("nothing"),
        Err(DbError::DocumentNotFound(_))
    ));
    // Numbered here already.
    assert!(err_text(c.take_over_counter("number")).contains("already numbered here"));
    // Handed to another node: this one has no name to take it back under.
    c.move_counter("number", Some("node-b".to_string()))
        .unwrap();
    assert_eq!(
        c.counter_record("number").unwrap().def.node.as_deref(),
        Some("node-b")
    );
    assert!(err_text(c.take_over_counter("number")).contains("needs a name"));

    let system = e.coll("_numbers", None);
    assert!(
        err_text(system.add_counter(counter_spec(json!({"field": "n"}))))
            .contains("system collection")
    );
    let blobs = e.coll("files", Some("blob"));
    assert!(
        err_text(blobs.add_counter(counter_spec(json!({"field": "n"}))))
            .contains("blob collection")
    );
}

#[test]
fn a_replicated_counter_drop_of_an_unknown_field_is_remembered() {
    let e = env();
    let c = e.coll("tickets", None);
    // No counter on the field: the drop is recorded so that an older
    // declaration replayed later stays dropped.
    c.apply_counter_drop("seq", 10).unwrap();
    assert!(c.counter_defs().is_empty());
    // A replayed drop at the same epoch changes nothing.
    c.apply_counter_drop("seq", 10).unwrap();

    // A declaration from before the drop does not come back.
    let record: solidb::storage::counters::CounterRecord = serde_json::from_value(json!({
        "field": "seq",
        "state": {"epoch": 5, "next": 1}
    }))
    .unwrap();
    c.apply_counter(&record).unwrap();
    assert!(c.counter_defs().is_empty());

    // A later one does, with an index made for it.
    let record: solidb::storage::counters::CounterRecord = serde_json::from_value(json!({
        "field": "seq",
        "state": {"epoch": 20, "next": 7}
    }))
    .unwrap();
    c.apply_counter(&record).unwrap();
    assert_eq!(c.counter_defs().len(), 1);
    assert_eq!(c.counter_defs()[0].index, "counter_seq");
    assert_eq!(c.insert(json!({})).unwrap().data["seq"], json!(7));
}

#[test]
fn counter_values_are_parsed_back_with_their_date_parts() {
    use solidb::storage::counters::{CounterDef, CounterState};
    let def: CounterDef = serde_json::from_value(json!({
        "field": "ref",
        "prefix": "F-",
        "suffix": "/{YYYY}",
        "padding": 4
    }))
    .unwrap();
    assert_eq!(def.parse(&json!("F-0042/2026")), Some((42, (0, 0))));
    assert_eq!(def.parse(&json!("F-0042/20x6")), None);
    assert_eq!(def.parse(&json!("F-/2026")), None);
    assert_eq!(def.parse(&json!("G-0042/2026")), None);
    assert_eq!(def.parse(&json!(42)), None);

    let monthly: CounterDef = serde_json::from_value(json!({
        "field": "ref",
        "prefix": "{YY}{MM}-",
        "reset": "month"
    }))
    .unwrap();
    assert_eq!(monthly.parse(&json!("2603-17")), Some((17, (2026, 3))));

    let plain: CounterDef = serde_json::from_value(json!({"field": "n"})).unwrap();
    assert_eq!(plain.parse(&json!(9)), Some((9, (0, 0))));
    let mut state = CounterState {
        epoch: 1,
        date: None,
        next: u64::MAX,
        dropped: false,
    };
    let now = chrono::Utc::now();
    assert!(err_text(plain.take(&mut state, now)).contains("exhausted"));
}

// ============================================================== transactions

type Wal = std::sync::Arc<solidb::transaction::wal::WalWriter>;
type Locks = std::sync::Arc<solidb::transaction::lock_manager::LockManager>;

fn in_tx(
    e: &Env,
    stage: impl FnOnce(&mut solidb::transaction::Transaction, &Wal, &Locks),
) -> solidb::transaction::TransactionId {
    let manager = e.engine.transaction_manager().unwrap();
    let id = manager
        .begin(solidb::transaction::IsolationLevel::ReadCommitted)
        .unwrap();
    let tx = manager.get(id).unwrap();
    let mut tx = tx.write().unwrap();
    stage(
        &mut tx,
        &manager.wal().clone(),
        &manager.lock_manager().clone(),
    );
    id
}

#[test]
fn a_transaction_maintains_every_index_family_and_the_history() {
    let e = env();
    e.engine.initialize_transactions().unwrap();
    let c = e.coll("stock", None);
    c.create_fulltext_index("ft".to_string(), vec!["text".to_string()], Some(3))
        .unwrap();
    c.create_geo_index("geo".to_string(), "loc".to_string())
        .unwrap();
    c.create_ttl_index("ttl".to_string(), "expires".to_string(), 0)
        .unwrap();
    c.enable_versioning().unwrap();
    c.insert(json!({"_key": "old", "text": "ancient relic", "loc": [1.0, 1.0], "expires": 4_000_000_000u64}))
        .unwrap();
    c.insert(json!({"_key": "drop", "text": "doomed item", "loc": [3.0, 3.0], "expires": 4_000_000_000u64}))
        .unwrap();

    let id = in_tx(&e, |tx, wal, locks| {
        c.insert_tx(
            tx,
            wal,
            locks,
            json!({"_key": "new", "text": "shiny gadget", "loc": [2.0, 2.0], "expires": 1_000}),
        )
        .unwrap();
        c.update_tx(
            tx,
            wal,
            locks,
            "old",
            json!({"text": "restored relic", "expires": 2_000}),
        )
        .unwrap();
        c.delete_tx(tx, wal, locks, "drop").unwrap();
        // The transaction sees its own writes.
        let view = c.get_tx_view(tx, locks, "drop").unwrap();
        assert!(view.is_none());
    });
    e.engine.commit_transaction(id).unwrap();

    assert_eq!(
        c.fulltext_search("shiny", None, 5).unwrap()[0].doc_key,
        "new"
    );
    assert_eq!(
        c.fulltext_search("restored", None, 5).unwrap()[0].doc_key,
        "old"
    );
    assert!(c.fulltext_search("ancient", None, 5).unwrap().is_empty());
    assert!(c.fulltext_search("doomed", None, 5).unwrap().is_empty());
    let mut geo_keys = Vec::new();
    c.geo_index_scan("loc", |k, _| {
        geo_keys.push(k.to_string());
        true
    })
    .unwrap();
    assert_eq!(geo_keys, ["new", "old"]);
    // The history holds the delete.
    let history = c.doc_history("drop");
    assert_eq!(history[0]["deleted"], json!(true));
    // Both documents written by the transaction have expired.
    assert_eq!(c.cleanup_all_expired_documents().unwrap(), 2);
    assert_eq!(c.count(), 0);
}

#[test]
fn transactional_reads_and_refusals() {
    let e = env();
    e.engine.initialize_transactions().unwrap();
    let edges = e.coll("knows", Some("edge"));
    let series = e.coll("ticks", Some("timeseries"));
    let docs = e.coll("docs", None);
    docs.insert(json!({"_key": "d1", "v": 1})).unwrap();
    series.insert(json!({"_key": "t1", "v": 1})).unwrap();

    let id = in_tx(&e, |tx, wal, locks| {
        assert_eq!(
            docs.get_tx(tx.id, locks, "d1").unwrap().unwrap().data["v"],
            json!(1)
        );
        assert!(docs.get_tx(tx.id, locks, "none").unwrap().is_none());
        assert!(err_text(edges.insert_tx(tx, wal, locks, json!({"_from": "a/1"}))).contains("_to"));
        assert!(err_text(docs.insert_tx(tx, wal, locks, json!({"_key": 5})))
            .contains("_key must be a string"));
        let r = series.update_tx(tx, wal, locks, "t1", json!({"v": 2}));
        assert!(
            matches!(r, Err(DbError::OperationNotSupported(_))),
            "{:?}",
            r
        );
        // A key-less insert gets a generated key; a non-object one too.
        let made = docs.insert_tx(tx, wal, locks, json!({"x": 1})).unwrap();
        assert!(!made.key.is_empty());
        // Deleted in the transaction, then updated: not found.
        docs.delete_tx(tx, wal, locks, "d1").unwrap();
        assert!(matches!(
            docs.update_tx(tx, wal, locks, "d1", json!({"v": 3})),
            Err(DbError::DocumentNotFound(_))
        ));
    });
    e.engine.rollback_transaction(id).unwrap();
    assert_eq!(docs.get("d1").unwrap().data["v"], json!(1));

    // A finished transaction takes no more operations.
    let manager = e.engine.transaction_manager().unwrap();
    let mut done =
        solidb::transaction::Transaction::new(solidb::transaction::IsolationLevel::ReadCommitted);
    done.abort();
    let r = docs.insert_tx(&mut done, manager.wal(), manager.lock_manager(), json!({}));
    assert!(err_text(r).contains("is not active"));
}

#[test]
fn updated_value_merges_objects_and_replaces_otherwise() {
    let old = json!({"_key": "k", "_id": "c/k", "_rev": "r1", "a": 1, "b": 2});
    let merged = Collection::updated_value("c", "k", &old, json!({"b": 3, "_rev": "forged"}));
    assert_eq!(merged["a"], json!(1));
    assert_eq!(merged["b"], json!(3));
    assert_ne!(merged["_rev"], json!("r1"));
    assert_ne!(merged["_rev"], json!("forged"));
    // An old value that is not an object goes through a document.
    let replaced = Collection::updated_value("c", "k", &json!(5), json!({"z": 1}));
    assert_eq!(replaced["z"], json!(1));
    assert_eq!(replaced["_key"], json!("k"));
}

// ============================================================== replicated groups

#[test]
fn a_replicated_group_is_written_as_one_with_history_and_schema() {
    use solidb::storage::collection::replicated::{apply_replicated_group, ReplicatedWrites};
    let e = env();
    let a = e.coll("accounts", None);
    let l = e.coll("ledger", None);
    a.enable_versioning().unwrap();
    a.set_json_schema(CollectionSchema::new(
        "s".to_string(),
        json!({"type": "object", "properties": {"balance": {"type": "integer"}}}),
        SchemaValidationMode::Strict,
    ))
    .unwrap();
    a.insert(json!({"_key": "alice", "balance": 10})).unwrap();
    a.insert(json!({"_key": "closed", "balance": 0})).unwrap();

    // Nothing to write is done at once.
    assert!(apply_replicated_group(vec![]).unwrap());

    let applied = apply_replicated_group(vec![
        ReplicatedWrites {
            collection: a.clone(),
            writes: vec![
                ("alice".to_string(), Some(json!({"balance": 5}))),
                ("closed".to_string(), None),
                ("bob".to_string(), Some(json!({"balance": 5}))),
                // Made and removed within the transaction.
                ("tmp".to_string(), Some(json!({"balance": 1}))),
                ("tmp".to_string(), None),
            ],
            stamps: Default::default(),
        },
        ReplicatedWrites {
            collection: l.clone(),
            writes: vec![("t1".to_string(), Some(json!({"amount": 5})))],
            stamps: Default::default(),
        },
    ])
    .unwrap();
    assert!(applied);
    assert_eq!(a.get("alice").unwrap().data["balance"], json!(5));
    assert_eq!(a.get("bob").unwrap().data["balance"], json!(5));
    assert!(a.get("closed").is_err());
    assert!(a.get("tmp").is_err());
    assert_eq!(l.get("t1").unwrap().data["amount"], json!(5));
    assert_eq!(a.count(), 2);
    assert_eq!(a.doc_history("closed")[0]["deleted"], json!(true));
    assert_eq!(a.doc_history("alice").len(), 2);

    // A write the schema refuses refuses the whole group.
    let refused = apply_replicated_group(vec![
        ReplicatedWrites {
            collection: l.clone(),
            writes: vec![("t2".to_string(), Some(json!({"amount": 1})))],
            stamps: Default::default(),
        },
        ReplicatedWrites {
            collection: a.clone(),
            writes: vec![("alice".to_string(), Some(json!({"balance": "lots"})))],
            stamps: Default::default(),
        },
    ]);
    assert!(refused.is_err());
    assert!(l.get("t2").is_err());

    // A time series cannot join: the caller applies the parts one by one.
    let ts = e.coll("series", Some("timeseries"));
    let joined = apply_replicated_group(vec![ReplicatedWrites {
        collection: ts.clone(),
        writes: vec![("x".to_string(), Some(json!({"v": 1})))],
        stamps: Default::default(),
    }])
    .unwrap();
    assert!(!joined);
    assert!(ts.get("x").is_err());
}

// ============================================================== raw rows

#[test]
fn skip_value_steps_over_every_messagepack_form() {
    use solidb::storage::raw_rows::skip_value;
    let cases: Vec<(Vec<u8>, Option<usize>)> = vec![
        (vec![0x05], Some(1)),
        (vec![0xc7, 0x02, 0x01, 0xaa, 0xbb], Some(5)), // ext8
        (vec![0xc8, 0x00, 0x01, 0x01, 0xaa], Some(5)), // ext16
        (vec![0xc9, 0, 0, 0, 1, 0x01, 0xaa], Some(7)), // ext32
        (vec![0xca, 0, 0, 0, 0], Some(5)),             // float32
        (vec![0xd4, 1, 2], Some(3)),                   // fixext1
        (vec![0xd5, 1, 2, 3], Some(4)),                // fixext2
        (vec![0xd6, 1, 2, 3, 4, 5], Some(6)),          // fixext4
        ([vec![0xd7], vec![0; 9]].concat(), Some(10)), // fixext8
        ([vec![0xd8], vec![0; 17]].concat(), Some(18)), // fixext16
        (vec![0xdd, 0, 0, 0, 2, 0x01, 0x02], Some(7)), // array32
        (vec![0xdf, 0, 0, 0, 1, 0xa1, b'k', 0x03], Some(8)), // map32
        (vec![0xc1], None),                            // never used
        (vec![0xca, 0, 0], None),                      // truncated
        (vec![0xdd, 0, 0], None),                      // truncated length
        (vec![], None),
    ];
    for (bytes, want) in cases {
        assert_eq!(skip_value(&bytes, 0), want, "{:02x?}", bytes);
    }
}

#[test]
fn visit_map_reads_long_maps_and_long_keys() {
    use solidb::storage::raw_rows::visit_map;
    let collect = |bytes: &[u8]| {
        let mut pairs = Vec::new();
        visit_map(bytes, |k, v| pairs.push((k.to_vec(), v.to_vec()))).map(|_| pairs)
    };
    // map16 with a str16 key, map32 with a str32 key.
    let key16 = vec![b'a'; 3];
    let map16 = [vec![0xde, 0, 1, 0xda, 0, 3], key16.clone(), vec![0x07]].concat();
    assert_eq!(collect(&map16), Some(vec![(key16.clone(), vec![0x07])]));
    let map32 = [
        vec![0xdf, 0, 0, 0, 1, 0xdb, 0, 0, 0, 3],
        key16.clone(),
        vec![0xc3],
    ]
    .concat();
    assert_eq!(collect(&map32), Some(vec![(key16, vec![0xc3])]));
    // Not a map, a key that is not a string, trailing bytes.
    assert_eq!(collect(&[0x90]), None);
    assert_eq!(collect(&[0x81, 0x01, 0x02]), None);
    assert_eq!(collect(&[0x80, 0x00]), None);
}

#[test]
fn raw_rows_match_the_decoded_document_for_wide_documents() {
    use solidb::storage::raw_rows::{write_row, RawShape};
    use solidb::storage::serializer::serialize_doc;
    let e = env();
    let c = e.coll("wide", None);
    let mut body = serde_json::Map::new();
    for i in 0..40 {
        body.insert(format!("f{:02}", i), json!(i));
    }
    let long_key = "k".repeat(300);
    let mid_key = "m".repeat(40);
    body.insert(long_key.clone(), json!("long"));
    body.insert(mid_key.clone(), json!("mid"));
    body.insert("_key".to_string(), json!("w"));
    let doc = c.insert(Value::Object(body)).unwrap();
    let bytes = serialize_doc(&doc).unwrap();
    let expected = doc.to_value();

    let mut out = Vec::new();
    write_row(&bytes, &RawShape::Whole, &mut out).unwrap();
    let whole: Value = rmp_serde::from_slice(&out).unwrap();
    assert_eq!(whole, expected);

    // More than 16 requested fields, a system one among them.
    let mut pairs: Vec<(String, String)> = (0..20)
        .map(|i| (format!("o{:02}", i), format!("f{:02}", i)))
        .collect();
    pairs.push(("zkey".to_string(), "_key".to_string()));
    pairs.push(("zmissing".to_string(), "nope".to_string()));
    let mut out = Vec::new();
    write_row(&bytes, &RawShape::Fields(pairs), &mut out).unwrap();
    let row: Value = rmp_serde::from_slice(&out).unwrap();
    assert_eq!(row["o07"], json!(7));
    assert_eq!(row["zkey"], json!("w"));
    assert_eq!(row["zmissing"], Value::Null);
    assert_eq!(row.as_object().unwrap().len(), 22);

    let mut out = Vec::new();
    write_row(&bytes, &RawShape::Single(long_key), &mut out).unwrap();
    assert_eq!(rmp_serde::from_slice::<Value>(&out).unwrap(), json!("long"));
    // Bytes that are no stored document.
    assert!(write_row(b"junk", &RawShape::Whole, &mut Vec::new()).is_none());
}

// ============================================================== batches

#[test]
fn time_series_refuse_batch_updates_and_upserts() {
    let e = env();
    let c = e.coll("series_b", Some("timeseries"));
    c.insert(json!({"_key": "a", "v": 1})).unwrap();
    let upsert = c.upsert_batch(vec![("a".to_string(), json!({"v": 2}))]);
    assert!(err_text(upsert).contains("Upsert (update) operations are not allowed"));
    let update = c.update_batch(&[("a".to_string(), json!({"v": 2}))]);
    assert!(
        matches!(update, Err(DbError::OperationNotSupported(_))),
        "{:?}",
        update
    );
    let replace = c.replace_batch(&[("a".to_string(), json!({"v": 2}))]);
    assert!(
        matches!(replace, Err(DbError::OperationNotSupported(_))),
        "{:?}",
        replace
    );
    let or_replace = c.insert_or_replace(json!({"_key": "a", "v": 3}));
    assert!(
        matches!(or_replace, Err(DbError::OperationNotSupported(_))),
        "{:?}",
        or_replace
    );
    // Nothing to do is not refused.
    assert_eq!(c.upsert_batch(vec![]).unwrap(), 0);
    assert_eq!(c.get("a").unwrap().data["v"], json!(1));
}

#[test]
fn guarded_batch_updates_report_the_rows_that_moved() {
    let e = env();
    let c = e.coll("guarded", None);
    let a = c.insert(json!({"_key": "a", "n": 1})).unwrap();
    let b = c.insert(json!({"_key": "b", "n": 1})).unwrap();
    let a_rev = a.revision().to_string();
    // `b` changes after the caller read it.
    c.update("b", json!({"n": 5})).unwrap();

    let one = json!({"n": 2});
    let rows: Vec<(&str, &Value, Option<&str>)> = vec![
        ("a", &one, Some(a_rev.as_str())),
        ("b", &one, Some(b.revision())),
        // Gone since it was read.
        ("ghost", &one, Some("r0")),
        // A second guarded row for a document the batch already writes.
        ("a", &one, Some(a_rev.as_str())),
    ];
    let (written, moved) = c.update_batch_guarded(&rows).unwrap();
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].key, "a");
    assert_eq!(moved, [1, 2, 3]);
    assert_eq!(c.get("a").unwrap().data["n"], json!(2));
    assert_eq!(c.get("b").unwrap().data["n"], json!(5));

    // Unguarded rows for the same document merge into one write.
    let rows = [
        ("a".to_string(), json!({"x": 1})),
        ("a".to_string(), json!({"y": 2})),
    ];
    let written = c.update_batch(&rows).unwrap();
    let stored = c.get("a").unwrap();
    assert_eq!(stored.data["x"], json!(1));
    assert_eq!(stored.data["y"], json!(2));
    assert!(!written.is_empty());
    // A row for a key that is not stored fails the batch.
    assert!(matches!(
        c.update_batch(&[("nope".to_string(), json!({"x": 1}))]),
        Err(DbError::DocumentNotFound(_))
    ));
}

#[test]
fn edge_and_versioned_batches() {
    let e = env();
    let edges = e.coll("rel", Some("edge"));
    edges
        .insert(json!({"_key": "e", "_from": "v/1", "_to": "v/2"}))
        .unwrap();
    let bad = edges.update_batch(&[("e".to_string(), json!({"_to": ""}))]);
    assert!(err_text(bad).contains("_to field must be a non-empty string"));
    let bad = edges.insert_or_replace(json!({"_key": "e2", "_from": "v/1"}));
    assert!(err_text(bad).contains("_to"));
    assert_eq!(edges.get("e").unwrap().data["_to"], json!("v/2"));

    let v = e.coll("ver", None);
    v.enable_versioning().unwrap();
    v.insert_batch(vec![
        json!({"_key": "a", "n": 1}),
        json!({"_key": "b", "n": 1}),
    ])
    .unwrap();
    v.update_batch(&[
        ("a".to_string(), json!({"n": 2})),
        ("b".to_string(), json!({"n": 2})),
    ])
    .unwrap();
    v.replace_batch(&[("a".to_string(), json!({"m": 3}))])
        .unwrap();
    let history = v.doc_history("a");
    assert_eq!(history.len(), 3);
    assert_eq!(history[0]["value"]["m"], json!(3));
    assert_eq!(history[1]["value"]["n"], json!(2));
    v.delete_batch(vec!["b".to_string()]).unwrap();
    assert_eq!(v.doc_history("b")[0]["deleted"], json!(true));
    // Strict: a missing key fails it, and nothing goes.
    assert!(matches!(
        v.delete_batch_strict(vec!["a".to_string(), "zz".to_string()]),
        Err(DbError::DocumentNotFound(_))
    ));
    assert!(v.get("a").is_ok());
    assert_eq!(v.delete_batch(vec![]).unwrap(), 0);
    assert_eq!(v.delete_batch(vec!["zz".to_string()]).unwrap(), 0);
}

#[test]
fn prune_older_than_leaves_chosen_keys_and_newer_documents() {
    let e = env();
    // With an index: the documents are deleted in batches, by key.
    let c = e.coll("events_idx", None);
    c.create_index(
        "by_kind".to_string(),
        vec!["kind".to_string()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    for _ in 0..5 {
        c.insert(json!({"kind": "auto"})).unwrap();
    }
    c.insert(json!({"_key": "chosen", "kind": "manual"}))
        .unwrap();
    let future = chrono::Utc::now().timestamp_millis() as u64 + 60_000;
    assert_eq!(c.prune_older_than(1).unwrap(), 0);
    assert_eq!(c.prune_older_than(future).unwrap(), 5);
    assert_eq!(c.count(), 1);
    assert!(c.get("chosen").is_ok());
    assert!(index_keys(&c, "kind", json!("auto")).is_empty());

    // Without one: a range, unless a chosen key lies among them.
    let r = e.coll("events_range", None);
    for _ in 0..4 {
        r.insert(json!({"v": 1})).unwrap();
    }
    assert_eq!(r.prune_older_than(1).unwrap(), 0);
    assert_eq!(r.prune_older_than(future).unwrap(), 4);
    assert_eq!(r.count(), 0);
    r.insert(json!({"_key": "0-chosen", "v": 1})).unwrap();
    r.insert(json!({"v": 2})).unwrap();
    assert_eq!(r.prune_older_than(future).unwrap(), 1);
    assert_eq!(r.count(), 1);
    assert!(r.get("0-chosen").is_ok());
}

/// A unique index declared over documents that already repeat a value is
/// created anyway (the backfill does not check uniqueness), and the index
/// check then reports the repeated value. Kept as the record of that
/// behaviour: see the report of the coverage pass.
#[test]
fn a_unique_index_over_repeated_values_is_reported_by_the_check() {
    let e = env();
    let c = e.coll("dupes", None);
    c.insert(json!({"_key": "a", "email": "x@y"})).unwrap();
    c.insert(json!({"_key": "b", "email": "x@y"})).unwrap();
    c.insert(json!({"_key": "c", "email": "z@y"})).unwrap();
    c.create_index(
        "uniq_email".to_string(),
        vec!["email".to_string()],
        IndexType::Persistent,
        true,
    )
    .unwrap();
    let report = c.check_indexes().unwrap();
    assert!(!report.consistent);
    let check = report
        .indexes
        .iter()
        .find(|i| i.name == "uniq_email")
        .unwrap();
    assert_eq!(check.entries, 3);
    assert_eq!(check.duplicates.count, 1, "{:?}", check.duplicates.sample);
    assert_eq!(check.missing.count, 0);
    assert_eq!(check.stale.count, 0);
    // New writes are held to it.
    assert!(c.insert(json!({"_key": "d", "email": "z@y"})).is_err());
}

#[test]
fn sharding_refuses_collections_with_foreign_keys_or_counters() {
    let cfg = |n: u16| solidb_types::CollectionShardConfig {
        num_shards: n,
        shard_key: "_key".to_string(),
        replication_factor: 1,
        zones: None,
    };
    let e = env();
    let parent = e.coll("p", None);
    let child = e.coll("ch", None);
    let numbered = e.coll("num", None);
    child
        .add_foreign_key(ForeignKeySpec::new("p", "p", OnDelete::Restrict))
        .unwrap();
    numbered
        .add_counter(counter_spec(json!({"field": "n"})))
        .unwrap();
    assert!(err_text(child.set_shard_config(&cfg(3))).contains("foreign key"));
    assert!(err_text(parent.set_shard_config(&cfg(3))).contains("foreign key"));
    assert!(err_text(numbered.set_shard_config(&cfg(3))).contains("has a counter"));
    // No shard at all is not sharding.
    numbered.set_shard_config(&cfg(0)).unwrap();

    // And the other way round: a sharded collection takes neither.
    let sharded = e.coll("sh", None);
    sharded.set_shard_config(&cfg(4)).unwrap();
    assert_eq!(sharded.get_shard_config().unwrap().num_shards, 4);
    assert!(err_text(sharded.add_counter(counter_spec(json!({"field": "n"})))).contains("sharded"));
    assert!(
        err_text(sharded.add_foreign_key(ForeignKeySpec::new("p", "p", OnDelete::Restrict)))
            .contains("sharded")
    );
    assert!(err_text(child.add_foreign_key(ForeignKeySpec {
        name: Some("fk_other".to_string()),
        ..ForeignKeySpec::new("q", "sh", OnDelete::Restrict)
    }))
    .contains("sharded"));
}

#[test]
fn stats_and_compaction_keep_the_documents() {
    let e = env();
    let c = e.coll("compacted", None);
    let docs: Vec<Value> = (0..200)
        .map(|i| json!({"_key": format!("d{:03}", i), "pad": "y".repeat(200)}))
        .collect();
    c.insert_batch(docs).unwrap();
    c.delete_batch((0..100).map(|i| format!("d{:03}", i)).collect())
        .unwrap();
    c.compact();
    let stats = c.stats();
    assert_eq!(stats.document_count, 100);
    assert_eq!(stats.chunk_count, 0);
    assert_eq!(
        stats.disk_usage.sst_files_size,
        stats.disk_usage.live_data_size
    );
    assert_eq!(
        c.get("d150").unwrap().data["pad"].as_str().unwrap().len(),
        200
    );
    assert!(c.get("d050").is_err());
}

#[test]
fn a_document_must_be_an_object() {
    let e = env();
    let c = e.coll("shapes", None);
    for (doc, kind) in [
        (json!(null), "null"),
        (json!(true), "a boolean"),
        (json!(3), "a number"),
        (json!("s"), "a string"),
        (json!([1]), "an array"),
    ] {
        let got = err_text(c.insert(doc));
        assert!(
            got.contains(&format!("must be an object, got {}", kind)),
            "{}",
            got
        );
    }
    assert!(err_text(c.insert(json!({"_key": 1}))).contains("_key must be a string"));
    assert_eq!(c.count(), 0);
}

// ============================================================== dropped handles

#[test]
fn a_handle_to_a_dropped_collection_reads_nothing_and_writes_nothing() {
    let e = env();
    let c = e.coll("doomed", None);
    c.create_index(
        "by_v".to_string(),
        vec!["v".to_string()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    c.create_fulltext_index("ft".to_string(), vec!["t".to_string()], Some(2))
        .unwrap();
    c.create_geo_index("geo".to_string(), "loc".to_string())
        .unwrap();
    c.enable_versioning().unwrap();
    c.insert(json!({"_key": "a", "v": 1, "t": "some text", "loc": [1.0, 1.0]}))
        .unwrap();

    e.engine
        .get_database("app")
        .unwrap()
        .delete_collection("doomed")
        .unwrap();

    assert!(c.all().is_empty());
    assert!(c.scan(None).is_empty());
    assert!(c.scan_values(None).is_empty());
    assert!(c.scan_values_range(0, Some(5)).is_empty());
    assert!(c
        .scan_values_projected(Some(5), &["v".to_string()])
        .is_empty());
    assert!(c.get_all_indexes().is_empty());
    assert!(c.get_all_fulltext_indexes().is_empty());
    assert!(c.get_all_geo_indexes().is_empty());
    assert!(c.index_specs().is_empty());
    assert!(matches!(c.get("a"), Err(DbError::CollectionNotFound(_))));
    assert!(matches!(
        c.get_value("a"),
        Err(DbError::CollectionNotFound(_))
    ));
    assert!(matches!(c.holds("a"), Err(DbError::CollectionNotFound(_))));
    assert!(c.insert(json!({"_key": "b"})).is_err());
    assert!(matches!(c.truncate(), Err(DbError::CollectionNotFound(_))));
    assert!(matches!(
        c.prune_older_than(u64::MAX),
        Err(DbError::CollectionNotFound(_)) | Ok(0)
    ));
    assert!(matches!(
        c.get_as_of("a", u64::MAX),
        Err(DbError::CollectionNotFound(_))
    ));
    assert!(matches!(
        c.scan_as_of(u64::MAX),
        Err(DbError::CollectionNotFound(_))
    ));
    assert!(c.doc_history("a").is_empty());
    assert!(c.version_tags().is_empty());
    assert_eq!(c.version_tag("x"), None);
    assert_eq!(c.doc_partitions(4).len(), 1);
    assert_eq!(c.recalculate_count(), 0);
    assert_eq!(c.recount_documents(), 0);
    let usage = c.disk_usage();
    assert_eq!(usage.sst_files_size, 0);
    c.compact();
    c.prune_versions("a");
    let raw = c
        .scan_raw(0, None, &solidb::storage::raw_rows::RawShape::Whole, |_| {
            Ok(())
        })
        .unwrap();
    assert_eq!(raw.map(|(n, b)| (n, b.len())), Some((0, 0)));
    assert!(c
        .index_eq_doc_keys("v", &json!(1), 0, 10, |_| Ok(()))
        .unwrap()
        .is_none());
    assert!(c
        .index_count_eq("v", &json!(1), || Ok(()))
        .unwrap()
        .is_none());
    assert!(c.geo_index_scan("loc", |_, _| true).is_none());
    assert!(c.fulltext_search("text", None, 5).unwrap().is_empty());
    assert!(!c.index_pairs_start_with("a", "b", "x"));
    assert!(c.index_pairs("a", "b", "x").is_none());
    assert_eq!(c.rebuild_all_indexes().unwrap(), 0);
}

// ============================================================== index reads

#[test]
fn range_lookups_honour_bounds_limits_and_direction() {
    let e = env();
    let c = e.coll("ranged", None);
    c.create_index(
        "by_n".to_string(),
        vec!["n".to_string()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    for n in 1..=10 {
        c.insert(json!({"_key": format!("k{:02}", n), "n": n}))
            .unwrap();
    }
    let ns = |docs: Option<Vec<solidb::storage::Document>>| -> Vec<i64> {
        let mut v: Vec<i64> = docs
            .unwrap()
            .iter()
            .map(|d| d.data["n"].as_i64().unwrap())
            .collect();
        v.sort();
        v
    };
    assert_eq!(ns(c.index_lookup_lt("n", &json!(5), None)), [1, 2, 3, 4]);
    assert_eq!(
        ns(c.index_lookup_lte("n", &json!(5), None)),
        [1, 2, 3, 4, 5]
    );
    assert_eq!(ns(c.index_lookup_lte("n", &json!(5), Some(2))), [4, 5]);
    assert_eq!(ns(c.index_lookup_lt("n", &json!(5), Some(1))), [4]);
    assert_eq!(ns(c.index_lookup_gt("n", &json!(5), Some(3))), [6, 7, 8]);
    assert_eq!(ns(c.index_lookup_gte("n", &json!(9), None)), [9, 10]);
    assert!(ns(c.index_lookup_gt("n", &json!(10), None)).is_empty());
    assert!(c.index_lookup_gt("other", &json!(1), None).is_none());

    assert_eq!(
        c.index_count_eq("n", &json!(3), || Ok(())).unwrap(),
        Some(1)
    );
    assert_eq!(c.index_count_eq("zz", &json!(3), || Ok(())).unwrap(), None);
    let index = c.get_index("by_n").unwrap();
    assert_eq!(c.index_entry_count(&index), 10);
}

#[test]
fn pair_index_helpers_read_the_entries_alone() {
    let e = env();
    let c = e.coll("follows", None);
    // Without a pair index there is nothing to read.
    assert!(!c.index_pairs_start_with("src", "dst", "users/"));
    assert!(c.index_pairs("src", "dst", "users/a").is_none());
    c.create_index(
        "from_to".to_string(),
        vec!["src".to_string(), "dst".to_string()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    for (k, f, t) in [
        ("e1", "users/a", "users/c"),
        ("e2", "users/a", "users/b"),
        ("e3", "users/b", "users/a"),
    ] {
        c.insert(json!({"_key": k, "src": f, "dst": t})).unwrap();
    }
    assert!(c.index_pairs_start_with("src", "dst", "users/"));
    assert!(!c.index_pairs_start_with("src", "dst", "groups/"));
    assert_eq!(
        c.index_pairs("src", "dst", "users/a").unwrap(),
        [
            ("users/b".to_string(), "e2".to_string()),
            ("users/c".to_string(), "e1".to_string())
        ]
    );
    assert!(c.index_pairs("src", "dst", "users/z").unwrap().is_empty());
}

#[test]
fn trigram_candidates_narrow_or_give_up() {
    use solidb::storage::index::text_trigrams;
    let e = env();
    let c = e.coll("names", None);
    c.create_index(
        "tri".to_string(),
        vec!["name".to_string()],
        IndexType::Trigram,
        false,
    )
    .unwrap();
    c.create_index(
        "plain".to_string(),
        vec!["code".to_string()],
        IndexType::Hash,
        false,
    )
    .unwrap();
    for (k, name) in [("a", "Acme SARL"), ("b", "Bolt SARL"), ("c", "Crane Inc")] {
        c.insert(json!({"_key": k, "name": name, "code": k}))
            .unwrap();
    }
    let tri = c.get_index("tri").unwrap();
    let plain = c.get_index("plain").unwrap();
    let keys = |docs: Vec<solidb::storage::Document>| {
        let mut k: Vec<String> = docs.into_iter().map(|d| d.key).collect();
        k.sort();
        k
    };
    assert_eq!(
        keys(
            c.index_trigram_candidates(&tri, &text_trigrams("sarl"), 1000)
                .unwrap()
        ),
        ["a", "b"]
    );
    assert_eq!(
        keys(
            c.index_trigram_candidates(&tri, &text_trigrams("acme"), 1000)
                .unwrap()
        ),
        ["a"]
    );
    // A trigram no document holds.
    assert!(c
        .index_trigram_candidates(&tri, &text_trigrams("zzz"), 1000)
        .unwrap()
        .is_empty());
    // Not a trigram index, or nothing to narrow with.
    assert!(c
        .index_trigram_candidates(&plain, &text_trigrams("sarl"), 1000)
        .is_none());
    assert!(c
        .index_trigram_candidates(&tri, &Default::default(), 1000)
        .is_none());
    // More candidates than the caller can take: it scans instead.
    assert!(c
        .index_trigram_candidates(&tri, &text_trigrams("sarl"), 1)
        .is_none());
}

#[test]
fn scan_raw_skips_limits_and_checks_its_budget() {
    use solidb::storage::raw_rows::RawShape;
    let e = env();
    let c = e.coll("rawscan", None);
    let docs: Vec<Value> = (0..5000)
        .map(|i| json!({"_key": format!("r{:05}", i), "n": i}))
        .collect();
    c.insert_batch(docs).unwrap();
    let shape = RawShape::Single("n".to_string());

    assert_eq!(
        c.scan_raw(0, Some(0), &shape, |_| Ok(()))
            .unwrap()
            .unwrap()
            .0,
        0
    );
    let mut checks = Vec::new();
    let (rows, bytes) = c
        .scan_raw(10, None, &shape, |n| {
            checks.push(n);
            Ok(())
        })
        .unwrap()
        .unwrap();
    assert_eq!(rows, 4990);
    assert_eq!(checks, [4096]);
    // The first row is the eleventh document.
    let first: i64 = rmp_serde::from_slice(&bytes[..1]).unwrap();
    assert_eq!(first, 10);

    let (rows, _) = c
        .scan_raw(4995, Some(3), &shape, |_| Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(rows, 3);
    let over = c.scan_raw(0, None, &shape, |_| {
        Err(DbError::BadRequest("row budget".to_string()))
    });
    assert!(err_text(over).contains("row budget"));
}

// ============================================================== fulltext search

#[test]
fn fulltext_search_skips_stale_entries_and_filters_fields() {
    let e = env();
    let c = e.coll("library", None);
    c.create_fulltext_index(
        "ft".to_string(),
        vec!["title".to_string(), "body".to_string()],
        Some(3),
    )
    .unwrap();
    c.insert(json!({"_key": "t", "title": "harbour lights", "body": "a quiet evening"}))
        .unwrap();
    c.insert(json!({"_key": "b", "title": "evening news", "body": "harbour storm"}))
        .unwrap();
    // An entry whose document is not there.
    c.update_fulltext_on_insert("ghost", &json!({"title": "harbour phantom"}))
        .unwrap();
    let all: Vec<String> = c
        .fulltext_search("harbour", None, 10)
        .unwrap()
        .into_iter()
        .map(|m| m.doc_key)
        .collect();
    assert_eq!(all.len(), 2, "{:?}", all);
    assert!(!all.contains(&"ghost".to_string()));
    assert!(c.fulltext_search("phantom", None, 10).unwrap().is_empty());

    // Only the title is searched.
    let titled = c
        .fulltext_search("harbour", Some(vec!["title".to_string()]), 10)
        .unwrap();
    assert_eq!(titled.len(), 1);
    assert_eq!(titled[0].doc_key, "t");
    assert_eq!(titled[0].field, "title");
}

#[test]
fn a_phrase_search_scores_a_bounded_pool() {
    let e = env();
    let c = e.coll("pages", None);
    c.create_fulltext_index("ft".to_string(), vec!["text".to_string()], Some(2))
        .unwrap();
    let mut docs: Vec<Value> = (0..150)
        .map(|i| json!({"_key": format!("p{:03}", i), "text": format!("the base de donnees number {}", i)}))
        .collect();
    // The words apart: not the phrase.
    docs.push(json!({"_key": "apart", "text": "donnees in a base far away"}));
    c.insert_batch(docs).unwrap();
    let hits = c
        .fulltext_search_fuzzy("base donnees", None, 5, 0, Some(1))
        .unwrap();
    assert_eq!(hits.len(), 5);
    assert!(hits.iter().all(|h| h.doc_key.starts_with('p')));
    // A fuzzy word still finds the phrase.
    let fuzzy = c
        .fulltext_search_fuzzy("basse donnees", None, 3, 1, Some(1))
        .unwrap();
    assert_eq!(fuzzy.len(), 3);
}

// ============================================================== raw writes

fn canonical(v: Value) -> solidb::storage::raw_write::CanonicalDoc {
    let bytes = rmp_serde::to_vec(&v).unwrap();
    solidb::storage::raw_write::canonical_document(&bytes, 0).expect("a canonical map")
}

#[test]
fn raw_writes_check_keys_unique_values_and_index_changes() {
    let e = env();
    let c = e.coll("rawdocs", None);
    c.create_index(
        "uniq_email".to_string(),
        vec!["email".to_string()],
        IndexType::Hash,
        true,
    )
    .unwrap();
    let meta = c
        .raw_write_ready()
        .expect("a plain collection takes raw writes");

    let (key, reply) = c
        .insert_raw(
            &meta,
            None,
            &canonical(json!({"_key": "a", "email": "a@x"})),
        )
        .unwrap()
        .unwrap();
    assert_eq!(key, "a");
    let reply: Value = rmp_serde::from_slice(&reply).unwrap();
    assert_eq!(reply["email"], json!("a@x"));
    assert_eq!(reply["_key"], json!("a"));
    assert_eq!(c.get("a").unwrap().data["email"], json!("a@x"));

    // An existing key, and an existing unique value.
    let again = c
        .insert_raw(&meta, None, &canonical(json!({"_key": "a"})))
        .unwrap();
    assert!(again.is_err());
    let taken = c
        .insert_raw(&meta, Some("other"), &canonical(json!({"email": "a@x"})))
        .unwrap();
    assert!(taken.is_err());

    // Batches: a value repeated inside the batch, a key repeated, a key taken.
    let repeated = c
        .insert_batch_raw(
            &meta,
            &[
                canonical(json!({"_key": "b", "email": "b@x"})),
                canonical(json!({"_key": "c", "email": "b@x"})),
            ],
        )
        .unwrap();
    assert!(err_text(repeated).contains("repeats a unique value"));
    let dup_key = c
        .insert_batch_raw(
            &meta,
            &[
                canonical(json!({"_key": "d"})),
                canonical(json!({"_key": "d"})),
            ],
        )
        .unwrap();
    assert!(err_text(dup_key).contains("Duplicate _key"));
    let exists = c
        .insert_batch_raw(&meta, &[canonical(json!({"_key": "a"}))])
        .unwrap();
    assert!(exists.is_err());
    assert_eq!(c.insert_batch_raw(&meta, &[]).unwrap().unwrap(), 0);
    let written = c
        .insert_batch_raw(
            &meta,
            &[
                canonical(json!({"email": "e@x"})),
                canonical(json!({"email": "f@x"})),
            ],
        )
        .unwrap()
        .unwrap();
    assert_eq!(written, 2);
    assert_eq!(c.count(), 3);

    // A raw merge, and one of a document that is not there.
    let merged = c
        .merge_update_raw(&meta, "a", &canonical(json!({"name": "Ann"})))
        .unwrap()
        .unwrap();
    let merged: Value = rmp_serde::from_slice(&merged).unwrap();
    assert_eq!(merged["name"], json!("Ann"));
    assert_eq!(merged["email"], json!("a@x"));
    assert!(matches!(
        c.merge_update_raw(&meta, "nope", &canonical(json!({"x": 1}))),
        Some(Err(DbError::DocumentNotFound(_)))
    ));

    // Definitions changed since `meta` was read: the caller is sent the
    // decoded way, and nothing is written.
    c.create_index(
        "by_name".to_string(),
        vec!["name".to_string()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    assert!(c
        .insert_raw(&meta, None, &canonical(json!({"_key": "late"})))
        .is_none());
    assert!(c
        .insert_batch_raw(&meta, &[canonical(json!({"_key": "late2"}))])
        .is_none());
    assert!(c.get("late").is_err());
    assert!(c.get("late2").is_err());
}

#[test]
fn raw_writes_are_not_offered_where_a_decoded_document_is_needed() {
    let e = env();
    let versioned = e.coll("rv", None);
    versioned.enable_versioning().unwrap();
    assert!(versioned.raw_write_ready().is_none());
    let schema = e.coll("rs", None);
    schema
        .set_json_schema(CollectionSchema::new(
            "s".to_string(),
            json!({"type": "object"}),
            SchemaValidationMode::Strict,
        ))
        .unwrap();
    assert!(schema.raw_write_ready().is_none());
    let series = e.coll("rt", Some("timeseries"));
    assert!(series.refuses_updates());
    assert!(!e.coll("rd", None).refuses_updates());
}

// ============================================================== filters

#[test]
fn bloom_and_cuckoo_filters_answer_after_a_restart_and_after_a_drop() {
    let tmp = TempDir::new().unwrap();
    {
        let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
        engine.initialize().unwrap();
        engine.create_database("app".to_string()).unwrap();
        let db = engine.get_database("app").unwrap();
        db.create_collection("tags".to_string(), None).unwrap();
        let c = db.get_collection("tags").unwrap();
        c.insert(json!({"_key": "a", "tag": "red"})).unwrap();
        c.create_index(
            "bloom".to_string(),
            vec!["tag".to_string()],
            IndexType::Bloom,
            false,
        )
        .unwrap();
        assert!(c.bloom_check("bloom", &json!("red").to_string()));
    }
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    let db = engine.get_database("app").unwrap();
    let c = db.get_collection("tags").unwrap();
    // Read back from what the index creation saved.
    assert!(c.bloom_check("bloom", &json!("red").to_string()));
    assert!(!c.bloom_check("bloom", &json!("a value never indexed").to_string()));

    c.cuckoo_insert("cuckoo", "x");
    assert!(c.cuckoo_check("cuckoo", "x"));
    c.cuckoo_delete("cuckoo", "x");
    assert!(!c.cuckoo_check("cuckoo", "x"));

    db.delete_collection("tags").unwrap();
    // Gone: the filters answer "maybe", and nothing can be loaded.
    assert!(c.bloom_check("never-loaded", "x"));
    assert!(c.get_or_create_bloom_filter("never-loaded").is_err());
    assert!(c.cuckoo_check("never-loaded", "x"));
}

// ============================================================== committed operations

fn op_insert(key: &str, data: Value) -> solidb::transaction::Operation {
    solidb::transaction::Operation::Insert {
        database: "app".to_string(),
        collection: "ops".to_string(),
        key: key.to_string(),
        data,
    }
}

#[test]
fn applied_operations_are_checked_against_what_is_stored() {
    use solidb::transaction::Operation;
    let e = env();
    let c = e.coll("ops", None);
    let a = c.insert(json!({"_key": "a", "n": 1})).unwrap().to_value();

    // An insert over an existing key.
    let r = c.apply_transaction_operations(vec![op_insert("a", json!({"_key": "a"}))]);
    assert!(
        matches!(&r, Err(DbError::TransactionConflict(m)) if m.contains("already exists")),
        "{:?}",
        r
    );

    // An update based on a revision that moved.
    let mut stale = a.clone();
    stale["_rev"] = json!("not-the-rev");
    let r = c.apply_transaction_operations(vec![Operation::Update {
        database: "app".to_string(),
        collection: "ops".to_string(),
        key: "a".to_string(),
        old_data: stale,
        new_data: json!({"_key": "a", "n": 2}),
    }]);
    assert!(
        matches!(&r, Err(DbError::TransactionConflict(m)) if m.contains("modified")),
        "{:?}",
        r
    );

    // A delete of what is not there.
    let r = c.apply_transaction_operations(vec![Operation::Delete {
        database: "app".to_string(),
        collection: "ops".to_string(),
        key: "gone".to_string(),
        old_data: json!({"_key": "gone", "_rev": "x"}),
    }]);
    assert!(
        matches!(&r, Err(DbError::TransactionConflict(m)) if m.contains("deleted")),
        "{:?}",
        r
    );

    // Inserted, updated and deleted in one go: each step sees the last.
    let ops = vec![
        op_insert("b", json!({"_key": "b", "_rev": "r1", "n": 1})),
        Operation::Update {
            database: "app".to_string(),
            collection: "ops".to_string(),
            key: "b".to_string(),
            old_data: json!({"_key": "b", "_rev": "r1"}),
            new_data: json!({"_key": "b", "_rev": "r2", "n": 2}),
        },
        // Based on a revision the batch already replaced.
        Operation::Update {
            database: "app".to_string(),
            collection: "ops".to_string(),
            key: "b".to_string(),
            old_data: json!({"_key": "b", "_rev": "r1"}),
            new_data: json!({"_key": "b", "_rev": "r3", "n": 3}),
        },
    ];
    let r = c.apply_transaction_operations(ops);
    assert!(
        matches!(&r, Err(DbError::TransactionConflict(m)) if m.contains("modified")),
        "{:?}",
        r
    );
    assert!(c.get("b").is_err());

    let ops = vec![
        op_insert("c", json!({"_key": "c", "_rev": "r1", "n": 1})),
        Operation::Delete {
            database: "app".to_string(),
            collection: "ops".to_string(),
            key: "c".to_string(),
            old_data: json!({"_key": "c", "_rev": "r1"}),
        },
        Operation::Delete {
            database: "app".to_string(),
            collection: "ops".to_string(),
            key: "c".to_string(),
            old_data: json!({"_key": "c", "_rev": "r1"}),
        },
    ];
    let r = c.apply_transaction_operations(ops);
    assert!(
        matches!(&r, Err(DbError::TransactionConflict(m)) if m.contains("deleted")),
        "{:?}",
        r
    );

    // Blob operations are not this path's: ignored.
    c.apply_transaction_operations(vec![
        op_insert("d", json!({"_key": "d", "n": 4})),
        Operation::DeleteBlob {
            database: "app".to_string(),
            collection: "ops".to_string(),
            key: "d".to_string(),
        },
    ])
    .unwrap();
    assert_eq!(c.get("d").unwrap().data["n"], json!(4));
    assert_eq!(c.count(), 2);
}

#[test]
fn staged_documents_list_what_a_transaction_wrote() {
    let e = env();
    e.engine.initialize_transactions().unwrap();
    let c = e.coll("staging", None);
    let other = e.coll("elsewhere", None);
    c.insert(json!({"_key": "u", "n": 1})).unwrap();
    c.insert(json!({"_key": "d", "n": 1})).unwrap();
    let id = in_tx(&e, |tx, wal, locks| {
        c.insert_tx(tx, wal, locks, json!({"_key": "i", "n": 1}))
            .unwrap();
        c.update_tx(tx, wal, locks, "u", json!({"n": 2})).unwrap();
        c.delete_tx(tx, wal, locks, "d").unwrap();
        other
            .insert_tx(tx, wal, locks, json!({"_key": "x"}))
            .unwrap();

        let staged = c.tx_staged_documents(tx);
        assert_eq!(staged.len(), 3);
        assert_eq!(staged["i"].as_ref().unwrap()["n"], json!(1));
        assert_eq!(staged["u"].as_ref().unwrap()["n"], json!(2));
        assert!(staged["d"].is_none());
        assert!(matches!(c.tx_staged_document(tx, "d"), Some(None)));
        assert_eq!(
            c.tx_staged_document(tx, "u").unwrap().unwrap().data["n"],
            json!(2)
        );
        assert!(c.tx_staged_document(tx, "untouched").is_none());
        // A second delete of what the transaction deleted.
        assert!(matches!(
            c.delete_tx(tx, wal, locks, "d"),
            Err(DbError::DocumentNotFound(_))
        ));
        // A guarded update against the staged revision.
        let staged_rev = c.tx_staged_document(tx, "u").unwrap().unwrap().rev;
        assert!(c
            .update_tx_if_unchanged(tx, wal, locks, "u", json!({"n": 3}), "stale")
            .unwrap()
            .is_none());
        assert!(c
            .update_tx_if_unchanged(tx, wal, locks, "u", json!({"n": 3}), &staged_rev)
            .unwrap()
            .is_some());
    });
    e.engine.commit_transaction(id).unwrap();
    assert_eq!(c.get("u").unwrap().data["n"], json!(3));
    assert!(c.get("d").is_err());
    assert!(other.get("x").is_ok());
}

// ============================================================== smaller paths

#[test]
fn counter_guards_refuse_changed_numbers() {
    let e = env();
    e.engine.initialize_transactions().unwrap();
    let c = e.coll("numbered", None);
    // Without a counter the guards let everything through.
    c.refuse_unnumbered("it replaces").unwrap();
    c.numbers_unchanged(&json!({"n": 1}), &json!({"n": 2}))
        .unwrap();
    let mut free = json!({"n": 2});
    c.keep_numbers(&json!({"n": 1}), &mut free).unwrap();
    assert_eq!(free["n"], json!(2));

    c.add_counter(counter_spec(json!({"field": "n"}))).unwrap();
    let first = c.insert(json!({"_key": "a"})).unwrap();
    assert_eq!(first.data["n"], json!(1));

    let r = c.refuse_unnumbered("it replaces");
    assert!(
        matches!(&r, Err(DbError::ConflictError(m)) if m.contains("deleted meanwhile")),
        "{:?}",
        r
    );
    assert!(
        err_text(c.numbers_unchanged(&json!({"n": 1}), &json!({"n": 2})))
            .contains("cannot be changed")
    );
    let mut changed = json!({"n": 5});
    assert!(err_text(c.keep_numbers(&json!({"n": 1}), &mut changed)).contains("cannot be changed"));
    // A field left out keeps the number it had.
    let mut left_out = json!({"other": true});
    c.keep_numbers(&json!({"n": 1}), &mut left_out).unwrap();
    assert_eq!(left_out["n"], json!(1));

    // A transaction that only updates and deletes takes no number.
    c.insert(json!({"_key": "b"})).unwrap();
    let id = in_tx(&e, |tx, wal, locks| {
        c.update_tx(tx, wal, locks, "a", json!({"paid": true}))
            .unwrap();
        c.delete_tx(tx, wal, locks, "b").unwrap();
    });
    e.engine.commit_transaction(id).unwrap();
    assert_eq!(c.get("a").unwrap().data["paid"], json!(true));
    assert_eq!(c.insert(json!({})).unwrap().data["n"], json!(3));
}

#[test]
fn versioning_and_row_policy_set_from_elsewhere() {
    let e = env();
    let c = e.coll("policy", None);
    for payload in [None, Some(&b"{}"[..]), Some(&b"nope"[..])] {
        assert!(err_text(c.apply_versioning(payload)).contains("no `enabled`"));
    }
    c.apply_versioning(Some(br#"{"enabled": true}"#)).unwrap();
    assert!(c.is_versioned());
    c.apply_versioning(Some(br#"{"enabled": false}"#)).unwrap();
    assert!(!c.is_versioned());

    assert_eq!(c.get_row_policy(), None);
    c.set_row_policy(Some("doc.owner == CURRENT_USER()"))
        .unwrap();
    assert_eq!(
        c.get_row_policy().as_deref(),
        Some("doc.owner == CURRENT_USER()")
    );
    c.set_row_policy(None).unwrap();
    assert_eq!(c.get_row_policy(), None);
}

#[test]
fn a_ttl_pass_cascades_into_the_children_of_expired_parents() {
    let e = env();
    let parents = e.coll("leases", None);
    let children = e.coll("holds", None);
    parents
        .create_ttl_index("ttl".to_string(), "until".to_string(), 0)
        .unwrap();
    children
        .add_foreign_key(ForeignKeySpec::new("lease", "leases", OnDelete::Cascade))
        .unwrap();
    parents
        .insert(json!({"_key": "old", "until": 1_000}))
        .unwrap();
    parents
        .insert(json!({"_key": "new", "until": 4_000_000_000u64}))
        .unwrap();
    children
        .insert(json!({"_key": "h1", "lease": "old"}))
        .unwrap();
    children
        .insert(json!({"_key": "h2", "lease": "new"}))
        .unwrap();

    assert_eq!(parents.cleanup_all_expired_documents().unwrap(), 1);
    assert!(parents.get("old").is_err());
    assert!(children.get("h1").is_err());
    assert!(children.get("h2").is_ok());
    // Nothing left to expire.
    assert_eq!(parents.cleanup_all_expired_documents().unwrap(), 0);
}

// ============================================================== more index reads

#[test]
fn index_raw_eq_writes_rows_from_the_index_hits() {
    use solidb::storage::raw_rows::RawShape;
    let e = env();
    let c = e.coll("rawidx", None);
    c.create_index(
        "by_team".to_string(),
        vec!["team".to_string()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    for (k, team) in [("a", "red"), ("b", "red"), ("c", "blue")] {
        c.insert(json!({"_key": k, "team": team, "name": k.to_uppercase()}))
            .unwrap();
    }
    let shape = RawShape::Single("name".to_string());
    let (n, body, seen) = c
        .index_raw_eq("team", &json!("red"), 0, 10, &shape, |_| Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!((n, seen), (2, true));
    // Two one-letter strings, in index (key) order.
    assert_eq!(body, [0xa1, b'A', 0xa1, b'B']);
    // Past the end: nothing written, but the value is held.
    let (n, body, seen) = c
        .index_raw_eq("team", &json!("red"), 5, 10, &shape, |_| Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!((n, body.len(), seen), (0, 0, true));
    let (_, _, seen) = c
        .index_raw_eq("team", &json!("green"), 0, 10, &shape, |_| Ok(()))
        .unwrap()
        .unwrap();
    assert!(!seen);
    assert!(c
        .index_raw_eq("name", &json!("A"), 0, 10, &shape, |_| Ok(()))
        .unwrap()
        .is_none());
    // A key whose document is not there: the caller reads the ordinary way.
    assert!(c
        .raw_rows_of(&[b"doc:zz".to_vec()], &shape)
        .unwrap()
        .is_none());
}

#[test]
fn composite_scans_bound_cap_and_decline() {
    let e = env();
    let c = e.coll("compo", None);
    c.create_index(
        "ab".to_string(),
        vec!["a".to_string(), "b".to_string()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    for (k, a, b) in [
        ("k1", "x", 1),
        ("k2", "x", 3),
        ("k3", "x", 5),
        ("k4", "y", 2),
    ] {
        c.insert(json!({"_key": k, "a": a, "b": b})).unwrap();
    }
    let index = c.get_index("ab").unwrap();
    let keys = |docs: Option<Vec<solidb::storage::Document>>| {
        let mut k: Vec<String> = docs.unwrap().into_iter().map(|d| d.key).collect();
        k.sort();
        k
    };
    let (lo, hi) = (json!(2), json!(5));
    assert_eq!(
        keys(c.index_scan_composite(
            &index,
            &[json!("x")],
            Some((&lo, true)),
            Some((&hi, true)),
            100,
            true
        )),
        ["k2", "k3"]
    );
    // Capped.
    assert_eq!(
        keys(c.index_scan_composite(&index, &[json!("x")], None, None, 1, true)).len(),
        1
    );
    // An empty range.
    assert!(keys(c.index_scan_composite(
        &index,
        &[json!("x")],
        Some((&hi, true)),
        Some((&lo, true)),
        100,
        true
    ))
    .is_empty());
    // Declined: a complex value, or every field fixed and a range besides.
    assert!(c
        .index_scan_composite(&index, &[json!([1])], None, None, 100, true)
        .is_none());
    assert!(c
        .index_scan_composite(
            &index,
            &[json!("x"), json!(1)],
            Some((&lo, true)),
            None,
            100,
            true
        )
        .is_none());
}

#[test]
fn partitions_of_a_small_collection_still_cover_it() {
    let e = env();
    let c = e.coll("tiny", None);
    c.insert(json!({"_key": "only"})).unwrap();
    let parts = c.doc_partitions(4);
    assert!(!parts.is_empty() && parts.len() <= 4);
    let only = b"doc:only".to_vec();
    assert_eq!(
        parts
            .iter()
            .filter(|(lo, hi)| &only >= lo && &only < hi)
            .count(),
        1
    );
    for k in ["apple", "mango", "zebra"] {
        c.insert(json!({"_key": k})).unwrap();
    }
    for n in [2usize, 3, 8] {
        let parts = c.doc_partitions(n);
        assert!(!parts.is_empty() && parts.len() <= n);
        for doc in c.all() {
            let key = [b"doc:".as_slice(), doc.key.as_bytes()].concat();
            assert_eq!(
                parts
                    .iter()
                    .filter(|(lo, hi)| &key >= lo && &key < hi)
                    .count(),
                1
            );
        }
    }
}

#[test]
fn ten_thousand_documents_rebuild_and_drop_in_batches() {
    let e = env();
    let c = e.coll("big", None);
    let docs: Vec<Value> = (0..10_000)
        .map(|i| {
            json!({
                "_key": format!("b{:05}", i),
                "n": i,
                "loc": [(i % 90) as f64, (i % 180) as f64],
                "w": format!("w{}", i),
            })
        })
        .collect();
    c.insert_batch(docs).unwrap();
    c.create_index(
        "by_n".to_string(),
        vec!["n".to_string()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    c.create_geo_index("geo".to_string(), "loc".to_string())
        .unwrap();
    c.create_fulltext_index("ft".to_string(), vec!["w".to_string()], Some(2))
        .unwrap();

    assert_eq!(c.rebuild_all_indexes().unwrap(), 10_000);
    assert_eq!(index_keys(&c, "n", json!(9_999)), ["b09999"]);
    assert_eq!(c.list_geo_indexes()[0].indexed_documents, 10_000);
    assert_eq!(
        c.fulltext_search("w1234", None, 3).unwrap()[0].doc_key,
        "b01234"
    );

    c.drop_index("by_n").unwrap();
    assert!(c.get_index("by_n").is_none());
    assert!(c.index_lookup_eq("n", &json!(5)).is_none());
}

#[test]
fn canonical_documents_from_every_header_form() {
    use solidb::storage::raw_write::{canonical_document, merge_fields, KeyField};
    let fields = |bytes: &[u8]| {
        canonical_document(bytes, 0)
            .map(|d| (rmp_serde::from_slice::<Value>(&d.data).unwrap(), d.key))
    };
    // map32 header, str16 and str32 keys, array32 and map32 values.
    assert_eq!(
        fields(&[0xdf, 0, 0, 0, 1, 0xa1, b'x', 0x01]),
        Some((json!({"x": 1}), KeyField::Absent))
    );
    assert_eq!(
        fields(&[0x82, 0xda, 0, 1, b'k', 0x02, 0xdb, 0, 0, 0, 1, b'l', 0x03]),
        Some((json!({"k": 2, "l": 3}), KeyField::Absent))
    );
    assert_eq!(
        fields(&[0x81, 0xa1, b'a', 0xdd, 0, 0, 0, 2, 0x01, 0x02]),
        Some((json!({"a": [1, 2]}), KeyField::Absent))
    );
    assert_eq!(
        fields(&[0x81, 0xa1, b'm', 0xdf, 0, 0, 0, 1, 0xa1, b'z', 0xc3]),
        Some((json!({"m": {"z": true}}), KeyField::Absent))
    );
    // `_key` held as str16 and str32, and as something else.
    let key16 = [&[0x81, 0xa4][..], b"_key", &[0xda, 0, 2, b'a', b'b']].concat();
    assert_eq!(
        fields(&key16),
        Some((json!({}), KeyField::Str("ab".to_string())))
    );
    let key32 = [&[0x81, 0xa4][..], b"_key", &[0xdb, 0, 0, 0, 1, b'c']].concat();
    assert_eq!(
        fields(&key32),
        Some((json!({}), KeyField::Str("c".to_string())))
    );
    let key_int = [&[0x81, 0xa4][..], b"_key", &[0x07]].concat();
    assert_eq!(fields(&key_int), Some((json!({}), KeyField::Other)));
    // Keys out of order, one repeated: sorted, the last value kept.
    assert_eq!(
        fields(&[0x83, 0xa1, b'b', 0x01, 0xa1, b'a', 0x02, 0xa1, b'b', 0x03]),
        Some((json!({"a": 2, "b": 3}), KeyField::Absent))
    );
    // What it refuses: not a map, trailing bytes, binary, a length past the end.
    assert!(fields(&[0x91, 0x01]).is_none());
    assert!(fields(&[0x80, 0x00]).is_none());
    assert!(fields(&[0x81, 0xa1, b'b', 0xc4, 0x01, 0x00]).is_none());
    assert!(fields(&[0xde, 0x00, 0x09, 0xa1, b'a']).is_none());
    assert!(fields(&[0x81, 0x05, 0x01]).is_none());

    // A merge over stored fields: changes win, others stay.
    let old = rmp_serde::to_vec(&json!({"a": 1, "b": 2})).unwrap();
    let changes = rmp_serde::to_vec(&json!({"b": 3, "c": 4})).unwrap();
    let merged = merge_fields(&old, &changes).unwrap();
    assert_eq!(
        rmp_serde::from_slice::<Value>(&merged).unwrap(),
        json!({"a": 1, "b": 3, "c": 4})
    );
    // Stored fields holding a system name are not merged this way.
    let system = rmp_serde::to_vec(&json!({"_rev": "x"})).unwrap();
    assert!(merge_fields(&system, &changes).is_none());
    assert!(merge_fields(&[0x91, 0x01], &changes).is_none());
}

#[test]
fn a_raw_insert_with_a_key_that_is_not_a_string_is_left_to_the_decoded_path() {
    let e = env();
    let c = e.coll("rawkeys", None);
    let meta = c.raw_write_ready().unwrap();
    let doc = canonical(json!({"_key": 5, "v": 1}));
    assert!(c.insert_raw(&meta, None, &doc).is_none());
    assert!(c.insert_batch_raw(&meta, &[doc]).is_none());
    assert_eq!(c.count(), 0);
}

#[test]
fn versions_of_keys_that_extend_another_are_stepped_over() {
    let e = env();
    let c = e.coll("vkeys", None);
    c.enable_versioning().unwrap();
    // `a:fffff`'s versions sort among those of `a`, inside its bounds.
    c.insert(json!({"_key": "a", "v": 1})).unwrap();
    c.insert(json!({"_key": "a:fffff", "v": 2})).unwrap();
    c.update("a:fffff", json!({"v": 3})).unwrap();
    // Before any version of `a`: the walk passes the others and finds none.
    assert_eq!(c.get_as_of("a", 1).unwrap(), None);
    assert_eq!(c.doc_history("a").len(), 1);
    assert_eq!(c.doc_history("a:fffff").len(), 2);
    c.prune_versions("a");
    assert_eq!(c.doc_history("a:fffff").len(), 2);
    assert_eq!(c.get_as_of("a", u64::MAX).unwrap().unwrap()["v"], json!(1));
}

#[test]
fn blob_deletes_spare_keys_that_extend_the_one_deleted() {
    let e = env();
    let c = e.coll("bins", Some("blob"));
    c.put_blob_chunk("k", 0, b"k0").unwrap();
    c.put_blob_chunk("k", 1, b"k1").unwrap();
    c.put_blob_chunk("k:x", 0, b"kx0").unwrap();
    c.put_blob_chunk_tmp("up", 0, b"t0").unwrap();
    c.put_blob_chunk_tmp("up:2", 0, b"t20").unwrap();

    c.delete_blob_data("k").unwrap();
    assert_eq!(c.get_blob_chunk("k", 0).unwrap(), None);
    assert_eq!(c.get_blob_chunk("k", 1).unwrap(), None);
    assert_eq!(
        c.get_blob_chunk("k:x", 0).unwrap().as_deref(),
        Some(&b"kx0"[..])
    );
    // Nothing left under `k`: a second delete changes nothing.
    c.delete_blob_data("k").unwrap();

    c.delete_upload_chunks("up").unwrap();
    assert!(c.finalize_blob_upload("up", "final", 1).is_err());
    assert_eq!(c.finalize_blob_upload("up:2", "final2", 1).unwrap(), [3]);
    assert_eq!(c.chunk_count(), 2);
}
