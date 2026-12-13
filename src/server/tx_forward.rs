//! Every transaction of a cluster runs on one node, the writer (card #1074).
//!
//! A transaction stages its writes and checks what it read against the data
//! of the node that runs it. Run on two nodes, two transactions over the
//! same document were each checked against their own node's copy, both
//! committed, and the write replicated last won: a lost update, even at
//! `serializable`. A unique value was checked the same way.
//!
//! So a node that is not the writer (`ClusterManager::writer_node`) passes
//! each transaction request on to it, with the caller's identity
//! (`auth::ON_BEHALF_OF_HEADER`, honoured only with the cluster secret), and
//! answers what the writer answered. A transaction id is then valid on any
//! node. After a commit it waits until this node has applied the writer's
//! log up to that commit, so the caller reads its own writes here.

use axum::{
    body::Body,
    extract::State,
    http::{HeaderValue, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};

use super::auth::{encode_on_behalf_of, Claims, ON_BEHALF_OF_HEADER};
use super::handlers::AppState;

/// The writer's log sequence once a commit is in it, in the commit's answer.
pub const LOG_SEQUENCE_HEADER: &str = "X-Solidb-Log-Sequence";

/// The most a request body passed on can hold, as the API's own limit.
const MAX_BODY: usize = 10 * 1024 * 1024;

/// How long a node waits for a commit's writes to come back to it.
const AWAIT_COMMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether `req` belongs to a transaction: a transaction route, or a
/// document or query route sent with `X-Transaction-ID`.
fn in_transaction(req: &Request<Body>) -> bool {
    req.uri().path().contains("/transaction/") || req.headers().contains_key("X-Transaction-ID")
}

pub async fn tx_writer_forward(
    State(state): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    if !in_transaction(&req) {
        return next.run(req).await;
    }
    let Some(manager) = state.cluster_manager.clone() else {
        return next.run(req).await;
    };
    let commit_id = req
        .uri()
        .path()
        .strip_suffix("/commit")
        .and_then(|path| path.rsplit('/').next())
        .map(str::to_owned);
    let refused = |e: crate::error::DbError| match &commit_id {
        Some(id) => super::transaction_handlers::commit_failure(id, e, Some(false)).into_response(),
        None => e.into_response(),
    };
    // Passed on already: never passed on again, so two nodes that disagree
    // for a moment do not bounce it. It runs here only if this node is the
    // writer; a writer whose lease has gone answers 503 (card #1081).
    if req.headers().contains_key(ON_BEHALF_OF_HEADER) {
        return match super::writer_election::ensure_writer(Some(&manager)) {
            Ok(()) => next.run(req).await,
            Err(e) => refused(e),
        };
    }
    let writer = match manager.writer() {
        crate::cluster::election::Writer::Alone => return next.run(req).await,
        crate::cluster::election::Writer::Unknown => {
            return refused(super::writer_election::no_writer())
        }
        crate::cluster::election::Writer::Node(writer) => writer,
    };
    if writer == manager.local_node_id() {
        return next.run(req).await;
    }
    // Without a keyfile no node can vouch for a caller to another.
    let secret = state.cluster_secret();
    if secret.is_empty() {
        tracing::warn!(
            "transaction run on this node: the writer is {writer}, but without a keyfile \
             it cannot be passed on"
        );
        return next.run(req).await;
    }
    let Some(address) = manager.get_node_api_address(&writer) else {
        return refused(crate::error::DbError::Unavailable(format!(
            "writer {writer}: its address is unknown"
        )));
    };
    let Some(claims) = req.extensions().get::<Claims>().cloned() else {
        return next.run(req).await;
    };

    let (parts, body) = req.into_parts();
    let path = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or_else(|| parts.uri.path())
        .to_string();
    let commits = parts.uri.path().ends_with("/commit");
    let Ok(body) = axum::body::to_bytes(body, MAX_BODY).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
    };

    let mut request = crate::storage::http_client::get_http_client()
        .request(
            parts.method.clone(),
            crate::cluster::http::peer_url(&address, &path),
        )
        .header("X-Cluster-Secret", secret)
        .header(ON_BEHALF_OF_HEADER, encode_on_behalf_of(&claims))
        .timeout(crate::cluster::http::request_timeout())
        .body(body);
    for name in ["content-type", "accept", "if-match", "x-transaction-id"] {
        if let Some(value) = parts.headers.get(name) {
            request = request.header(name, value);
        }
    }
    let lost = |why: &str| match &commit_id {
        Some(id) => super::transaction_handlers::commit_failure(
            id,
            crate::error::DbError::Unavailable(format!(
                "commit response from {writer} unavailable: {why}"
            )),
            None,
        )
        .into_response(),
        None => unavailable(&writer, why),
    };
    let answer = match request.send().await {
        Ok(answer) => answer,
        Err(e) => return lost(&e.to_string()),
    };
    let status = answer.status();
    let content_type = answer.headers().get("content-type").cloned();
    let sequence = answer
        .headers()
        .get(LOG_SEQUENCE_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let bytes = match answer.bytes().await {
        Ok(bytes) => bytes,
        Err(e) => return lost(&e.to_string()),
    };

    // Read your writes: the commit is answered once they are here.
    if commits && status.is_success() {
        if let Some(sequence) = sequence {
            if !manager.await_applied(&writer, sequence, AWAIT_COMMIT).await {
                tracing::warn!(
                    "transaction committed on {writer} (log sequence {sequence}), not yet \
                     replicated here after {:?}",
                    AWAIT_COMMIT
                );
            }
        }
    }

    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = status;
    if let Some(content_type) = content_type {
        response.headers_mut().insert("content-type", content_type);
    }
    if let Ok(node) = HeaderValue::from_str(&writer) {
        response.headers_mut().insert("X-Solidb-Writer", node);
    }
    response
}

fn unavailable(writer: &str, why: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        axum::Json(serde_json::json!({
            "code": 503,
            "error": format!(
                "transactions run on the writer node {writer}, which cannot be reached: {why}"
            ),
            "type": "WriterUnavailable",
        })),
    )
        .into_response()
}
