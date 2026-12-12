//! `solidb-dump` then `solidb-restore` between real servers, with every kind
//! of thing a database holds: a collection past the cursor's page size,
//! edges, a blob, geo / TTL / fulltext / vector indexes, a foreign key, a
//! counter, field rules, a JSON schema and a columnar collection with an
//! index. Then the same dump again with `--drop`, and with `--overwrite`.

use crate::support::{records, run, text, Server, PASSWORD};
use serde_json::{json, Value};
use tempfile::TempDir;

const DUMP: &str = env!("CARGO_BIN_EXE_solidb-dump");
const RESTORE: &str = env!("CARGO_BIN_EXE_solidb-restore");

fn populate(s: &Server) -> Vec<u8> {
    s.call("POST", "/_api/database", Some(json!({"name": "shop"})));
    for (name, kind) in [
        ("customers", "document"),
        ("orders", "document"),
        ("links", "edge"),
        ("files", "blob"),
        ("places", "document"),
        ("sessions", "document"),
        ("notes", "document"),
        ("big", "document"),
        ("empty", "document"),
    ] {
        s.call(
            "POST",
            "/_api/database/shop/collection",
            Some(json!({"name": name, "type": kind})),
        );
    }
    s.query(
        "shop",
        "FOR i IN 0..4 INSERT {_key: CONCAT('c', i), name: CONCAT('cust', i)} INTO customers",
    );
    s.call(
        "POST",
        "/_api/database/shop/collection/orders/counters",
        Some(json!({"field": "number", "start": 100})),
    );
    s.query(
        "shop",
        "FOR i IN 0..9 INSERT {_key: CONCAT('o', i), customer: CONCAT('c', i % 5), total: i * 3} INTO orders",
    );
    s.call(
        "POST",
        "/_api/database/shop/collection/orders/foreign-keys",
        Some(json!({"field": "customer", "references": "customers", "on_delete": "cascade"})),
    );
    s.query(
        "shop",
        "INSERT {_from: 'customers/c0', _to: 'customers/c1', kind: 'friend'} INTO links",
    );
    s.query(
        "shop",
        "FOR i IN 0..9 INSERT {_key: CONCAT('p', i), loc: {lat: 48.0 + i / 10, lon: 2.0 + i / 10}, v: [i, 1, 2, 3]} INTO places",
    );
    s.call(
        "POST",
        "/_api/database/shop/geo/places",
        Some(json!({"name": "geo_loc", "field": "loc"})),
    );
    s.call(
        "POST",
        "/_api/database/shop/vector/places",
        Some(
            json!({"name": "vec_v", "field": "v", "dimension": 4, "metric": "dot",
                    "quantization": "scalar", "m": 8, "ef_construction": 64}),
        ),
    );
    s.query(
        "shop",
        "FOR i IN 0..4 INSERT {_key: CONCAT('s', i), expires_at: 4000000000} INTO sessions",
    );
    s.call(
        "POST",
        "/_api/database/shop/ttl/sessions",
        Some(json!({"name": "ttl_exp", "field": "expires_at", "expire_after_seconds": 0})),
    );
    s.query(
        "shop",
        "FOR t IN ['graph databases are fun', 'vector search engines'] INSERT {text: t} INTO notes",
    );
    s.call(
        "POST",
        "/_api/database/shop/index/notes",
        Some(json!({"name": "ft_text", "fields": ["text"], "type": "fulltext", "min_length": 4})),
    );
    s.call(
        "PUT",
        "/_api/database/shop/collection/customers/rules",
        Some(json!({"rules": [{"field": "name", "type": "string", "required": true}]})),
    );
    s.call(
        "POST",
        "/_api/database/shop/collection/notes/schema",
        Some(
            json!({"schema": {"type": "object", "properties": {"text": {"type": "string"}}},
                    "validationMode": "strict"}),
        ),
    );
    // One page past the server's cursor batch cap (10 000).
    s.query("shop", "FOR i IN 1..10005 INSERT {n: i} INTO big");
    s.call(
        "POST",
        "/_api/database/shop/columnar",
        Some(json!({"name": "metrics", "columns": [
            {"name": "host", "type": "string"}, {"name": "cpu", "type": "float64", "nullable": true}],
            "compression": "lz4"})),
    );
    let rows: Vec<Value> = (0..50)
        .map(|i| json!({"host": format!("h{}", i % 3), "cpu": i as f64 / 4.0}))
        .collect();
    s.call(
        "POST",
        "/_api/database/shop/columnar/metrics/insert",
        Some(json!({"rows": rows})),
    );
    s.call(
        "POST",
        "/_api/database/shop/columnar/metrics/index",
        Some(json!({"column": "host", "index_type": "hash"})),
    );
    // Binary payload with newlines and every byte value in it.
    let blob: Vec<u8> = (0..70_000u32).map(|i| (i * 7 % 256) as u8).collect();
    let key = s.upload_blob("shop", "files", "data.bin", blob.clone());
    assert!(!key.is_empty());
    blob
}

fn tool(bin: &str, port: u16, args: &[&str]) -> std::process::Output {
    let port = port.to_string();
    let mut all = vec!["-H", "127.0.0.1", "-P", &port, "-u", "admin"];
    all.extend_from_slice(args);
    run(bin, &all, "", &[("SOLIDB_PASSWORD", PASSWORD)])
}

fn count(s: &Server, db: &str, coll: &str) -> u64 {
    s.count(db, coll)
}

fn kinds(dump: &[Value]) -> Vec<String> {
    let mut k: Vec<String> = dump
        .iter()
        .map(|r| {
            let t = r["_type"].as_str().unwrap_or("-");
            match r["_index_kind"].as_str() {
                Some(kind) => format!("index:{kind}"),
                None => t.to_string(),
            }
        })
        .collect();
    k.sort();
    k.dedup();
    k
}

/// What the restore must bring back, read from a server.
fn shape(s: &Server, db: &str) -> Value {
    let get = |p: &str| s.call("GET", &format!("/_api/database/{db}/{p}"), None);
    let mut idx: Vec<String> = get("index/notes")["indexes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| format!("{}:{}:{}", i["name"], i["index_type"], i["min_length"]))
        .collect();
    idx.sort();
    json!({
        "customers": s.query(db, "FOR c IN customers SORT c._key RETURN [c._key, c.name]"),
        "orders": s.query(db, "FOR o IN orders SORT o._key RETURN [o._key, o.customer, o.total, o.number]"),
        "links": s.query(db, "FOR l IN links RETURN [l._from, l._to, l.kind]"),
        "big": count(s, db, "big"),
        "notes_idx": idx,
        "geo": get("geo/places")["indexes"].as_array().unwrap().iter().map(|i| i["name"].clone()).collect::<Vec<_>>(),
        "ttl": get("ttl/sessions")["indexes"].as_array().unwrap().iter().map(|i| json!([i["name"], i["expire_after_seconds"]])).collect::<Vec<_>>(),
        "vec": get("vector/places")["indexes"].as_array().unwrap().iter().map(|i| json!([i["name"], i["dimension"], i["metric"], i["quantization"]])).collect::<Vec<_>>(),
        "fks": get("collection/orders/foreign-keys")["foreign_keys"].as_array().unwrap().iter().map(|k| json!([k["name"], k["references"], k["on_delete"]])).collect::<Vec<_>>(),
        "counters": get("collection/orders/counters")["counters"].as_array().unwrap().iter().map(|c| json!([c["field"], c["state"]["next"]])).collect::<Vec<_>>(),
        "rules": get("collection/customers/rules")["rules"],
        "schema": get("collection/notes/schema")["validationMode"],
        "metrics": s.query(db, "FOR m IN metrics SORT m.cpu RETURN [m.host, m.cpu]").len(),
        "metric_idx": get("columnar/metrics/indexes")["indexes"].as_array().unwrap().iter().map(|i| i["column"].clone()).collect::<Vec<_>>(),
        "edge_type": s.call("GET", &format!("/_api/database/{db}/collection"), None)["collections"]
            .as_array().unwrap().iter().filter(|c| c["name"] == "links").map(|c| c["type"].clone()).collect::<Vec<_>>(),
    })
}

#[test]
fn a_full_database_survives_dump_and_restore_three_ways() {
    let tmp = TempDir::new().unwrap();
    let a = Server::start(&tmp.path().join("a"), false);
    let blob = populate(&a);
    let before = shape(&a, "shop");
    assert_eq!(before["big"], 10005);
    assert_eq!(before["fks"].as_array().unwrap().len(), 1, "{before}");
    assert_eq!(before["counters"][0][1], 110, "{before}");

    let file = tmp.path().join("shop.jsonl");
    let path = file.to_str().unwrap();
    let out = tool(DUMP, a.port, &["-d", "shop", "-o", path]);
    let (_, err) = text(&out);
    assert!(out.status.success(), "dump: {err}");
    assert!(err.contains("Dump written to"), "{err}");
    assert!(err.contains("blob chunks exported"), "{err}");
    let bytes = std::fs::read(&file).unwrap();
    let dump = records(&bytes);
    let k = kinds(&dump);
    for want in [
        "blob_chunk",
        "collection",
        "columnar",
        "columnar_index",
        "columnar_row",
        "counter",
        "document",
        "field_rules",
        "foreign_key",
        "index:fulltext",
        "index:geo",
        "index:ttl",
        "index:vector",
        "schema",
    ] {
        assert!(k.contains(&want.to_string()), "no {want} record in {k:?}");
    }
    // The empty collection is declared all the same.
    assert!(dump
        .iter()
        .any(|r| r["_type"] == "collection" && r["_collection"] == "empty"));
    // The vector metric comes back in the create endpoint's spelling.
    let vec = dump.iter().find(|r| r["_index_kind"] == "vector").unwrap();
    assert_eq!(vec["metric"], "dot");
    assert_eq!(vec["quantization"], "scalar");
    // A counter record does not say which node numbered.
    let counter = dump.iter().find(|r| r["_type"] == "counter").unwrap();
    assert!(counter.get("node").is_none(), "{counter}");
    drop(a);

    // 1. Into an empty server.
    let b = Server::start(&tmp.path().join("b"), false);
    let out = tool(RESTORE, b.port, &["--create-database", "-i", path]);
    let (_, err) = text(&out);
    assert!(out.status.success(), "restore: {err}");
    assert!(err.contains("Created database: shop"), "{err}");
    assert!(err.contains("Restore completed"), "{err}");
    let keys = b.query("shop", "FOR f IN files RETURN f._key");
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert_eq!(
        b.download_blob("shop", "files", keys[0].as_str().unwrap()),
        blob,
        "the blob's bytes"
    );
    let after = shape(&b, "shop");
    assert_eq!(before, after);
    assert_eq!(count(&b, "shop", "empty"), 0);

    // 2. Again over it with --drop: the same, not twice the documents. The
    //    foreign key on `orders` (referring to `customers`) is set aside and
    //    declared again.
    let out = tool(
        RESTORE,
        b.port,
        &["--create-database", "--drop", "-i", path],
    );
    let (_, err) = text(&out);
    assert!(out.status.success(), "restore --drop: {err}");
    assert!(err.contains("Database already exists: shop"), "{err}");
    assert_eq!(shape(&b, "shop"), before);

    // 3. Again with --overwrite (upsert by key), leaving the blobs and the
    //    columnar rows out: documents stay single.
    let out = tool(
        RESTORE,
        b.port,
        &[
            "--overwrite",
            "--exclude-collection",
            "files,metr*",
            "-i",
            path,
        ],
    );
    let (_, err) = text(&out);
    assert!(out.status.success(), "restore --overwrite: {err}");
    assert!(err.contains("excluding files"), "{err}");
    assert!(err.contains("excluding metrics"), "{err}");
    assert!(err.contains("items excluded (files, metrics)"), "{err}");
    let again = shape(&b, "shop");
    assert_eq!(again["orders"], before["orders"]);
    assert_eq!(again["big"], before["big"]);
    assert_eq!(again["metrics"], before["metrics"]);
    assert_eq!(count(&b, "shop", "files"), 1);

    // 4. Under another database name (-d overrides what the dump says).
    let out = tool(
        RESTORE,
        b.port,
        &["-d", "copy", "--create-database", "-i", path],
    );
    let (_, err) = text(&out);
    assert!(out.status.success(), "restore -d copy: {err}");
    assert_eq!(shape(&b, "copy"), before);
}

#[test]
fn restore_rebuilds_view_indexes_and_preserves_multivectors() {
    let tmp = TempDir::new().unwrap();
    let a = Server::start(&tmp.path().join("a"), false);
    a.call("POST", "/_api/database", Some(json!({"name":"shop"})));
    a.call(
        "POST",
        "/_api/database/shop/collection",
        Some(json!({"name":"texts"})),
    );
    a.query(
        "shop",
        "INSERT {_key:'test',n:1,terms:[[1,0],[0,1]]} INTO texts",
    );
    a.call(
        "POST",
        "/_api/database/shop/vector/texts",
        Some(json!({"field":"terms","dimension":2,"name":"mv","multivector":true})),
    );
    a.query(
        "shop",
        "CREATE MATERIALIZED VIEW flat AS FOR d IN texts RETURN d",
    );
    a.call(
        "POST",
        "/_api/database/shop/index/flat",
        Some(json!({"name":"by_n","type":"persistent","fields":["n"]})),
    );
    let file = tmp.path().join("shop.jsonl");
    let path = file.to_str().unwrap();
    let dump = tool(DUMP, a.port, &["-d", "shop", "-o", path]);
    assert!(dump.status.success(), "{:?}", text(&dump));
    drop(a);
    let b = Server::start(&tmp.path().join("b"), false);
    for mode in ["--create-database", "--drop"] {
        let restored = tool(RESTORE, b.port, &[mode, "-i", path]);
        assert!(restored.status.success(), "{:?}", text(&restored));
        let indexes = b.call("GET", "/_api/database/shop/index/flat", None);
        assert_eq!(indexes["indexes"][0]["indexed_documents"], 1);
        let hit = b.call(
            "POST",
            "/_api/database/shop/vector/texts/mv/search",
            Some(json!({"vectors":[[1,0]],"limit":2})),
        );
        assert_eq!(hit["results"][0]["doc_key"], "test");
    }
}

// Cache generations are process-wide. Other in-process HTTP tests can
// invalidate an otherwise cacheable query while its first page is built.
#[test]
fn a_cache_hit_still_has_its_own_cursor() {
    let tmp = TempDir::new().unwrap();
    let server = Server::start(tmp.path(), false);
    let mut ids = Vec::new();
    for cached in [false, true] {
        let result = server.call(
            "POST",
            "/_api/database/_system/cursor",
            Some(json!({"query":"FOR i IN 1..1201 RETURN i","batchSize":2})),
        );
        assert_eq!(result["cached"], cached);
        assert_eq!(result["result"], json!([1, 2]));
        assert_eq!(result["has_more"], true);
        ids.push(result["id"].as_str().unwrap().to_owned());
    }
    assert_ne!(ids[0], ids[1]);
    for id in ids {
        let next = server.call("PUT", &format!("/_api/cursor/{id}"), None);
        assert_eq!(next["result"], json!([3, 4]));
    }
}

#[test]
fn sharded_restore_reads_every_key_and_timestamp() {
    let tmp = TempDir::new().unwrap();
    let a = Server::start(&tmp.path().join("a"), false);

    a.call("POST", "/_api/database", Some(json!({"name":"shop"})));
    a.call(
        "POST",
        "/_api/database/shop/collection",
        Some(json!({"name":"sales","numShards":2})),
    );
    for i in 0..10 {
        a.call(
            "POST",
            "/_api/database/shop/document/sales",
            Some(json!({"_key":i.to_string(),"v":i})),
        );
    }
    let file = tmp.path().join("shop.jsonl");
    let path = file.to_str().unwrap();
    let dump = tool(DUMP, a.port, &["-d", "shop", "-o", path]);
    assert!(dump.status.success(), "{:?}", text(&dump));
    let q = "FOR d IN sales SORT d.v RETURN [d._key,d.v]";
    let rows = a.query("shop", q);
    let times: Vec<_> = (0..10)
        .map(|i| {
            a.call(
                "GET",
                &format!("/_api/database/shop/document/sales/{i}"),
                None,
            )["_created_at"]
                .clone()
        })
        .collect();
    drop(a);
    let b = Server::start(&tmp.path().join("b"), false);
    for mode in ["--create-database", "--overwrite"] {
        let out = tool(RESTORE, b.port, &[mode, "-i", path]);
        assert!(out.status.success(), "{:?}", text(&out));

        assert_eq!(rows.len(), 10);
        assert_eq!(b.query("shop", q), rows);
        for (i, time) in times.iter().enumerate() {
            let url = format!("/_api/database/shop/document/sales/{i}");
            let dest = b.call("GET", &url, None);
            assert_eq!(dest["v"], i);
            if mode == "--create-database" {
                assert_eq!(dest["_created_at"], *time);
            }
        }
    }
}
