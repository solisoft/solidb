//! Resumable blob uploads: a session, its chunks, its status, completion
//! (refused while chunks are missing), abort, and the session bound to the
//! database and collection it was opened on.

use serde_json::{json, Value};

use crate::cov_harness::{delete, get, post, App, Opts, Row};

fn chunk(path: &str, bytes: &[u8], status: u16, frag: &str) -> Row {
    Row::new("POST", path, Value::Null, status, frag)
        .raw(bytes.to_vec())
        .h("Content-Type", "application/octet-stream")
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_in_chunks_is_completed_once_every_chunk_is_in() {
    let app = App::with(Opts {
        sync_log: true,
        ..Default::default()
    });
    app.db("d", &["docs", "other"]).await;
    let base = "/_api/blob/d/files/upload";
    app.assert_rows(vec![
        post(
            "/_api/blob/d/docs/upload",
            json!({"total_size": 10}),
            400,
            "is not a blob collection",
        ),
        post(
            base,
            json!({"total_size": 0}),
            400,
            "total_size must be greater than 0",
        ),
        post(
            base,
            json!({"total_size": 11u64 * 1024 * 1024 * 1024}),
            400,
            "exceeds maximum allowed size",
        ),
        post(
            base,
            json!({"total_size": 10, "chunk_size": 1024}),
            400,
            "is below minimum allowed size",
        ),
        post(
            base,
            json!({"total_size": 10, "chunk_size": 32 * 1024 * 1024}),
            400,
            "chunk_size 33554432 exceeds maximum allowed size",
        ),
    ])
    .await;

    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let (s, v) = app
        .json(
            "POST",
            base,
            json!({"total_size": data.len(), "chunk_size": 131072, "file_name": "big.bin", "mime_type": "application/x-test"}),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let id = v["upload_id"].as_str().unwrap().to_string();
    let blob_key = v["blob_key"].as_str().unwrap().to_string();
    let size = v["chunk_size"].as_u64().unwrap() as usize;
    let total = v["total_chunks"].as_u64().unwrap() as usize;
    assert!(total >= 2, "{v}");
    let pieces: Vec<&[u8]> = data.chunks(size).collect();
    assert_eq!(pieces.len(), total);

    app.assert_rows(vec![
        chunk(
            &format!("{base}/{id}/0"),
            pieces[0],
            200,
            r#""received_chunks":1"#,
        ),
        // Sent again: counted once.
        chunk(
            &format!("{base}/{id}/0"),
            pieces[0],
            200,
            r#""received_chunks":1"#,
        ),
        chunk(&format!("{base}/{id}/{total}"), b"x", 400, "out of range"),
        chunk(
            &format!("{base}/nope/0"),
            b"x",
            404,
            "Upload session not found",
        ),
        // The session belongs to the database and collection it was opened on.
        chunk(
            &format!("/_api/blob/d/other/upload/{id}/1"),
            b"x",
            404,
            "Upload session not found",
        ),
        get(&format!("{base}/{id}/status"), 200, r#""complete":false"#),
        get(
            &format!("{base}/{id}/status"),
            200,
            r#""file_name":"big.bin""#,
        ),
        get(&format!("/_api/blob/d/other/upload/{id}/status"), 404, ""),
        get(&format!("{base}/nope/status"), 404, ""),
        post(
            &format!("{base}/{id}/complete"),
            Value::Null,
            409,
            "Upload incomplete",
        ),
    ])
    .await;
    for (i, p) in pieces.iter().enumerate().skip(1) {
        let (s, b) = app.send(chunk(&format!("{base}/{id}/{i}"), p, 0, "")).await;
        assert_eq!(s, 200, "{b}");
    }
    app.assert_rows(vec![
        get(&format!("{base}/{id}/status"), 200, r#""complete":true"#),
        post(
            &format!("/_api/blob/d/other/upload/{id}/complete"),
            Value::Null,
            404,
            "",
        ),
        post(
            &format!("{base}/{id}/complete"),
            Value::Null,
            200,
            &blob_key,
        ),
        post(&format!("{base}/{id}/complete"), Value::Null, 404, ""),
    ])
    .await;
    let (s, body) = app
        .send(Row::new(
            "GET",
            &format!("/_api/blob/d/files/{blob_key}"),
            Value::Null,
            0,
            "",
        ))
        .await;
    assert_eq!(s, 200);
    assert_eq!(body, String::from_utf8_lossy(&data));
    assert!(app
        .sync_log
        .as_ref()
        .unwrap()
        .get_entries_after(0, 10_000)
        .iter()
        .any(|e| e.collection == "files" && e.key == blob_key));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_aborted_upload_is_gone() {
    let app = App::new();
    app.db("d", &[]).await;
    let base = "/_api/blob/d/files/upload";
    let (_, v) = app.json("POST", base, json!({"total_size": 5})).await;
    let id = v["upload_id"].as_str().unwrap().to_string();
    app.assert_rows(vec![
        chunk(
            &format!("{base}/{id}/0"),
            b"hello",
            200,
            r#""complete":true"#,
        ),
        delete(
            &format!("/_api/blob/d/elsewhere/upload/{id}/abort"),
            404,
            "",
        ),
        delete(&format!("{base}/{id}/abort"), 200, r#""status":"aborted""#),
        delete(
            &format!("{base}/{id}/abort"),
            404,
            "Upload session not found",
        ),
        get(&format!("{base}/{id}/status"), 404, ""),
        post(&format!("{base}/{id}/complete"), Value::Null, 404, ""),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_on_a_node_with_a_coordinator_is_distributed() {
    let app = App::with(Opts {
        keyfile: true,
        coordinator: true,
        ..Default::default()
    });
    app.db("d", &[]).await;
    let base = "/_api/blob/d/files/upload";
    let (_, v) = app.json("POST", base, json!({"total_size": 3})).await;
    let id = v["upload_id"].as_str().unwrap().to_string();
    let key = v["blob_key"].as_str().unwrap().to_string();
    app.assert_rows(vec![
        chunk(&format!("{base}/{id}/0"), b"abc", 200, ""),
        post(&format!("{base}/{id}/complete"), Value::Null, 200, &key),
        get(&format!("/_api/blob/d/files/{key}"), 200, "abc"),
    ])
    .await;
}
