//! Collection import (multipart: a JSON array, JSON lines, blob chunks in
//! binary or base64, the modes and their refusals) and export (JSON lines
//! of a plain, a blob and a sharded collection; the typed formats and what
//! they refuse), plus blobs on a sharded collection.

use serde_json::{json, Value};

use crate::cov_harness::{get, multipart, post, upload, App, Opts};

const D: &str = "/_api/database/d";

fn file(bytes: &[u8]) -> Vec<u8> {
    multipart(&[(
        "file",
        Some("data.jsonl"),
        Some("application/octet-stream"),
        bytes,
    )])
}

#[tokio::test(flavor = "multi_thread")]
async fn import_takes_an_array_json_lines_and_their_modes() {
    let app = App::new();
    app.db("d", &["c"]).await;
    let imp = |q: &str| format!("{D}/collection/c/import{q}");
    let lines = b"{\"_key\":\"l1\",\"v\":1}\n\n{\"_key\":\"l2\",\"v\":2}\nnot json\n{\"_key\":\"l3\",\"_created_at\":\"2020-01-01T00:00:00Z\",\"_updated_at\":\"2020-01-02T00:00:00Z\"}";
    app.assert_rows(vec![
        upload(
            &imp(""),
            file(br#"[{"_key": "a1", "v": 1}, {"_key": "a2", "v": 2}]"#),
            200,
            r#""count":2"#,
        ),
        upload(&imp(""), file(br#"[{"_key": "a1"}]"#), 409, ""),
        upload(&imp(""), file(b"[not json"), 400, "Invalid JSON"),
        // JSON lines: a blank line skipped, a bad one counted with its
        // reason, a last line without a newline still read.
        upload(&imp("?timestamps=keep"), file(lines), 200, r#""count":3"#),
        upload(
            &imp(""),
            file(b"{\"_key\":\"x1\"}\n{oops}\n"),
            200,
            r#""failed":1"#,
        ),
        // Upsert: by `_key`, and a document without one gets a key.
        upload(
            &imp("?mode=upsert"),
            file(b"{\"_key\":\"a1\",\"v\":10}\n{\"v\":99}\n"),
            200,
            r#""count":2"#,
        ),
        upload(
            &imp("?mode=upsert"),
            file(br#"[{"_key": "a2", "v": 20}, {"v": 98}]"#),
            200,
            r#""count":2"#,
        ),
        upload(
            &imp("?foreign_keys=never"),
            file(b"[]"),
            400,
            "is not a mode",
        ),
        upload(
            &imp("?foreign_keys=defer"),
            file(b"{\"_key\":\"f1\"}\n"),
            200,
            r#""count":1"#,
        ),
        // A file part that is empty, and a part that is not the file.
        upload(
            &imp(""),
            multipart(&[("file", Some("e.json"), None, b"")]),
            400,
            "Invalid JSON",
        ),
        upload(
            &imp(""),
            multipart(&[("other", None, None, b"[1]")]),
            200,
            r#""count":0"#,
        ),
        get(&format!("{D}/document/c/a1"), 200, r#""v":10"#),
        get(&format!("{D}/document/c/l3"), 200, "2020-01-01T00:00:00"),
        // Into a collection that is not there yet: made on the way.
        upload(
            &format!("{D}/collection/fresh/import"),
            file(b"{\"_key\":\"n\"}\n"),
            200,
            r#""count":1"#,
        ),
        get(&format!("{D}/document/fresh/n"), 200, ""),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blob_collection_round_trips_through_export_and_import() {
    let app = App::new();
    app.db("d", &[]).await;
    let content = b"hello blob world".to_vec();
    let (s, v) = {
        let row = upload(
            "/_api/blob/d/files",
            multipart(&[("file", Some("hello.txt"), Some("text/plain"), &content)]),
            0,
            "",
        );
        let (s, b) = app.send(row).await;
        (s, serde_json::from_str::<Value>(&b).unwrap_or(Value::Null))
    };
    assert_eq!(s, 200, "{v}");
    let key = v["_key"].as_str().unwrap().to_string();

    // The export carries the document, then a chunk header, its bytes and
    // a newline.
    let (s, exported) = app
        .call("GET", &format!("{D}/collection/files/export"), Value::Null)
        .await;
    assert_eq!(s, 200);
    assert!(
        exported.contains(r#""_collectionType":"blob""#),
        "{exported}"
    );
    assert!(exported.contains(r#""_type":"blob_chunk""#), "{exported}");
    assert!(exported.contains("hello blob world"), "{exported}");

    // Into a new blob collection: the binary chunk is stored again.
    app.call(
        "POST",
        &format!("{D}/collection"),
        json!({"name": "copy", "type": "blob"}),
    )
    .await;
    app.assert_rows(vec![
        upload(
            &format!("{D}/collection/copy/import"),
            file(exported.as_bytes()),
            200,
            r#""count":2"#,
        ),
        get(&format!("/_api/blob/d/copy/{key}"), 200, "hello blob world"),
    ])
    .await;

    // A chunk in base64, a chunk too large, and a file ending on a header.
    app.call(
        "POST",
        &format!("{D}/collection"),
        json!({"name": "b64", "type": "blob"}),
    )
    .await;
    let doc = "{\"_key\":\"k\",\"name\":\"x.txt\",\"size\":5,\"chunks\":1}\n".to_string();
    let chunk = "{\"_type\":\"blob_chunk\",\"_doc_key\":\"k\",\"_chunk_index\":0,\"_blob_data\":\"aGVsbG8=\"}\n";
    let header_only =
        "{\"_type\":\"blob_chunk\",\"_doc_key\":\"k\",\"_chunk_index\":1,\"_data_length\":3}";
    let huge = "{\"_type\":\"blob_chunk\",\"_doc_key\":\"k\",\"_chunk_index\":2,\"_data_length\":999999999999}\n";
    let short =
        "{\"_type\":\"blob_chunk\",\"_doc_key\":\"k\",\"_chunk_index\":2,\"_data_length\":50}\nabc";
    app.assert_rows(vec![
        upload(
            &format!("{D}/collection/b64/import"),
            file(format!("{doc}{chunk}").as_bytes()),
            200,
            r#""count":2"#,
        ),
        get("/_api/blob/d/b64/k", 200, "hello"),
        upload(
            &format!("{D}/collection/b64/import"),
            file(header_only.as_bytes()),
            200,
            "ends on a blob chunk header",
        ),
        upload(
            &format!("{D}/collection/b64/import"),
            file(huge.as_bytes()),
            400,
            "exceeds maximum allowed size",
        ),
        upload(
            &format!("{D}/collection/b64/import"),
            file(short.as_bytes()),
            400,
            "Unexpected EOF reading binary chunk",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_exports_refuse_what_they_cannot_hold() {
    let app = App::new();
    app.db("d", &["c"]).await;
    app.insert("d", "c", &[json!({"_key": "a", "v": 1})]).await;
    app.call(
        "POST",
        &format!("{D}/collection"),
        json!({"name": "blobs", "type": "blob"}),
    )
    .await;
    app.call(
        "POST",
        &format!("{D}/collection"),
        json!({"name": "sh", "numShards": 2}),
    )
    .await;
    app.assert_rows(vec![
        get(
            &format!("{D}/collection/c/export?format=jsonl"),
            200,
            r#""_key":"a""#,
        ),
        get(
            &format!("{D}/collection/c/export?format=xml"),
            400,
            "Unknown export format 'xml'",
        ),
        get(
            &format!("{D}/collection/blobs/export?format=parquet"),
            400,
            "A blob collection is exported as JSON lines only",
        ),
        get(
            &format!("{D}/collection/sh/export?format=arrow"),
            400,
            "A sharded collection is exported as JSON lines only",
        ),
        get(&format!("{D}/collection/nope/export"), 404, ""),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sharded_collection_exports_every_shard_and_stores_blobs_through_the_coordinator() {
    let app = App::with(Opts {
        keyfile: true,
        sync_log: true,
        coordinator: true,
        manager: false,
        ..Default::default()
    });
    app.db("d", &[]).await;
    app.call(
        "POST",
        &format!("{D}/collection"),
        json!({"name": "sh", "numShards": 2}),
    )
    .await;
    app.insert(
        "d",
        "sh",
        &[
            json!({"_key": "a"}),
            json!({"_key": "b"}),
            json!({"_key": "c"}),
        ],
    )
    .await;
    let (s, body) = app
        .call("GET", &format!("{D}/collection/sh/export"), Value::Null)
        .await;
    assert_eq!(s, 200);
    let keys: Vec<String> = body
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["_key"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(sorted, vec!["a", "b", "c"], "{body}");
    assert!(body.contains("_shardConfig"), "{body}");

    // A sharded blob collection: stored and read through the coordinator.
    app.call(
        "POST",
        &format!("{D}/collection"),
        json!({"name": "sb", "type": "blob", "numShards": 2}),
    )
    .await;
    let (s, b) = app
        .send(upload(
            "/_api/blob/d/sb",
            multipart(&[(
                "file",
                Some("s.bin"),
                Some("application/octet-stream"),
                b"sharded bytes",
            )]),
            0,
            "",
        ))
        .await;
    assert_eq!(s, 200, "{b}");
    let key = serde_json::from_str::<Value>(&b).unwrap()["_key"]
        .as_str()
        .unwrap()
        .to_string();
    app.assert_rows(vec![get(
        &format!("/_api/blob/d/sb/{key}"),
        200,
        "sharded bytes",
    )])
    .await;

    // An unsharded blob on a node with a sync log is logged.
    let (s, b) = app
        .send(upload(
            "/_api/blob/d/plainblobs",
            multipart(&[("file", Some("p.bin"), None, b"plain")]),
            0,
            "",
        ))
        .await;
    assert_eq!(s, 200, "{b}");
    assert!(app
        .sync_log
        .as_ref()
        .unwrap()
        .get_entries_after(0, 10_000)
        .iter()
        .any(|e| e.collection == "plainblobs"));
}

#[tokio::test(flavor = "multi_thread")]
async fn blob_uploads_refuse_a_document_collection() {
    let app = App::new();
    app.db("d", &["docs"]).await;
    app.assert_rows(vec![
        upload(
            "/_api/blob/d/docs",
            multipart(&[("file", Some("x"), None, b"x")]),
            400,
            "is not a blob collection",
        ),
        post("/_api/blob/d/docs", json!({}), 400, ""),
        get("/_api/blob/d/docs/nope", 400, "is not a blob collection"),
    ])
    .await;
}

/// A plain and a columnar collection come out as Parquet and as an Arrow
/// stream, and go back in with the same documents.
#[tokio::test(flavor = "multi_thread")]
async fn typed_exports_round_trip_over_http() {
    let app = App::new();
    app.db("d", &["c"]).await;
    let docs: Vec<Value> = (0..2500)
        .map(|i| json!({"_key": format!("k{i:04}"), "n": i, "s": format!("text {i}")}))
        .collect();
    let c = app.engine.get_database("d").unwrap();
    c.get_collection("c").unwrap().insert_batch(docs).unwrap();
    let rows: Vec<Value> = (0..50).map(|i| json!({"n": i, "s": "x"})).collect();
    app.assert_rows(vec![
        post(
            &format!("{D}/columnar"),
            json!({"name": "col", "columns": [
                {"name": "n", "type": "int64"},
                {"name": "s", "type": "string"}
            ]}),
            200,
            "",
        ),
        post(
            &format!("{D}/columnar/col/insert"),
            json!({ "rows": rows }),
            200,
            "",
        ),
    ])
    .await;

    let addr = app.serve().await;
    let client = reqwest::Client::new();
    for (format, extension, media) in [
        ("parquet", "parquet", "application/vnd.apache.parquet"),
        ("arrow", "arrows", "application/vnd.apache.arrow.stream"),
    ] {
        for (path, name, count) in [("collection/c", "c", 2500), ("columnar/col", "col", 50)] {
            let answer = client
                .get(format!("http://{addr}{D}/{path}/export?format={format}"))
                .bearer_auth(&app.token)
                .send()
                .await
                .unwrap();
            assert_eq!(answer.status(), 200, "{path} {format}");
            assert_eq!(answer.headers()["content-type"], media);
            assert_eq!(
                answer.headers()["content-disposition"],
                format!("attachment; filename=\"{name}.{extension}\"")
            );
            let bytes = answer.bytes().await.unwrap();
            let back = format!("{name}_{format}");
            app.assert_rows(vec![
                upload(
                    &format!("{D}/collection/{back}/import"),
                    file(&bytes),
                    200,
                    &format!(r#""count":{count}"#),
                ),
                get(
                    &format!("{D}/collection/{back}/count"),
                    200,
                    &format!(r#""count":{count}"#),
                ),
            ])
            .await;
        }
        app.assert_rows(vec![get(
            &format!("{D}/document/c_{format}/k2499"),
            200,
            r#""s":"text 2499""#,
        )])
        .await;
        // Again: every key is taken, and the answer says so.
        let again = client
            .get(format!(
                "http://{addr}{D}/collection/c/export?format={format}"
            ))
            .bearer_auth(&app.token)
            .send()
            .await
            .unwrap();
        let bytes = again.bytes().await.unwrap();
        app.assert_rows(vec![upload(
            &format!("{D}/collection/c_{format}/import"),
            file(&bytes),
            200,
            r#""failed":2500"#,
        )])
        .await;
    }
}

/// A file that is one JSON object, and lines whose keys are taken.
#[tokio::test(flavor = "multi_thread")]
async fn import_counts_the_batches_it_could_not_write() {
    let app = App::new();
    app.db("d", &["c"]).await;
    let import = format!("{D}/collection/c/import");
    app.assert_rows(vec![
        upload(&import, file(b"{\"_key\":\"a\"}\n"), 200, r#""count":1"#),
        upload(&import, file(b"{\"_key\":\"a\"}\n"), 200, r#""failed":1"#),
        get(&format!("{D}/collection/c/count"), 200, r#""count":1"#),
    ])
    .await;
}
