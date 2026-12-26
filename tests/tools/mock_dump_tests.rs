//! `solidb-dump` against a scripted server: answers a real SoliDB does not
//! give on demand (a cursor that fails midway, a broken export stream, a
//! count that does not match, metadata from an older server) and what the
//! dump makes of them.

use crate::support::{records, run, text, Mock, Req, Resp};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Output;

const DUMP: &str = env!("CARGO_BIN_EXE_solidb-dump");

fn j(v: Value) -> Resp {
    Resp::Json(200, v)
}

fn status(code: u16) -> Resp {
    Resp::Json(code, json!({"error": "scripted"}))
}

/// A one-collection database `m`; `over` replaces answers by
/// `"METHOD /path"` (query string left out).
fn world(over: Vec<(&str, Resp)>) -> Mock {
    let over: HashMap<String, Resp> = over.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    Mock::start(move |r: &Req| {
        let key = format!("{} {}", r.method, r.route());
        if let Some(resp) = over.get(&key) {
            return resp.clone();
        }
        match key.as_str() {
            "POST /auth/login" => j(json!({"token": "tok"})),
            "GET /_api/databases" => j(json!({"databases": ["m"]})),
            "GET /_api/database/m/collection" => {
                j(json!({"collections": [{"name": "docs", "count": 1, "type": "document"}]}))
            }
            "POST /_api/database/m/cursor" => {
                j(json!({"result": [{"_key": "a"}], "has_more": false}))
            }
            "GET /_api/database/m/columnar" => j(json!({"collections": []})),
            k if k.starts_with("GET /_api/database/m/index/")
                || k.starts_with("GET /_api/database/m/geo/")
                || k.starts_with("GET /_api/database/m/ttl/")
                || k.starts_with("GET /_api/database/m/vector/") =>
            {
                j(json!({"indexes": []}))
            }
            _ => status(404),
        }
    })
}

fn dump(mock: &Mock, args: &[&str]) -> Output {
    let port = mock.port.to_string();
    let mut all = vec!["-H", "127.0.0.1", "-P", &port];
    all.extend_from_slice(args);
    run(DUMP, &all, "", &[])
}

#[test]
fn odd_but_valid_answers_are_dumped_with_warnings() {
    let export = b"{\"_key\":\"b1\",\"name\":\"f\"}\n\
{\"_type\":\"blob_chunk\",\"_doc_key\":\"b1\",\"_chunk_index\":0,\"_data_length\":5}\nab\ncd\n\n   \n\
{\"_type\":\"blob_chunk\",\"_doc_key\":\"b1\",\"_chunk_index\":1,\"_data_length\":2}\nxy\n\
{\"_key\":\"b2\"}"
        .to_vec();
    let mock = world(vec![
        (
            "GET /_api/database/m/collection",
            j(json!({"collections": [
                {"name": "_columnar_c1", "count": 0, "type": "document"},
                {"name": "_admins", "count": 1, "type": "document"},
                {"name": "docs", "count": 5, "type": "document", "shardConfig": {"num_shards": 2}},
                {"name": "blobs", "count": 2, "type": "blob", "shardConfig": {"num_shards": 3}},
            ]})),
        ),
        (
            "GET /_api/database/m/index/docs",
            j(
                json!({"indexes": [{"name": "i1", "fields": ["a"], "field": "a",
                                   "min_length": 3, "fold_accents": true, "unique": true}]}),
            ),
        ),
        ("GET /_api/database/m/geo/docs", status(500)),
        (
            "GET /_api/database/m/ttl/docs",
            Resp::Raw(200, "application/json", b"not json".to_vec()),
        ),
        ("GET /_api/database/m/vector/docs", Resp::Hangup),
        (
            "GET /_api/database/m/vector/blobs",
            j(json!({"indexes": [{"name": "v", "field": "v", "dimension": 2}]})),
        ),
        (
            "GET /_api/database/m/geo/blobs",
            j(json!({"indexes": [{"name": "g", "field": "loc"}]})),
        ),
        (
            "GET /_api/database/m/ttl/blobs",
            j(json!({"indexes": [{"name": "t", "field": "exp", "expire_after_seconds": 9}]})),
        ),
        (
            "GET /_api/database/m/collection/docs/foreign-keys",
            j(json!({"foreign_keys": [{"name": "fk", "field": "a", "references": "z"}]})),
        ),
        (
            "GET /_api/database/m/collection/docs/counters",
            j(
                json!({"counters": [{"field": "n", "node": "n1", "index": "counter_n", "state": {"next": 3}}]}),
            ),
        ),
        (
            "GET /_api/database/m/collection/docs/rules",
            j(json!({"rules": [{"field": "a", "type": "string"}]})),
        ),
        (
            "GET /_api/database/m/collection/docs/schema",
            j(json!({"schema": {"type": "object"}, "validationMode": "strict"})),
        ),
        (
            "POST /_api/database/m/cursor",
            j(json!({"result": [{"_key": "a"}, {"_key": "b"}], "has_more": true, "id": "cur 1"})),
        ),
        (
            "PUT /_api/cursor/cur%201",
            j(json!({"result": [{"_key": "c"}], "has_more": false})),
        ),
        (
            "GET /_api/database/m/collection/blobs/export",
            Resp::Raw(200, "application/x-ndjson", export),
        ),
        (
            "GET /_api/database/m/columnar",
            j(json!({"collections": [{"name": "c1"}]})),
        ),
        (
            "GET /_api/database/m/columnar/c1",
            j(json!({"columns": [
                {"name": "x", "data_type": "int64", "indexed": true},
                {"name": "y", "data_type": "string", "indexed": true, "nullable": true}],
                "compression": "lz4", "row_count": 3})),
        ),
        (
            "GET /_api/database/m/columnar/c1/indexes",
            j(json!({"indexes": [{"column": "x", "index_type": "sorted"}]})),
        ),
        (
            "POST /_api/database/m/columnar/c1/query",
            j(json!({"result": [{"x": 1, "y": "a"}]})),
        ),
    ]);
    let o = dump(&mock, &["-d", "m", "-u", "admin", "-p", "pw"]);
    let (out, err) = text(&o);
    assert!(!o.status.success(), "warnings must fail the run: {err}");
    for want in [
        "could not list geo indexes for 'm/docs': 500",
        "failed to parse list TTL indexes",
        "could not list vector indexes for 'm/docs'",
        "docs reports 5 documents but 3 were dumped",
        "2 blob chunks exported",
        "skipping _admins (credentials are only captured by a physical backup)",
        "column 'y' is marked indexed but has no index metadata",
        "c1 reports 3 rows but 1 were dumped",
        "warning(s); output may be incomplete",
    ] {
        assert!(err.contains(want), "no '{want}' in: {err}");
    }
    // The login token is sent on every request after it.
    let reqs = mock.requests.lock().unwrap().clone();
    assert!(reqs
        .iter()
        .skip(1)
        .all(|r| r.header("authorization") == Some("Bearer tok")));
    // The cursor was followed.
    assert_eq!(mock.find("PUT", "/_api/cursor/cur%201").len(), 1);

    // The raw blob bytes are copied through, framed.
    assert!(out.contains("\nab\ncd\n"), "{out}");
    assert!(out.contains("\nxy\n"), "{out}");
    let recs = records(out.as_bytes());
    let of = |t: &str| -> Vec<&Value> { recs.iter().filter(|r| r["_type"] == t).collect() };
    assert!(!recs
        .iter()
        .any(|r| r["_collection"] == "_columnar_c1" || r["_collection"] == "_admins"));
    let decl = of("collection");
    assert_eq!(decl[0]["_shardConfig"]["num_shards"], 2);
    let docs = of("document");
    assert_eq!(docs.len(), 3);
    assert!(docs.iter().all(|d| d["_shardConfig"]["num_shards"] == 2));
    let idx = of("index");
    let i1 = idx.iter().find(|i| i["name"] == "i1").unwrap();
    assert_eq!(i1["_index_kind"], "persistent");
    assert_eq!(i1["field"], "a");
    assert_eq!(i1["min_length"], 3);
    assert_eq!(i1["fold_accents"], true);
    let v = idx.iter().find(|i| i["_index_kind"] == "vector").unwrap();
    assert_eq!(v["metric"], "cosine");
    assert_eq!(v["quantization"], "none");
    assert!(idx
        .iter()
        .any(|i| i["_index_kind"] == "geo" && i["field"] == "loc"));
    assert!(idx
        .iter()
        .any(|i| i["_index_kind"] == "ttl" && i["expire_after_seconds"] == 9));
    assert_eq!(of("foreign_key")[0]["references"], "z");
    let counter = of("counter")[0];
    assert!(counter.get("node").is_none() && counter.get("index").is_none());
    assert_eq!(counter["state"]["next"], 3);
    assert_eq!(of("field_rules")[0]["rules"][0]["field"], "a");
    assert_eq!(of("schema")[0]["validationMode"], "strict");
    let chunks = of("blob_chunk");
    assert_eq!(chunks.len(), 2);
    assert!(chunks.iter().all(|c| c["_database"] == "m"
        && c["_collection"] == "blobs"
        && c["_collectionType"] == "blob"
        && c["_shardConfig"]["num_shards"] == 3));
    // Plain export lines (blob metadata) carry the route too, the last one
    // with no final newline included.
    let meta: Vec<_> = recs
        .iter()
        .filter(|r| r["_collection"] == "blobs" && r["_key"].is_string())
        .collect();
    assert_eq!(meta.len(), 2, "{meta:?}");
    let columnar = of("columnar")[0];
    assert_eq!(columnar["compression"], "lz4");
    assert!(columnar["columns"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["indexed"] == false));
    let cidx: Vec<_> = of("columnar_index")
        .iter()
        .map(|i| (i["column"].clone(), i["index_type"].clone()))
        .collect();
    assert_eq!(
        cidx,
        vec![(json!("x"), json!("sorted")), (json!("y"), json!("sorted"))]
    );
    assert_eq!(of("columnar_row")[0]["row"], json!({"x": 1, "y": "a"}));
}

#[test]
fn broken_answers_stop_the_dump() {
    let blob_list = || {
        (
            "GET /_api/database/m/collection",
            j(json!({"collections": [{"name": "b", "count": 1, "type": "blob"}]})),
        )
    };
    let columnar_list = || {
        (
            "GET /_api/database/m/columnar",
            j(json!({"collections": [{"name": "c1"}]})),
        )
    };
    /// (scripted answers, dump arguments, expected error text)
    type Case<'a> = (Vec<(&'a str, Resp)>, Vec<&'a str>, &'a str);
    let cases: Vec<Case> = vec![
        (
            vec![("GET /_api/databases", j(json!({"databases":["m",null]})))],
            vec!["--all-databases"],
            "Invalid database name",
        ),
        (
            vec![("GET /_api/database/m/columnar", j(json!({"collections":null})))],
            vec!["-d","m"],
            "Invalid columnar collection list",
        ),
        (
            vec![("GET /_api/database/m/columnar", j(json!({"collections":[{"name":""}]})))],
            vec!["-d","m"],
            "Invalid columnar collection name",
        ),
        (
            vec![columnar_list(),("GET /_api/database/m/columnar/c1", j(json!({"columns":[{"data_type":"int64"}]})))],
            vec!["-d","m"],
            "Invalid column name",
        ),
        (
            vec![("POST /auth/login", j(json!({"nothing": true})))],
            vec!["-d", "m", "-u", "a", "-p", "b"],
            "Authentication response missing token",
        ),
        (
            vec![("GET /_api/database/m/collection", j(json!({"nope": 1})))],
            vec!["-d", "m"],
            "Invalid collections response",
        ),
        (
            vec![(
                "GET /_api/database/m/collection",
                j(json!({"collections": [{"count": 1}]})),
            )],
            vec!["-d", "m"],
            "Collection name missing",
        ),
        (
            vec![("GET /_api/databases", j(json!({"databases": []})))],
            vec!["--all-databases"],
            "listed no readable databases",
        ),
        (
            vec![("GET /_api/databases", j(json!({"other": []})))],
            vec!["--all-databases"],
            "no `databases` array",
        ),
        (
            vec![("GET /_api/database/m/collection", status(500))],
            vec!["--all-databases"],
            "database 'm': Failed to list collections: 500",
        ),
        (
            vec![("POST /_api/database/m/cursor", status(500))],
            vec!["-d", "m"],
            "Failed to query collection: 500",
        ),
        (
            vec![("POST /_api/database/m/cursor", j(json!({"result": "x"})))],
            vec!["-d", "m"],
            "Invalid query result",
        ),
        (
            vec![
                (
                    "POST /_api/database/m/cursor",
                    j(json!({"result": [{"_key": "a"}], "has_more": true, "id": "c9"})),
                ),
                ("PUT /_api/cursor/c9", status(500)),
            ],
            vec!["-d", "m"],
            "Failed to fetch next batch for 'docs' after 1 documents: 500",
        ),
        (
            vec![
                blob_list(),
                ("GET /_api/database/m/collection/b/export", status(500)),
            ],
            vec!["-d", "m"],
            "Failed to export collection: 500",
        ),
        (
            vec![
                blob_list(),
                (
                    "GET /_api/database/m/collection/b/export",
                    Resp::Raw(200, "application/x-ndjson", b"{broken\n".to_vec()),
                ),
            ],
            vec!["-d", "m"],
            "Malformed export stream for 'b'",
        ),
        (
            vec![
                blob_list(),
                (
                    "GET /_api/database/m/collection/b/export",
                    Resp::Raw(
                        200,
                        "application/x-ndjson",
                        b"{\"_type\":\"blob_chunk\",\"_doc_key\":\"k\",\"_chunk_index\":4,\"_data_length\":10}\nabc"
                            .to_vec(),
                    ),
                ),
            ],
            vec!["-d", "m"],
            "Truncated export stream for 'b': expected 10 bytes of blob data for key 'k' chunk 4, got 3",
        ),
        (
            vec![columnar_list(), ("GET /_api/database/m/columnar/c1", status(500))],
            vec!["-d", "m"],
            "Failed to read columnar collection 'c1': 500",
        ),
        (
            vec![
                columnar_list(),
                ("GET /_api/database/m/columnar/c1", j(json!({"row_count": 0}))),
            ],
            vec!["-d", "m"],
            "Columnar collection has no column definitions",
        ),
        (
            vec![
                columnar_list(),
                (
                    "GET /_api/database/m/columnar/c1",
                    j(json!({"columns": [{"name": "x", "data_type": "int64"}]})),
                ),
                ("POST /_api/database/m/columnar/c1/query", status(500)),
            ],
            vec!["-d", "m"],
            "Failed to read rows of columnar collection 'c1': 500",
        ),
        (
            vec![
                columnar_list(),
                (
                    "GET /_api/database/m/columnar/c1",
                    j(json!({"columns": [{"name": "x", "data_type": "int64"}]})),
                ),
                (
                    "POST /_api/database/m/columnar/c1/query",
                    j(json!({"result": null})),
                ),
            ],
            vec!["-d", "m"],
            "Invalid columnar result",
        ),
        (
            vec![],
            vec!["-d", "m", "-c", "zz"],
            "Collection 'zz' not found: Failed to read columnar collection 'zz': 404",
        ),
        // Warnings only, but the run still fails.
        (
            vec![("GET /_api/database/m/columnar", status(500))],
            vec!["-d", "m"],
            "could not list columnar collections: 500",
        ),
        (
            vec![("GET /_api/database/m/columnar", Resp::Hangup)],
            vec!["-d", "m"],
            "could not list columnar collections",
        ),
        (
            vec![("GET /_api/database/m/index/docs", Resp::Hangup)],
            vec!["-d", "m"],
            "could not list indexes for 'm/docs'",
        ),
    ];
    for (over, args, want) in cases {
        let mock = world(over);
        let o = dump(&mock, &args);
        let (_, err) = text(&o);
        assert!(!o.status.success(), "{args:?} succeeded: {err}");
        assert!(err.contains(want), "{args:?}: no '{want}' in: {err}");
    }
}

#[test]
fn clean_answers_exit_zero() {
    // A server that knows no columnar collections (404) and an
    // --all-databases run over two databases.
    let mock = world(vec![
        ("GET /_api/database/m/columnar", status(404)),
        ("GET /_api/databases", j(json!({"databases": ["m", "m"]}))),
    ]);
    let o = dump(&mock, &["--all-databases"]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("Found 2 database(s)"), "{err}");
    let docs = records(out.as_bytes())
        .into_iter()
        .filter(|r| r["_type"] == "document")
        .count();
    assert_eq!(docs, 2);
    assert!(mock.find("GET", "/_api/database/m/columnar").len() == 2);
}

#[test]
fn failed_dumps_preserve_the_last_complete_file() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("latest.jsonl");
    std::fs::write(&target, b"previous").unwrap();
    let path = target.to_str().unwrap();
    for (route, args) in [
        ("POST /_api/database/m/cursor", vec!["-d", "m", "-o", path]),
        (
            "GET /_api/database/m/vector/docs",
            vec!["--all-databases", "-o", path],
        ),
    ] {
        let mock = world(vec![(route, status(500))]);
        let out = dump(&mock, &args);
        assert!(!out.status.success());
        assert!(!text(&out).1.contains("Dump written to"));
        assert_eq!(std::fs::read(&target).unwrap(), b"previous");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    let out = dump(&world(vec![]), &["-d", "m", "-c", "docs", "-o", path]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(std::fs::read_to_string(target).unwrap().contains("docs"));
}

#[test]
fn unavailable_collection_definitions_cannot_produce_a_successful_dump() {
    for (route, reply) in [
        (
            "GET /_api/database/m/index/docs",
            j(json!({"indexes":null})),
        ),
        ("GET /_api/database/m/collection/docs/schema", status(503)),
        (
            "GET /_api/database/m/collection/docs/foreign-keys",
            Resp::Hangup,
        ),
        (
            "GET /_api/database/m/collection/docs/rules",
            j(json!({"rules":{}})),
        ),
        (
            "GET /_api/database/m/collection/docs/counters",
            j(json!({"counters":[null]})),
        ),
    ] {
        let out = dump(&world(vec![(route, reply)]), &["-d", "m"]);
        assert!(!out.status.success(), "{route}: {:?}", text(&out));
    }
}

#[test]
fn an_unfinished_cursor_fails_even_when_the_estimated_count_matches() {
    for page in [
        json!({"result":[{"_key":"a"}],"has_more":true}),
        json!({"result":[{"_key":"a"}],"has_more":true,"id":""}),
        json!({"result":[{"_key":"a"}],"has_more":"false"}),
        json!({"result":[{"_key":"a"}]}),
    ] {
        let mock = world(vec![("POST /_api/database/m/cursor", j(page))]);
        let out = dump(&mock, &["-d", "m"]);
        assert!(!out.status.success(), "{:?}", text(&out));
        assert!(text(&out).1.contains("export"));
    }
}

/// The count is read before the documents: a collection written to meanwhile
/// (the dump's own slow reads land in `_slow_queries`) hands over more than
/// it said. Nothing is missing, so the dump succeeds.
#[test]
fn a_collection_that_grew_during_the_dump_exits_zero() {
    let mock = counted(1, 2, 1, 2);
    let o = dump(&mock, &["-d", "m"]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert!(!err.contains("Warning:"), "{err}");
    for want in [
        "docs reported 1 documents when the dump began; 2 were dumped",
        "c1 reported 1 rows when the dump began; 2 were dumped",
    ] {
        assert!(err.contains(want), "no '{want}' in: {err}");
    }
    let recs = records(out.as_bytes());
    let of = |t: &str| recs.iter().filter(|r| r["_type"] == t).count();
    assert_eq!((of("document"), of("columnar_row")), (2, 2));
}

/// Fewer than announced may be a truncated dump, whatever another
/// collection gained.
#[test]
fn a_dump_short_of_the_count_fails() {
    for (docs, rows, want) in [
        ((3, 2), (1, 2), "docs reports 3 documents but 2 were dumped"),
        ((1, 2), (3, 2), "c1 reports 3 rows but 2 were dumped"),
        ((1, 0), (0, 0), "docs reports 1 documents but 0 were dumped"),
        ((0, 0), (1, 0), "c1 reports 1 rows but 0 were dumped"),
    ] {
        let o = dump(&counted(docs.0, docs.1, rows.0, rows.1), &["-d", "m"]);
        let (_, err) = text(&o);
        assert_eq!(o.status.code(), Some(1), "{want}: {err}");
        assert!(err.contains(want), "no '{want}' in: {err}");
        assert!(err.contains("Dump finished with 1 warning(s)"), "{err}");
    }
}

/// A database whose collection `docs` and columnar collection `c1` announce
/// one count and hand over another.
fn counted(docs: usize, docs_read: usize, rows: usize, rows_read: usize) -> Mock {
    let list =
        |n: usize| -> Vec<Value> { (0..n).map(|i| json!({"_key": i.to_string()})).collect() };
    world(vec![
        (
            "GET /_api/database/m/collection",
            j(json!({"collections": [{"name": "docs", "count": docs, "type": "document"}]})),
        ),
        (
            "POST /_api/database/m/cursor",
            j(json!({"result": list(docs_read), "has_more": false})),
        ),
        (
            "GET /_api/database/m/columnar",
            j(json!({"collections": [{"name": "c1"}]})),
        ),
        (
            "GET /_api/database/m/columnar/c1",
            j(json!({"columns": [{"name": "_key", "data_type": "string"}],
                     "compression": "lz4", "row_count": rows})),
        ),
        (
            "GET /_api/database/m/columnar/c1/indexes",
            j(json!({"indexes": []})),
        ),
        (
            "POST /_api/database/m/columnar/c1/query",
            j(json!({"result": list(rows_read)})),
        ),
    ])
}
