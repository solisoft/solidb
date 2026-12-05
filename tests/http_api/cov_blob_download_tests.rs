//! A blob download whose chunks are not all here: a chunk no node has
//! fails the response rather than truncating it silently, and a stored
//! content type that is not a valid header is served as octet-stream.

use serde_json::json;
use tower::ServiceExt;

use crate::cov_harness::{App, Opts};

#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_no_node_has_fails_the_download() {
    let app = App::with(Opts {
        keyfile: true,
        coordinator: true,
        ..Default::default()
    });
    app.db("d", &[]).await;
    app.call(
        "POST",
        "/_api/database/d/collection",
        json!({"name": "files", "type": "blob"}),
    )
    .await;
    let coll = app
        .engine
        .get_database("d")
        .unwrap()
        .get_collection("files")
        .unwrap();
    // Two chunks declared, one stored; a type with a newline in it.
    coll.insert(
        json!({"_key": "half", "name": "h.txt", "type": "text/plain\nX-Evil: 1", "chunks": 2}),
    )
    .unwrap();
    coll.put_blob_chunk("half", 0, b"first").unwrap();

    let resp = app
        .router
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/_api/blob/d/files/half")
                .header("Authorization", format!("Bearer {}", app.token))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/octet-stream"
    );
    assert!(resp.headers().get("x-evil").is_none());
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await;
    let err = body.expect_err("a missing chunk must fail the body");
    assert!(
        format!("{err:?} {err}").contains("blob chunk 1 of 2 missing"),
        "{err}"
    );
    assert!(crate::cov_harness::logged(&[
        "chunk 1 missing on all nodes"
    ]));
}
