//! The node-to-node blob routes (`/_internal/blob/...`): a replica's chunks
//! and metadata, one chunk fetched by a peer, and an upload a coordinator
//! forwards to a shard's node. Each needs the cluster secret.

use serde_json::{json, Value};

use crate::cov_harness::{get, multipart, App, Opts, Part, Row, BOUNDARY, SECRET};

const R: &str = "/_internal/blob/replicate/d";
const U: &str = "/_internal/blob/upload/d";

fn peer_upload(path: &str, parts: &[Part<'_>], status: u16, frag: &str) -> Row {
    Row::new("POST", path, Value::Null, status, frag)
        .anon()
        .raw(multipart(parts))
        .h(
            "Content-Type",
            &format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .h("X-Cluster-Secret", SECRET)
}

fn peer_get(path: &str, status: u16, frag: &str) -> Row {
    get(path, status, frag).anon().h("X-Cluster-Secret", SECRET)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_stores_and_reads_blob_chunks_with_the_secret() {
    let app = App::with(Opts {
        keyfile: true,
        sync_log: true,
        ..Default::default()
    });
    app.db("d", &["docs"]).await;
    app.call(
        "POST",
        "/_api/database/d/collection",
        json!({"name": "files", "type": "blob"}),
    )
    .await;
    let meta = br#"{"_key": "k1", "name": "a.txt", "size": 5, "chunks": 1}"#;
    app.assert_rows(vec![
        // Replicated chunks and their metadata.
        peer_upload(
            &format!("{R}/files/k1"),
            &[
                ("metadata", None, None, meta),
                ("chunk_0", None, None, b"hello"),
                ("chunk_x", None, None, b"ignored"),
            ],
            200,
            r#""chunks_received":1"#,
        ),
        peer_upload(
            &format!("{R}/files/k1"),
            &[("metadata", None, None, meta)],
            200,
            r#""metadata_inserted":true"#,
        ),
        peer_upload(
            &format!("{R}/files/k2"),
            &[
                ("metadata", None, None, b"not json"),
                ("chunk_0", None, None, b"x"),
            ],
            200,
            r#""metadata_inserted":false"#,
        ),
        peer_upload(
            &format!("{R}/files/other"),
            &[("metadata", None, None, meta)],
            400,
            "does not match URL path",
        ),
        peer_upload(
            &format!("{R}/docs/k1"),
            &[("chunk_0", None, None, b"x")],
            400,
            "is not a blob collection",
        ),
        Row::new(
            "POST",
            &format!("{R}/files/k1"),
            Value::Null,
            400,
            "Invalid cluster secret",
        )
        .anon()
        .raw(multipart(&[("chunk_0", None, None, b"x")]))
        .h(
            "Content-Type",
            &format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .h("X-Cluster-Secret", "wrong"),
        // One chunk, fetched by a peer.
        peer_get(&format!("{R}/files/k1/chunk/0"), 200, "hello"),
        peer_get(&format!("{R}/files/k1/chunk/7"), 404, "Chunk 7 not found"),
        peer_get(
            &format!("{R}/files/k1/chunk/abc"),
            400,
            "Invalid chunk index",
        ),
        peer_get(
            &format!("{R}/docs/k1/chunk/0"),
            400,
            "is not a blob collection",
        ),
        get(
            &format!("{R}/files/k1/chunk/0"),
            400,
            "Invalid cluster secret",
        )
        .anon(),
        get("/_api/blob/d/files/k1", 200, "hello"),
        // An upload a coordinator forwards: the collection made on the way.
        peer_upload(
            &format!("{U}/shard_s0"),
            &[
                (
                    "metadata",
                    None,
                    None,
                    br#"{"_key": "u1", "name": "u.bin"}"#,
                ),
                ("chunk_0", None, None, b"forwarded"),
                ("chunk_z", None, None, b""),
            ],
            200,
            r#""_key":"u1""#,
        ),
        peer_get(&format!("{R}/shard_s0/u1/chunk/0"), 200, "forwarded"),
        peer_upload(
            &format!("{U}/shard_s0"),
            &[("metadata", None, None, b"{oops")],
            400,
            "Invalid metadata JSON",
        ),
        peer_upload(
            &format!("{U}/shard_s0"),
            &[("chunk_0", None, None, b"x")],
            400,
            "Metadata field must come before chunks",
        ),
        peer_upload(
            &format!("{U}/shard_s0"),
            &[
                ("metadata", None, None, br#"{"name": "nokey"}"#),
                ("chunk_0", None, None, b"x"),
            ],
            400,
            "Metadata missing _key field",
        ),
        peer_upload(
            &format!("{U}/shard_s0"),
            &[("metadata", None, None, br#"{"name": "nokey"}"#)],
            400,
            "Metadata must contain _key",
        ),
        peer_upload(
            &format!("{U}/shard_s0"),
            &[("other", None, None, b"x")],
            400,
            "No metadata provided",
        ),
        peer_upload(
            &format!("{U}/docs"),
            &[("metadata", None, None, meta)],
            400,
            "is not a blob collection",
        ),
    ])
    .await;
    assert!(app
        .sync_log
        .as_ref()
        .unwrap()
        .get_entries_after(0, 10_000)
        .iter()
        .any(|e| e.collection == "files" && e.key == "k1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_without_a_keyfile_refuses_the_blob_routes() {
    let app = App::new();
    app.db("d", &[]).await;
    app.assert_rows(vec![
        peer_get(
            &format!("{R}/files/k1/chunk/0"),
            500,
            "Cluster keyfile not configured",
        ),
        peer_upload(
            &format!("{U}/files"),
            &[("metadata", None, None, b"{}")],
            500,
            "Cluster keyfile not configured",
        ),
    ])
    .await;
}
