use serde_json::Value;

use crate::error::DbError;

/// Replicate blob chunks to a remote node
/// This uses the internal replication endpoint to send chunks
/// Replicate blob chunks to a remote node
/// This uses the internal replication endpoint to send chunks
pub async fn replicate_blob_to_node(
    target_node_address: &str, // e.g. "http://10.0.0.2:6745"
    database: &str,
    collection: &str,
    blob_key: &str,
    chunks: &[(u32, Vec<u8>)],
    metadata: Option<&Value>,
    cluster_secret: &str, // sent as X-Cluster-Secret to authenticate inter-node traffic
) -> Result<(), DbError> {
    // Skip if no chunks to replicate AND no metadata
    if chunks.is_empty() && metadata.is_none() {
        return Ok(());
    }

    let url = crate::cluster::http::peer_url(
        target_node_address,
        &format!(
            "/_internal/blob/replicate/{}/{}/{}",
            database, collection, blob_key
        ),
    );

    tracing::debug!(
        "Replicating {} chunks (metadata: {}) for blob {} to {}",
        chunks.len(),
        metadata.is_some(),
        blob_key,
        target_node_address
    );

    // The shared, pooled client (audit A10): a fresh `Client::new()` per chunk
    // paid a new connection each time and had no timeout at all.
    let client = crate::storage::http_client::get_http_client();
    let mut form = reqwest::multipart::Form::new();

    // Add metadata if present
    if let Some(meta) = metadata {
        let json_str = serde_json::to_string(meta)
            .map_err(|e| DbError::InternalError(format!("Failed to serialize metadata: {}", e)))?;
        let part = reqwest::multipart::Part::text(json_str)
            .mime_str("application/json")
            .map_err(|e| DbError::InternalError(format!("Invalid mime: {}", e)))?;
        form = form.part("metadata", part);
    }

    // Add each chunk as a field
    // Field name format: "chunk_<index>"
    for (index, data) in chunks {
        let part = reqwest::multipart::Part::bytes(data.clone());
        form = form.part(format!("chunk_{}", index), part);
    }

    // Chunks are large; allow more than the shared client's default, but not
    // forever — the caller awaits this inside the upload request.
    let mut req_builder = client
        .post(&url)
        .header("X-Cluster-Secret", cluster_secret)
        .timeout(std::time::Duration::from_secs(120));

    if let Some(trace_ctx) = crate::observability::get_current_trace_context() {
        req_builder = req_builder.header("traceparent", trace_ctx.to_header());
    }

    let response = req_builder
        .multipart(form)
        .send()
        .await
        .map_err(|e| DbError::InternalError(format!("Replication request failed: {}", e)))?;

    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        return Err(DbError::InternalError(format!(
            "Replication failed with status {}: {}",
            status, text
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// What the peer received: path, `X-Cluster-Secret`, body.
    type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

    /// A peer answering every POST with `status`, recording each request.
    async fn peer(status: u16) -> (String, Seen) {
        let seen: Seen = Arc::default();
        let record = seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/{*path}",
            axum::routing::post(
                move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: String| {
                    let record = record.clone();
                    async move {
                        let secret = headers
                            .get("X-Cluster-Secret")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        record
                            .lock()
                            .unwrap()
                            .push((uri.path().to_string(), secret, body));
                        (
                            axum::http::StatusCode::from_u16(status).unwrap(),
                            "peer says no",
                        )
                    }
                },
            ),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn chunks_and_metadata_reach_the_peer() {
        let (addr, seen) = peer(200).await;
        let meta = serde_json::json!({"name": "a.txt"});
        replicate_blob_to_node(
            &addr,
            "app",
            "files",
            "b1",
            &[(0, b"hello".to_vec())],
            Some(&meta),
            "s3cret",
        )
        .await
        .expect("a 200 is success");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let (path, secret, body) = &seen[0];
        assert_eq!(path, "/_internal/blob/replicate/app/files/b1");
        assert_eq!(secret, "s3cret");
        assert!(body.contains("name=\"chunk_0\""), "{body}");
        assert!(body.contains("hello"), "{body}");
        assert!(body.contains(r#"{"name":"a.txt"}"#), "{body}");
    }

    /// Metadata alone is still sent.
    #[tokio::test]
    async fn metadata_alone_is_sent_and_a_refusal_is_an_error() {
        let (addr, seen) = peer(500).await;
        let meta = serde_json::json!({"name": "a.txt"});
        let error = replicate_blob_to_node(&addr, "app", "files", "b1", &[], Some(&meta), "s")
            .await
            .expect_err("a 500 is a failure");
        assert!(error.to_string().contains("peer says no"), "{error}");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn nothing_to_send_contacts_no_one() {
        let (addr, seen) = peer(500).await;
        replicate_blob_to_node(&addr, "app", "files", "b1", &[], None, "s")
            .await
            .expect("nothing to do");
        assert!(seen.lock().unwrap().is_empty());
    }
}
