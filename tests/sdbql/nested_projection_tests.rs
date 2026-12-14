//! A scan that reads only members of a document's objects decodes only those
//! members (`projection::scan_paths`, `raw_rows::PathTree`):
//! `d.listing.sort_identifier` no longer decodes all of `listing`, and
//! neither does `f.kind` after `LET f = d.listing ?? {}`. Every query here is
//! run as written and with the loop variable read whole (`LET w = d`, after
//! which the scan decodes whole documents): the rows, their order and the
//! errors must be the same, whatever shape the documents have.

use serde_json::{json, Value};
use solidb::sdbql::{parse, QueryExecutor};
use solidb::storage::StorageEngine;
use tempfile::TempDir;

fn engine() -> (StorageEngine, TempDir) {
    let tmp = TempDir::new().expect("temp dir");
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).expect("engine");
    engine.create_collection("acts".to_string(), None).unwrap();
    let acts = engine.get_collection("acts").unwrap();
    let mut docs: Vec<Value> = (0..300)
        .map(|i| {
            let status = ["TODO", "DONE", "ONGOING"][i % 3];
            let kind = ["ACTION", "RISK"][i % 2];
            json!({
                "_key": format!("a{i:04}"),
                "status": status,
                "listing": {
                    "kind": kind,
                    "sort_identifier": format!("ac{}", (i * 7) % 300),
                    "names": {"fr": format!("action {i}"), "en": format!("action {i}")},
                    "search": {"fr": "long text ".repeat(8)},
                    "a.b": i,
                    "a": {"b": -(i as i64)},
                },
                "tasks": [{"name": "one", "done": i % 2 == 0}],
            })
        })
        .collect();
    // Objects that are not objects, or not there.
    docs.extend([
        json!({"_key": "odd-missing", "status": "TODO"}),
        json!({"_key": "odd-null", "status": "TODO", "listing": null}),
        json!({"_key": "odd-string", "status": "TODO", "listing": "flat"}),
        json!({"_key": "odd-array", "status": "TODO", "listing": [{"kind": "ACTION"}]}),
        json!({"_key": "odd-empty", "status": "TODO", "listing": {}}),
        json!({"_key": "odd-names", "status": "TODO", "listing": {"names": "x", "kind": 7}}),
    ]);
    acts.insert_batch(docs).unwrap();
    (engine, tmp)
}

fn run(engine: &StorageEngine, q: &str) -> Result<Vec<Value>, String> {
    let query = parse(q).unwrap_or_else(|e| panic!("parse failed for {q}: {e:?}"));
    QueryExecutor::new(engine)
        .execute(&query)
        .map_err(|e| e.to_string())
}

/// `FOR d IN acts <body>`, and the same with `d` read whole.
fn same(engine: &StorageEngine, body: &str) {
    let projected = format!("FOR d IN acts {body}");
    let whole = format!("FOR w IN acts LET d = w {body}");
    assert_eq!(run(engine, &projected), run(engine, &whole), "{body}");
}

#[test]
fn nested_reads_answer_what_whole_documents_answer() {
    let (engine, _tmp) = engine();
    for body in [
        "RETURN {k: d._key, s: d.status, t: d.listing.sort_identifier}",
        "FILTER d.status != 'DONE' RETURN [d._key, d.listing.kind, d.listing.names.fr]",
        "RETURN [d._key, d.listing.missing, d.listing.names.en.deeper]",
        "SORT d.listing.sort_identifier RETURN d._key",
        "FILTER d.listing.kind == 'RISK' RETURN d._key",
        "RETURN [d._key, d.listing['a.b'], d.listing.a.b]",
        "RETURN [d._key, d.tasks[0].name, d.listing.kind]",
        "RETURN [d._key, d.listing?.names?.fr, d.listing.kind]",
        "RETURN [d._key, d.listing.kind, d.listing]",
        "RETURN [d._key, HAS(d.listing, 'kind'), d.listing.kind]",
    ] {
        same(&engine, body);
    }
}

#[test]
fn aliases_answer_what_whole_documents_answer() {
    let (engine, _tmp) = engine();
    for body in [
        "LET f = d.listing ?? {} RETURN {k: d._key, kind: f.kind, t: f.sort_identifier}",
        "LET f = d.listing ?? {} LET v = f.sort_identifier == '' ? null : f.sort_identifier \
         RETURN [d._key, v, v == null ? 1 : 0]",
        "LET f = d.listing LET n = f.names RETURN [d._key, n.fr]",
        "LET f = d.listing ?? {} RETURN [d._key, f]",
        "LET f = d.listing ?? {} RETURN [d._key, LENGTH(f), f.kind]",
        "LET f = d.listing.kind RETURN d._key",
        "LET f = d.listing ?? d.tasks RETURN [d._key, f.kind]",
        "LET f = d.listing FILTER f.kind == 'ACTION' SORT f.sort_identifier LIMIT 5 RETURN d._key",
        "LET f = d.listing LET f = 1 RETURN [d._key, f, d.listing.kind]",
    ] {
        same(&engine, body);
    }
}

#[test]
fn the_shape_of_the_benchmark_query() {
    let (engine, _tmp) = engine();
    same(
        &engine,
        "FILTER d.status != 'x' \
         LET f = d.listing ?? {} \
         LET late = d.target_date != null AND d.target_date < '2026-06-01' \
         LET v = f.sort_identifier == '' ? null : f.sort_identifier \
         RETURN {k: d._key, s: d.status, a: late, kd: f.kind, f: v == null ? 1 : 0, v, \
                 t: f.sort_identifier, l: d.label_ids ?? []}",
    );
}

#[test]
fn literal_object_reads_preserve_missing_null_array_and_fallback_semantics() {
    let (engine, _tmp) = engine();
    for body in [
        "RETURN [HAS(d, 'listing'), GET(d, 'listing.kind', d.status), GET(d, 'tasks.0.name')]",
        "RETURN [GET(d.listing, 'a.b'), HAS(d.listing, 'a.b'), HAS(d.listing, 'kind')]",
        "RETURN [GET(d.listing, 'missing', d.listing.kind), GET(d.listing, 'names.fr')]",
        "LET l = d.listing ?? {} RETURN [GET(l, 'kind'), KEEP(l, ['names','a.b'])]",
        "LET n = GET(d, 'listing').names RETURN n.fr",
        "RETURN [GET(d.listing,'...'), GET(d.listing, ''), GET(d.listing, d.status)]",
        "RETURN [KEEP(d,'status','_key'), GET(d, '_id'), HAS(d,'_rev')]",
        "FILTER IS_OBJECT(d.listing) RETURN KEEP(d.listing, ['a.b','kind'])",
        "FILTER HAS(d.listing,'kind') COLLECT WITH COUNT INTO n RETURN n",
        "FILTER GET(d.listing,'kind') == 'RISK' COLLECT WITH COUNT INTO n RETURN n",
        "COLLECT k = GET(d,'listing.kind',d.status) WITH COUNT INTO n SORT k RETURN [k,n]",
        "COLLECT k = d.status INTO g = KEEP(d, ['status','_key']) SORT k RETURN [k,g]",
    ] {
        same(&engine, body);
    }
}

#[test]
fn primary_order_preserves_projected_rows_and_page_boundaries() {
    let (engine, _tmp) = engine();
    for field in ["_key", "_id"] {
        for direction in ["ASC", "DESC"] {
            for page in ["", "LIMIT 0", "LIMIT 6, 12", "LIMIT 304, 9", "LIMIT 400, 5"] {
                let body = format!(
                    "SORT d.{field} {direction} {page} RETURN [d._key, d._id, d._rev, \
                     GET(d,'listing.names.fr',d.status), HAS(d,'listing'), d.listing.kind]"
                );
                let projected = run(&engine, &format!("FOR d IN acts {body}")).unwrap();
                // Reading the document as a value disables partial decoding.
                let full = run(&engine, &format!("FOR w IN acts LET d = w {body}")).unwrap();
                assert_eq!(projected, full, "{body}");
            }
        }
    }
}

#[test]
fn sibling_keys_follow_each_stored_row_in_scans_pages_and_counts() {
    let (engine, _tmp) = engine();
    let acts = engine.get_collection("acts").unwrap();
    let rows = ["a", "b", "absent", "雪", "a.b", ""]
        .into_iter()
        .enumerate()
        .map(|(i, k)| {
            json!({
                "_key":format!("dyn{i}"), "key":k, "backup":"b",
                "o":{"a":{"b":1},"a.b":10,"b":null,"雪":3,"":4,"unrelated":i}
            })
        })
        .collect();
    acts.insert_batch(rows).unwrap();
    for body in [
        "FILTER HAS(d,'key') RETURN [GET(d.o,d.key,9),HAS(d.o,d.key),KEEP(d.o,d.key)]",
        "FILTER HAS(d,'key') LIMIT 6 RETURN GET(d.o,d.key,d.o.unrelated)",
        "FILTER HAS(d,'key') SORT d._key RETURN [GET(d.o,d.key),d.o]",
        "FILTER HAS(d,'key') RETURN [GET(d.o,d.key),GET(d.o,d.backup)]",
        "FILTER HAS(d,'key') SORT d._key RETURN KEEP(d.o,[d.key,d.backup])",
        "FILTER HAS(d,'key') SORT d._key RETURN [d._key,d._id,KEEP(d.o,d.key,d.backup),d.listing.kind]",
        "FILTER HAS(d,'key') RETURN KEEP(d.o,d.key,d.backup)",
        "FILTER HAS(d,'key') RETURN GET(d.o,d.key,GET(d.o,d.backup))",
        "FILTER HAS(d,'key') FILTER HAS(d.o,d.key) AND HAS(d.o,d.backup) COLLECT WITH COUNT INTO n RETURN n",
        "FILTER HAS(d,'key') RETURN [KEEP(d.o,d.key,d.backup),d.o]",
        "FILTER HAS(d,'key') RETURN [KEEP(d.o,d.key,d.backup),GET(d.listing,d.key)]",
        "FILTER HAS(d,'key') FILTER HAS(d.o,d.key) COLLECT WITH COUNT INTO n RETURN n",
        "FILTER HAS(d,'key') COLLECT v = GET(d.o,d.key,9) WITH COUNT INTO n SORT v RETURN [v,n]",
        "SORT d._key DESC LIMIT 6,6 RETURN GET(d.o,d.key,9)",
        "SORT d._key RETURN d.key == null ? false : HAS(d.o,d.key)",
        "RETURN GET(d.o,d.key,9)",
    ] {
        let projected = run(&engine, &format!("FOR d IN acts {body}")).unwrap();
        let full = run(&engine, &format!("FOR w IN acts LET d = w {body}")).unwrap();
        assert_eq!(projected, full, "{body}");
    }
}

#[test]
fn computed_member_keys_match_full_reads() {
    let (engine, _tmp) = engine();
    let acts = engine.get_collection("acts").unwrap();
    let rows = [json!("a"),json!("b"),json!("a.b"),json!("雪"),json!(null),json!(42),json!(["a"]),json!("missing")]
        .into_iter().enumerate().map(|(i, k)| json!({
            "_key":format!("computed{i}"),"key":k,
            "o":{"p_a_x":1,"p_b_x":null,"p_a.b_x":2,"p_a":{"b_x":3},"p_雪_x":4,"p__x":5,"p_42_x":6,"other":7}
        })).collect();
    acts.insert_batch(rows).unwrap();
    for body in [
        "SORT d._key RETURN [GET(d.o,CONCAT('p_',d.key,'_x'),9),HAS(d.o,CONCAT('p_',d.key,'_x')),KEEP(d.o,CONCAT('p_',d.key,'_x'))]",
        "FILTER HAS(d.o,CONCAT('p_',d.key,'_x')) COLLECT WITH COUNT INTO n RETURN n",
        "RETURN [GET(d.o,CONCAT('p_',d.key,'_x')),d.o]",
        "RETURN [GET(d.o,CONCAT('p_',d.key,'_x')),GET(d.o,CONCAT('p_',d.key))]",
    ] {
        let projected = run(&engine, &format!("FOR d IN acts {body}")).unwrap();
        let full = run(&engine, &format!("FOR w IN acts LET d = w {body}")).unwrap();
        assert_eq!(projected, full, "{body}");
    }
}
