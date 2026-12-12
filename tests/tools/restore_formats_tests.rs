//! `solidb-restore` reading each input it knows — CSV, a JSON array, SQL
//! INSERT statements, legacy flat JSONL, framed blob chunks — and refusing
//! what it cannot use, judged by what lands on a real server and by the exit
//! status.

use crate::support::{run, text, Server, PASSWORD};
use serde_json::json;
use std::path::Path;
use std::process::Output;
use tempfile::TempDir;

const RESTORE: &str = env!("CARGO_BIN_EXE_solidb-restore");

fn restore(s: &Server, file: &Path, extra: &[&str]) -> Output {
    let port = s.port.to_string();
    let mut args = vec![
        "-H",
        "127.0.0.1",
        "-P",
        &port,
        "-u",
        "admin",
        "-i",
        file.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    run(RESTORE, &args, "", &[("SOLIDB_PASSWORD", PASSWORD)])
}

fn write(dir: &Path, name: &str, body: impl AsRef<[u8]>) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    p
}

fn rows(s: &Server, q: &str) -> serde_json::Value {
    serde_json::Value::Array(s.query("fmt", q))
}

#[test]
fn every_input_format_lands_or_is_refused() {
    let tmp = TempDir::new().unwrap();
    let s = Server::start(&tmp.path().join("srv"), false);
    s.call("POST", "/_api/database", Some(json!({"name": "fmt"})));
    let d = tmp.path();

    // --- CSV: the header names the fields, numbers are read as numbers.
    let f = write(d, "people.csv", "_key,name,age\nann,Ann,31\nbob,Bob,42\n");
    let o = restore(&s, &f, &["-d", "fmt", "-c", "people"]);
    assert!(o.status.success(), "{}", text(&o).1);
    assert_eq!(
        rows(
            &s,
            "FOR p IN people SORT p._key RETURN [p._key, p.name, p.age]"
        ),
        json!([["ann", "Ann", 31], ["bob", "Bob", 42]])
    );

    // A CSV row with the wrong number of fields is counted as failed.
    let f = write(d, "bad.csv", "_key,name\ncid,Cid\ndan,Dan,extra\n");
    let o = restore(&s, &f, &["-d", "fmt", "-c", "people"]);
    let (_, err) = text(&o);
    assert!(!o.status.success());
    assert!(err.contains("Failed to parse CSV record"), "{err}");
    assert!(
        err.contains("Restore finished with 1 failed item(s)"),
        "{err}"
    );
    assert_eq!(
        rows(&s, "RETURN DOCUMENT('people/cid').name"),
        json!(["Cid"])
    );

    // --- A JSON array keeps the types.
    let f = write(
        d,
        "arr.json",
        r#"  [{"_key": "j1", "n": 1, "ok": true}, {"_key": "j2", "n": 2.5, "tags": ["x"]}]"#,
    );
    let o = restore(&s, &f, &["-d", "fmt", "-c", "arr"]);
    let (_, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("JSON Array format loads all data"), "{err}");
    assert_eq!(
        rows(&s, "FOR a IN arr SORT a._key RETURN [a.n, a.ok, a.tags]"),
        json!([[1, true, null], [2.5, null, ["x"]]])
    );

    // --- SQL, MySQL flavour: backticks, escapes, comments, several rows,
    //     INSERT IGNORE, statements other than INSERT skipped.
    let f = write(
        d,
        "shop.sql",
        "-- MySQL dump 10.13\n\
         /*!40101 SET NAMES utf8 */;\n\
         # a hash comment\n\
         CREATE TABLE `items` (id int);\n\
         INSERT INTO `items` (`_key`, `name`, `price`, `stock`, `gone`, `note`) VALUES \
         ('i1', 'Line\\nbreak', 9.5, 3, NULL, 'it''s \\\"q\\\" \\t\\r\\0\\b\\Z \\\\'),\n\
         ('i2', 'Two', -1, 0, true, 'x;y');\n\
         INSERT IGNORE INTO `items` (`_key`, `name`, `price`, `stock`, `gone`, `note`) VALUE ('i3', 'Three', 25e-1, 7, false, '');\n",
    );
    let o = restore(&s, &f, &["-d", "fmt"]);
    let (_, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("MySQL strings"), "{err}");
    assert_eq!(
        rows(
            &s,
            "FOR i IN items SORT i._key RETURN [i.name, i.price, i.stock, i.gone, i.note]"
        ),
        json!([
            [
                "Line\nbreak",
                9.5,
                3,
                null,
                "it's \"q\" \t\r\u{0}\u{8}\u{1a} \\"
            ],
            ["Two", -1, 0, true, "x;y"],
            ["Three", 2.5, 7, false, ""]
        ])
    );

    // --- SQL, PostgreSQL flavour (chosen by flag): backslashes are literal
    //     except in E'…', quoted and schema-qualified names, a statement
    //     with no final semicolon, a file name that does not end in .sql.
    let f = write(
        d,
        "pg.dump",
        "INSERT INTO public.\"pgrows\" (\"_key\", [label], path) VALUES ('p1', 'C:\\dir', E'tab\\there');\n\
         /* block\n comment */\n\
         INSERT OR REPLACE INTO pgrows (_key, label, path) VALUES (N'p2', 'plain', 'a\\b')",
    );
    let o = restore(&s, &f, &["-d", "fmt", "--sql-dialect", "postgres"]);
    let (_, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("standard strings"), "{err}");
    assert_eq!(
        rows(&s, "FOR p IN pgrows SORT p._key RETURN [p.label, p.path]"),
        json!([["C:\\dir", "tab\there"], ["plain", "a\\b"]])
    );

    // --- SQL that cannot be used: each bad statement is a failed item; the
    //     good one between them still lands.
    let f = write(
        d,
        "bad.sql",
        "INSERT INTO nocols VALUES (1, 2);\n\
         INSERT INTO t (a, b) VALUES (1);\n\
         INSERT INTO t (a) SELECT 1;\n\
         INSERT INTO t (a) VALUES (unknown_fn());\n\
         INSERT INTO t (a, ) VALUES (1);\n\
         INSERT INTO t (a) VALUES 1;\n\
         INSERT INTO t (a b) VALUES (1);\n\
         INSERT INTO t (a) VALUES (1 2);\n\
         INSERT INTO t ([unterminated) VALUES (1);\n\
         INSERT INTO t (a) VALUES ('ok');\n\
         INSERT INTO t (a) VALUES ('never closed);\n",
    );
    let o = restore(&s, &f, &["-d", "fmt", "--sql-dialect", "mysql"]);
    let (_, err) = text(&o);
    assert!(!o.status.success());
    for want in [
        "has no column list",
        "row has 1 values for 2 columns",
        "only VALUES is supported",
        "unsupported value",
        "expected an identifier",
        "expected '(' before a row",
        "malformed column list",
        "malformed row",
        "unterminated",
    ] {
        assert!(err.contains(want), "no '{want}' in {err}");
    }
    assert_eq!(rows(&s, "FOR x IN t RETURN x.a"), json!(["ok"]));

    // --- Auto-detected SQL in a file not named .sql, sqlite dialect.
    let f = write(d, "lite.txt", "\n  insert into lite (k) values ('v');\n");
    let o = restore(&s, &f, &["-d", "fmt", "--sql-dialect", "sqlite"]);
    assert!(o.status.success(), "{}", text(&o).1);
    assert_eq!(rows(&s, "FOR x IN lite RETURN x.k"), json!(["v"]));
}

#[test]
fn jsonl_routing_exclusion_and_framing() {
    let tmp = TempDir::new().unwrap();
    let s = Server::start(&tmp.path().join("srv"), false);
    let d = tmp.path();

    // Legacy flat records: routing fields on the document itself, blank
    // lines, a line that is not JSON, and a record with no route at all.
    let f = write(
        d,
        "legacy.jsonl",
        "{\"_database\":\"fmt\",\"_collection\":\"flat\",\"_key\":\"a\",\"v\":1}\n\
         \n   \n\
         {\"_database\":\"fmt\",\"_collection\":\"flat\",\"_key\":\"b\",\"v\":2,\"_type\":\"user-field\"}\n\
         {\"_database\":\"fmt\",\"_collection\":\"other\",\"_key\":\"c\",\"v\":3}\n\
         {\"_key\":\"lost\",\"v\":4}\n\
         not json at all\n",
    );
    let o = restore(&s, &f, &["--create-database"]);
    let (_, err) = text(&o);
    assert!(!o.status.success());
    assert!(err.contains("Failed to parse line"), "{err}");
    assert!(
        err.contains("record with no _database/_collection"),
        "{err}"
    );
    assert!(err.contains("1 items skipped"), "{err}");
    assert!(err.contains("1 items failed"), "{err}");
    assert_eq!(
        serde_json::Value::Array(s.query(
            "fmt",
            "FOR f IN flat SORT f._key RETURN [f._key, f.v, f._type]"
        )),
        json!([["a", 1, null], ["b", 2, "user-field"]])
    );
    assert_eq!(s.count("fmt", "other"), 1);

    // Unroutable records only: an error unless --allow-skipped.
    let f = write(d, "noroute.jsonl", "{\"_key\":\"x\",\"v\":1}\n");
    let o = restore(&s, &f, &[]);
    let (_, err) = text(&o);
    assert!(!o.status.success());
    assert!(err.contains("unroutable record(s)"), "{err}");
    let o = restore(&s, &f, &["--allow-skipped"]);
    assert!(o.status.success(), "{}", text(&o).1);

    // -c sends every record into one collection, and says so once.
    let f = write(
        d,
        "two.jsonl",
        "{\"_type\":\"document\",\"_database\":\"fmt\",\"_collection\":\"one\",\"doc\":{\"_key\":\"k1\"}}\n\
         {\"_type\":\"document\",\"_database\":\"fmt\",\"_collection\":\"two\",\"doc\":{\"_key\":\"k2\"}}",
    );
    let o = restore(&s, &f, &["-c", "merged"]);
    let (_, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert_eq!(err.matches("-c/--collection overrides").count(), 1, "{err}");
    assert_eq!(s.count("fmt", "merged"), 2);

    // Exclusion patterns: one in the middle of a name, one that matches
    // nothing (a warning, not a failure).
    let f = write(
        d,
        "ex.jsonl",
        "{\"_type\":\"document\",\"_database\":\"fmt\",\"_collection\":\"ev_2024_x\",\"doc\":{\"_key\":\"e1\"}}\n\
         {\"_type\":\"document\",\"_database\":\"fmt\",\"_collection\":\"kept\",\"doc\":{\"_key\":\"e2\"}}\n",
    );
    let o = restore(&s, &f, &["--exclude-collection", "ev*20*x"]);
    let (_, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("excluding ev_2024_x"), "{err}");
    assert_eq!(s.count("fmt", "kept"), 1);
    let o = restore(
        &s,
        &f,
        &["--exclude-collection", "nope*,k*zz*q", "--overwrite"],
    );
    let (_, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("matched nothing in this dump"), "{err}");

    // Index records naming a collection not declared before, one of them
    // refused by the server (a vector index with no dimension).
    let f = write(
        d,
        "idx.jsonl",
        "{\"_type\":\"index\",\"_database\":\"fmt\",\"_collection\":\"late\",\"_index_kind\":\"persistent\",\"name\":\"by_a\",\"fields\":[\"a\"],\"unique\":true}\n\
         {\"_type\":\"index\",\"_database\":\"fmt\",\"_collection\":\"late\",\"_index_kind\":\"vector\",\"name\":\"bad_vec\",\"field\":\"v\",\"dimension\":null}\n\
         {\"_type\":\"index\",\"_database\":\"fmt\",\"_collection\":\"late\",\"_index_kind\":\"persistent\",\"name\":\"by_a\",\"fields\":[\"a\"],\"unique\":true}\n",
    );
    let o = restore(&s, &f, &[]);
    let (_, err) = text(&o);
    assert!(!o.status.success());
    assert!(
        err.contains("Failed to create vector index 'bad_vec'"),
        "{err}"
    );
    let idx = s.call("GET", "/_api/database/fmt/index/late", None);
    assert!(idx.to_string().contains("by_a"), "{idx}");

    // Constraint records the server refuses are counted as failures.
    let f = write(
        d,
        "cons.jsonl",
        "{\"_type\":\"collection\",\"_database\":\"fmt\",\"_collection\":\"cons\",\"_collectionType\":\"document\"}\n\
         {\"_type\":\"document\",\"_database\":\"fmt\",\"_collection\":\"cons\",\"doc\":{\"_key\":\"d1\",\"ref\":\"missing\",\"n\":1}}\n\
         {\"_type\":\"foreign_key\",\"_database\":\"fmt\",\"_collection\":\"cons\",\"name\":\"fk_ref\",\"field\":\"ref\",\"references\":\"nowhere\"}\n\
         {\"_type\":\"counter\",\"_database\":\"fmt\",\"_collection\":\"cons\",\"field\":\"n\",\"start\":1,\"reset\":\"day\"}\n\
         {\"_type\":\"field_rules\",\"_database\":\"fmt\",\"_collection\":\"cons\",\"rules\":[{\"field\":\"n\",\"bogus\":1}]}\n\
         {\"_type\":\"schema\",\"_database\":\"fmt\",\"_collection\":\"cons\",\"schema\":{\"type\":\"object\"},\"validationMode\":7}\n",
    );
    let o = restore(&s, &f, &[]);
    let (_, err) = text(&o);
    assert!(!o.status.success());
    assert!(
        err.contains("foreign key 'fk_ref' of fmt/cons was not declared"),
        "{err}"
    );
    assert!(
        err.contains("counter 'n' of fmt/cons was not declared"),
        "{err}"
    );
    assert!(
        err.contains("the field rules of fmt/cons were not declared"),
        "{err}"
    );
    assert!(
        err.contains("the schema of fmt/cons were not declared"),
        "{err}"
    );
    assert_eq!(s.count("fmt", "cons"), 1);

    // A collection record of another type, its type set after creation;
    // and a bogus one the server will not take.
    let f = write(
        d,
        "types.jsonl",
        "{\"_type\":\"collection\",\"_database\":\"fmt\",\"_collection\":\"rel\",\"_collectionType\":\"edge\"}\n\
         {\"_type\":\"collection\",\"_database\":\"fmt\",\"_collection\":\"rel\",\"_collectionType\":\"edge\"}\n\
         {\"_type\":\"collection\",\"_database\":\"fmt\",\"_collection\":\"sharded\",\"_collectionType\":\"timeseries\",\"_shardConfig\":{\"num_shards\":1,\"replication_factor\":1,\"shard_key\":\"_key\"}}\n\
         {\"_type\":\"collection\",\"_database\":\"fmt\",\"_collection\":\"weird\",\"_collectionType\":\"no-such-type\"}\n",
    );
    let o = restore(&s, &f, &[]);
    let (_, err) = text(&o);
    assert!(o.status.success(), "{err}");
    let colls = s.call("GET", "/_api/database/fmt/collection", None);
    let rel = colls["collections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "rel")
        .cloned()
        .unwrap();
    assert_eq!(rel["type"], "edge", "{rel}");

    // Columnar records: a declaration the server refuses, an index on a
    // column that is not there, rows into a collection that does not exist.
    let f = write(
        d,
        "col.jsonl",
        "{\"_type\":\"columnar\",\"_database\":\"fmt\",\"_collection\":\"badcol\",\"columns\":[{\"name\":\"x\",\"data_type\":\"no-such-type\"}]}\n\
         {\"_type\":\"columnar\",\"_database\":\"fmt\",\"_collection\":\"goodcol\",\"columns\":[{\"name\":\"x\",\"data_type\":\"int64\",\"indexed\":true}]}\n\
         {\"_type\":\"columnar_index\",\"_database\":\"fmt\",\"_collection\":\"goodcol\",\"column\":\"x\",\"index_type\":\"sorted\"}\n\
         {\"_type\":\"columnar_index\",\"_database\":\"fmt\",\"_collection\":\"goodcol\",\"column\":\"x\",\"index_type\":\"sorted\"}\n\
         {\"_type\":\"columnar_index\",\"_database\":\"fmt\",\"_collection\":\"goodcol\",\"column\":\"nope\",\"index_type\":\"sorted\"}\n\
         {\"_type\":\"columnar_row\",\"_database\":\"fmt\",\"_collection\":\"goodcol\",\"row\":{\"x\":1}}\n\
         {\"_type\":\"columnar_row\",\"_database\":\"fmt\",\"_collection\":\"goodcol\",\"row\":{\"x\":2}}\n\
         {\"_type\":\"columnar_row\",\"_database\":\"fmt\",\"_collection\":\"ghost\",\"row\":{\"x\":3}}\n\
         {\"_type\":\"columnar_row\",\"_collection\":\"unrouted\",\"row\":{\"x\":4}}\n",
    );
    let o = restore(&s, &f, &["--allow-skipped"]);
    let (_, err) = text(&o);
    assert!(!o.status.success());
    assert!(
        err.contains("failed to create columnar collection fmt/badcol"),
        "{err}"
    );
    assert!(
        err.contains("failed to create columnar index on fmt/goodcol.nope"),
        "{err}"
    );
    assert!(
        err.contains("columnar insert into fmt/ghost failed"),
        "{err}"
    );
    assert_eq!(
        serde_json::Value::Array(s.query("fmt", "FOR r IN goodcol SORT r.x RETURN r.x")),
        json!([1, 2])
    );
}

#[test]
fn big_batches_and_blob_framing() {
    let tmp = TempDir::new().unwrap();
    let s = Server::start(&tmp.path().join("srv"), false);
    let d = tmp.path();

    // More than one import batch (20 000 records), interleaved with a
    // second collection so the batch changes target midway.
    let mut body = String::new();
    for i in 0..20_050 {
        body.push_str(&format!(
            "{{\"_database\":\"bulk\",\"_collection\":\"many\",\"_key\":\"k{i}\",\"i\":{i}}}\n"
        ));
        if i == 10 {
            body.push_str(
                "{\"_type\":\"document\",\"_database\":\"bulk\",\"_collection\":\"side\",\"doc\":{\"_key\":\"s\"}}\n",
            );
        }
    }
    let f = write(d, "bulk.jsonl", body);
    let o = restore(&s, &f, &["--create-database"]);
    let (_, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("20051 items imported"), "{err}");
    assert_eq!(s.count("bulk", "many"), 20050);
    assert_eq!(s.count("bulk", "side"), 1);

    // A blob chunk whose payload is followed by something else than a
    // newline: the dump is misframed, the restore stops.
    let mut bad = b"{\"_type\":\"blob_chunk\",\"_database\":\"bulk\",\"_collection\":\"bin\",\"_doc_key\":\"z\",\"_chunk_index\":0,\"_data_length\":3}\n".to_vec();
    bad.extend_from_slice(b"abcX");
    let f = write(d, "misframed.jsonl", &bad);
    let o = restore(&s, &f, &[]);
    let (_, err) = text(&o);
    assert!(!o.status.success());
    assert!(err.contains("Misframed dump"), "{err}");

    // Fewer bytes than announced.
    let mut short = b"{\"_type\":\"blob_chunk\",\"_database\":\"bulk\",\"_collection\":\"bin\",\"_doc_key\":\"z\",\"_chunk_index\":2,\"_data_length\":50}\n".to_vec();
    short.extend_from_slice(b"abc");
    let f = write(d, "short.jsonl", &short);
    let o = restore(&s, &f, &[]);
    let (_, err) = text(&o);
    assert!(!o.status.success());
    assert!(err.contains("Truncated dump: expected 50 bytes"), "{err}");
    assert!(err.contains("chunk 2"), "{err}");

    // Consume the unrouted chunk, then reject the header with no length.
    // Allowing skipped routes cannot make an unframed blob recoverable.
    let mut mixed = b"{\"_type\":\"blob_chunk\",\"_collection\":\"bin\",\"_doc_key\":\"q\",\"_chunk_index\":0,\"_data_length\":2}\nhi\n".to_vec();
    mixed.extend_from_slice(
        b"{\"_type\":\"blob_chunk\",\"_database\":\"bulk\",\"_collection\":\"nolen\",\"note\":\"x\"}\n",
    );
    let f = write(d, "mixed.jsonl", &mixed);
    let o = restore(&s, &f, &["--allow-skipped"]);
    let (_, err) = text(&o);
    assert!(!o.status.success());
    assert!(err.contains("missing or invalid _data_length"), "{err}");
    assert!(!err.contains("Failed to parse line"), "{err}");
    assert!(!err.contains("Misframed"), "{err}");
}
