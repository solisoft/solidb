//! `solidb-restore` against a scripted server: what it sends for each kind
//! of record (read back from the request log), and how it takes refusals and
//! dropped connections.

use crate::support::{run, text, Mock, Req, Resp};
use serde_json::{json, Value};
use std::process::Output;
use tempfile::TempDir;

const RESTORE: &str = env!("CARGO_BIN_EXE_solidb-restore");

fn j(v: Value) -> Resp {
    Resp::Json(200, v)
}

fn status(code: u16, msg: &str) -> Resp {
    Resp::Json(code, json!({"error": msg}))
}

fn restore(mock: &Mock, input: &std::path::Path, extra: &[&str]) -> Output {
    let port = mock.port.to_string();
    let mut args = vec![
        "-H",
        "127.0.0.1",
        "-P",
        &port,
        "-i",
        input.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    run(RESTORE, &args, "", &[])
}

fn handler(r: &Req) -> Resp {
    let route = r.route().to_string();
    let body = r.json();
    let m = r.method.as_str();
    if route == "/auth/login" {
        return j(json!({"token": "tok"}));
    }
    if route == "/_api/database" && m == "POST" {
        return match body["name"].as_str() {
            Some("fail") => status(500, "no"),
            _ => status(409, "exists"),
        };
    }
    if m == "DELETE" {
        return Resp::Raw(204, "text/plain", vec![]);
    }
    let Some(rest) = route.strip_prefix("/_api/database/r/") else {
        return status(404, "unknown");
    };
    match (m, rest) {
        ("POST", "collection") => match body["name"].as_str() {
            Some("badcoll") => status(500, "no"),
            _ => j(json!({"status": "created"})),
        },
        ("PUT", "collection/i/properties" | "columnar/x/retention") | ("POST", "cursor") => {
            j(json!({}))
        }
        ("PUT", p) if p.ends_with("/properties") => status(500, "no"),
        ("GET", "collection/d/foreign-keys") => j(json!({
        "foreign_keys": [{"name": "fk_a", "field": "a", "references": "p"}],
        "referenced_by": [
            {"collection": "kid", "name": "fk_k", "field": "pid", "references": "d", "on_delete": null},
            {"name": "no_collection"},
            {"collection": "kid"}
        ]})),
        ("GET", "collection/g/foreign-keys") => j(json!({
            "foreign_keys": [],
            "referenced_by": [{"collection": "kid", "name": "fk_k", "field": "pid", "references": "d"}]})),
        ("GET", "collection/h/foreign-keys") => {
            Resp::Raw(200, "application/json", b"nope".to_vec())
        }
        ("GET", "collection/i/foreign-keys") => Resp::Hangup,
        ("POST", "collection/bad/import") => status(500, "no"),
        ("POST", p) if p.ends_with("/import") => j(json!({"imported": 1})),
        ("POST", "collection/d/foreign-keys") => status(409, "Foreign key already exists"),
        ("POST", "collection/kid/foreign-keys") => Resp::Hangup,
        ("POST", "collection/d/counters") => Resp::Hangup,
        ("PUT", "collection/d/rules") => Resp::Hangup,
        ("POST", "collection/d/schema") => status(400, "bad schema"),
        ("POST", "columnar") => j(json!({})),
        ("POST", "columnar/x/index") => status(409, "exists"),
        ("POST", "columnar/x/insert") => j(json!({"inserted":1})),
        ("POST", "index/d") => status(400, "Index already exists"),
        ("POST", p)
            if p.starts_with("geo/") || p.starts_with("ttl/") || p.starts_with("vector/") =>
        {
            j(json!({"status": "created"}))
        }
        _ => status(404, "unknown"),
    }
}

const DUMP: &str = r#"{"_type":"collection","_database":"r","_collection":"d","_collectionType":"edge"}
{"_type":"collection","_database":"r","_collection":"i","versioning":true,"autoIndex":false}
{"_type":"view","_database":"r","_collection":"social","kind":"graph","spec":{"vertices":["users"],"edges":[]}}
{"_type":"document","_database":"r","_collection":"d","doc":{"_key":"1"}}
{"_type":"foreign_key","_database":"r","_collection":"d","name":"fk_a","field":"a","references":"p","on_delete":"cascade"}
{"_type":"index","_database":"r","_collection":"d","_index_kind":"hash","name":"h","fields":["a"],"field":"a","min_length":2,"fold_accents":null,"sparse":false}
{"_type":"index","_database":"r","_collection":"g","_index_kind":"geo","name":"g1","field":"loc"}
{"_type":"index","_database":"r","_collection":"g","_index_kind":"ttl","name":"t1","field":"exp","expire_after_seconds":5}
{"_type":"index","_database":"r","_collection":"g","_index_kind":"vector","name":"v1","field":"v","dimension":2,"metric":"cosine","m":null,"ef_construction":null,"quantization":"none"}
{"_type":"index","_database":"r","_collection":"g","_index_kind":"vector","name":"v2","field":"v","dimension":2,"m":12,"ef_construction":80}
{"_type":"index","_database":"r","_collection":"h","name":"plain","fields":["z"]}
{"_type":"blob_chunk","_database":"r","_collection":"bl","_collectionType":"blob","_shardConfig":{"num_shards":2,"replication_factor":1,"shard_key":"_key","zones":{"field":"country","map":{"FR":"eu","US":"us"},"default":"eu"}},"_doc_key":"k","_chunk_index":0,"_data_length":3}
abc
{"_type":"document","_database":"r","_collection":"d","doc":{"_key":"2"}}
{"_type":"document","_database":"r","_collection":"bad","doc":{"_key":"3"}}
{"_type":"counter","_database":"r","_collection":"d","field":"n","start":1}
{"_type":"counter","_database":"r","_collection":"d","start":1}
{"_type":"field_rules","_database":"r","_collection":"d","rules":[]}
{"_type":"schema","_database":"r","_collection":"d","schema":{},"validationMode":"off"}
{"_type":"columnar","_database":"r","_collection":"x","retention_secs":86400,"columns":[{"name":"a"},{"name":"b","type":"int64","data_type":"string"}]}
{"_type":"columnar","_database":"r","_collection":"x2","columns":5}
{"_type":"columnar_index","_database":"r","_collection":"x","column":"a","index_type":"sorted"}
{"_type":"columnar_row","_database":"r","_collection":"x","row":{"a":1}}
{"_type":"columnar","_database":"r","_collection":"x3"}
{"_type":"columnar","_collection":"nodb"}
{"_type":"columnar_index","_collection":"nodb","column":"a"}
{"_type":"collection","_collection":"nodb"}
{"_type":"index","_collection":"nodb","name":"i"}
{"_type":"foreign_key","_collection":"nodb","name":"f"}
{"_type":"counter","_collection":"nodb","field":"f"}
{"_type":"schema","_collection":"nodb","schema":{}}
{"_type":"document","_collection":"nodb","doc":{}}
"#;

#[test]
fn every_record_kind_becomes_the_right_request() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("r.jsonl");
    std::fs::write(&file, DUMP).unwrap();
    let mock = Mock::start(handler);
    let o = restore(
        &mock,
        &file,
        &[
            "--drop",
            "--create-database",
            "--allow-skipped",
            "-u",
            "admin",
            "-p",
            "pw",
        ],
    );
    let (_, err) = text(&o);
    assert!(!o.status.success(), "{err}");
    for want in [
        "Database already exists: r",
        "could not set type 'edge' on r/d",
        "Batch failed: 500",
        "foreign key 'fk_k' of r/kid was not declared",
        "counter 'n' of r/d was not declared",
        "counter '?' of r/d was not declared",
        "the field rules of r/d were not declared",
        "the schema of r/d were not declared: 400",
        "5 items skipped",
        "Failed to create persistent index 'plain' on r/h: 404",
    ] {
        assert!(err.contains(want), "no '{want}' in: {err}");
    }
    // fk_a was in the dump and already on the server: not a failure.
    assert!(!err.contains("'fk_a'"), "{err}");

    let body_of = |method: &str, path: &str| -> Vec<Value> {
        mock.exact(method, path).iter().map(|r| r.json()).collect()
    };
    // --drop: the keys on and to `d` are taken off before it is dropped.
    assert_eq!(
        mock.find("DELETE", "/_api/database/r/collection/d/foreign-keys/fk_a")
            .len(),
        1
    );
    assert!(!mock
        .find(
            "DELETE",
            "/_api/database/r/collection/kid/foreign-keys/fk_k"
        )
        .is_empty());
    assert_eq!(mock.exact("DELETE", "/_api/database/r/columnar/x").len(), 1);
    // The counter is taken off while the documents load.
    assert_eq!(
        mock.find("DELETE", "/_api/database/r/collection/d/counters/n")
            .len(),
        1
    );
    // Index payloads per kind.
    let hash = &body_of("POST", "/_api/database/r/index/d")[0];
    assert_eq!(hash["type"], "hash");
    assert_eq!(hash["min_length"], 2);
    assert_eq!(hash["sparse"], false);
    assert_eq!(
        body_of("PUT", "/_api/database/r/collection/i/properties"),
        [json!({"versioning":true,"autoIndex":false})]
    );
    assert_eq!(
        body_of("PUT", "/_api/database/r/columnar/x/retention"),
        [json!({"seconds":86400})]
    );
    // A failed import must not publish the graph.
    assert!(body_of("POST", "/_api/database/r/cursor").is_empty());
    assert!(hash.get("fold_accents").is_none(), "{hash}");
    assert_eq!(body_of("POST", "/_api/database/r/geo/g")[0]["field"], "loc");
    assert_eq!(
        body_of("POST", "/_api/database/r/ttl/g")[0]["expire_after_seconds"],
        5
    );
    let vecs = body_of("POST", "/_api/database/r/vector/g");
    assert!(
        vecs[0].get("m").is_none() && vecs[0]["metric"] == "cosine",
        "{vecs:?}"
    );
    assert_eq!(vecs[1]["m"], 12);
    assert_eq!(vecs[1]["ef_construction"], 80);
    assert_eq!(
        body_of("POST", "/_api/database/r/index/h")[0]["type"],
        "persistent"
    );
    // The blob collection is created with its shards and type, and its
    // chunk sent framed in an import.
    let colls = body_of("POST", "/_api/database/r/collection");
    let bl = colls.iter().find(|c| c["name"] == "bl").unwrap();
    assert_eq!(bl["numShards"], 2);
    assert_eq!(bl["replicationFactor"], 1);
    assert_eq!(bl["shardKey"], "_key");
    assert_eq!(
        bl["zones"],
        serde_json::json!({"field":"country","map":{"FR":"eu","US":"us"},"default":"eu"})
    );
    assert_eq!(bl["type"], "blob");
    let imports = mock.find("POST", "/_api/database/r/collection/bl/import");
    assert_eq!(imports.len(), 1);
    assert!(String::from_utf8_lossy(&imports[0].body).contains("\nabc\n"));
    assert!(mock.find("POST", "/_api/database/r/collection/d/import")[0]
        .path
        .ends_with("?timestamps=keep"));
    // Columnar declarations with `indexed` forced off and `type` preferred.
    let cols = body_of("POST", "/_api/database/r/columnar");
    let x = cols.iter().find(|c| c["name"] == "x").unwrap();
    assert_eq!(
        x["columns"],
        json!([{"name": "a", "indexed": false}, {"name": "b", "type": "int64", "data_type": "string", "indexed": false}])
    );
    assert_eq!(
        cols.iter().find(|c| c["name"] == "x2").unwrap()["columns"],
        json!([])
    );
    assert_eq!(
        cols.iter().find(|c| c["name"] == "x3").unwrap()["columns"],
        json!([])
    );
    assert_eq!(
        body_of("POST", "/_api/database/r/columnar/x/insert")[0]["rows"],
        json!([{"a": 1}])
    );
    // The foreign key read from the dump wins over the one set aside.
    let fk = body_of("POST", "/_api/database/r/collection/d/foreign-keys");
    assert_eq!(fk[0]["on_delete"], "cascade");
    let kid = body_of("POST", "/_api/database/r/collection/kid/foreign-keys");
    assert_eq!(kid.len(), 1, "fk_k is declared once: {kid:?}");
    assert!(kid[0].get("on_delete").is_none(), "{kid:?}");
}

#[test]
fn refusals_before_any_data() {
    let tmp = TempDir::new().unwrap();
    let doc = tmp.path().join("one.jsonl");
    std::fs::write(&doc, "{\"_key\":\"a\"}\n").unwrap();
    let broken_array = tmp.path().join("arr.json");
    std::fs::write(&broken_array, "[{\"a\": 1},").unwrap();

    // A database the server will not create.
    let mock = Mock::start(handler);
    let o = restore(&mock, &doc, &["-d", "fail", "-c", "c", "--create-database"]);
    let (_, err) = text(&o);
    assert!(!o.status.success());
    assert!(err.contains("Failed to create database: 500"), "{err}");

    // A login that gives no token.
    let mock = Mock::start(|r: &Req| {
        if r.route() == "/auth/login" {
            Resp::Json(200, json!({"user": "x"}))
        } else {
            Resp::Json(404, json!({}))
        }
    });
    let o = restore(&mock, &doc, &["-u", "a", "-p", "b"]);
    let (_, err) = text(&o);
    assert!(!o.status.success());
    assert!(
        err.contains("Authentication response missing token"),
        "{err}"
    );

    // A JSON array cut short.
    let o = restore(&mock, &broken_array, &["-d", "r", "-c", "c"]);
    let (_, err) = text(&o);
    assert!(!o.status.success());
    assert!(err.contains("EOF while parsing"), "{err}");
}

#[test]
fn refused_replacement_stops_before_import() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("empty.jsonl");
    std::fs::write(
        &file,
        r#"{"_type":"collection","_database":"r","_collection":"badcoll"}"#,
    )
    .unwrap();
    for mock in [
        Mock::start(handler),
        Mock::start(|r| {
            if r.method == "DELETE" {
                status(503, "unavailable")
            } else {
                handler(r)
            }
        }),
    ] {
        let output = restore(&mock, &file, &["--drop", "-u", "admin", "-p", "pw"]);
        let (_, err) = text(&output);
        assert!(
            !output.status.success() && !err.contains("Restore completed"),
            "{err}"
        );
        assert!(
            err.contains("503") || err.contains("Failed to create collection badcoll"),
            "{err}"
        );
    }
}

#[test]
fn graph_is_recreated_after_a_successful_restore() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("graph.jsonl");
    let graph_record = DUMP
        .lines()
        .find(|line| line.contains(r#""kind":"graph""#))
        .unwrap();
    std::fs::write(&file, format!("{graph_record}\n")).unwrap();
    let mock = Mock::start(handler);
    let output = restore(&mock, &file, &["-u", "admin", "-p", "pw"]);
    assert!(output.status.success(), "{}", text(&output).1);
    let graph = &mock.exact("POST", "/_api/database/r/cursor")[0].json();
    assert_eq!(graph["query"], "RETURN CREATE_GRAPH(@name, @spec)");
    assert_eq!(graph["bindVars"]["name"], "social");
    assert_eq!(graph["bindVars"]["spec"]["vertices"], json!(["users"]));
}

#[test]
fn invalid_payloads_cannot_restore_empty_documents_or_skip_rows() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("bad.jsonl");
    let mock = Mock::start(handler);
    for (kind, field) in [("document", "doc"), ("columnar_row", "row")] {
        for value in [None, Some(Value::Null), Some(json!(42))] {
            let mut record = json!({"_type":kind,"_database":"r","_collection":"d"});
            if let Some(value) = value {
                record[field] = value;
            }
            std::fs::write(&file, record.to_string()).unwrap();
            let out = restore(&mock, &file, &["--allow-skipped"]);
            assert!(!out.status.success());
            assert!(text(&out).1.contains("Malformed"), "{:?}", text(&out));
        }
    }
    assert!(mock.requests.lock().unwrap().is_empty());
}

#[test]
fn incomplete_acknowledgements_are_not_successful_restores() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("batch.jsonl");
    for kind in ["document", "columnar_row"] {
        let record =
            json!({"_type":kind,"_database":"r","_collection":"d","row":{"v":1},"doc":{"v":1}});
        std::fs::write(&file, record.to_string()).unwrap();
        for answer in [
            json!({}),
            json!({"count":0,"inserted":0}),
            json!({"count":2,"inserted":2}),
        ] {
            let mock = Mock::start(move |r: &Req| {
                if r.route().ends_with("/import") || r.route().ends_with("/insert") {
                    j(answer.clone())
                } else {
                    handler(r)
                }
            });
            let out = restore(&mock, &file, &[]);
            assert!(!out.status.success());
            assert!(text(&out).1.contains("Unconfirmed"), "{:?}", text(&out));
        }
    }
}
