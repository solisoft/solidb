//! The writer election between nodes (cards #1079–#1081): the requests of
//! `cluster::election`, carried over the cluster's HTTP API.

use std::sync::Arc;

use axum::{extract::State, Extension, Json};

use crate::cluster::election::{LeaseAnswer, LeaseRequest, Writer, TICK};
use crate::cluster::manager::ClusterManager;
use crate::error::DbError;
use crate::server::auth::{Claims, CLUSTER_INTERNAL_SUB};
use crate::server::handlers::AppState;

/// Run the election rounds of `manager` for as long as the server runs.
pub fn spawn(manager: Arc<ClusterManager>, secret: String) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            manager.election_tick(&secret).await;
        }
    });
}

/// `POST /_api/cluster/writer-lease`, between nodes only: a candidate asks
/// for this node's vote, or the writer renews its lease.
pub async fn writer_lease(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(req): Json<LeaseRequest>,
) -> Result<Json<LeaseAnswer>, DbError> {
    if claims.sub != CLUSTER_INTERNAL_SUB {
        return Err(DbError::Forbidden(
            "only a node of the cluster takes part in the writer election".to_string(),
        ));
    }
    let manager = state
        .cluster_manager
        .as_ref()
        .ok_or_else(|| DbError::BadRequest("this node is not in a cluster".to_string()))?;
    Ok(Json(manager.election_request(&req)))
}

/// `POST /_api/cluster/sync-now`, between nodes only: the writer waits for
/// a majority to hold a commit (card #1086) and asks for the pull at once.
pub async fn sync_now(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<serde_json::Value>, DbError> {
    if claims.sub != CLUSTER_INTERNAL_SUB {
        return Err(DbError::Forbidden(
            "only a node of the cluster asks for a pull".to_string(),
        ));
    }
    if let Some(manager) = state.cluster_manager.as_ref() {
        manager.sync_now();
    }
    Ok(Json(serde_json::json!({"ok": true})))
}

/// How long a writer's commit waits for a majority to hold it.
pub const AWAIT_MAJORITY: std::time::Duration = std::time::Duration::from_secs(5);

/// After a commit on the writer: answer once a majority holds it (card
/// #1086). Past [`AWAIT_MAJORITY`] the commit is here and its fate open
/// (the next writer may set it aside): 504, as for a lost answer.
pub async fn await_majority(
    manager: Option<&Arc<ClusterManager>>,
    position: u64,
    secret: &str,
) -> Result<(), DbError> {
    let Some(manager) = manager else {
        return Ok(());
    };
    // Not "is it still the writer": a lease lost since the commit makes it
    // all the more needed.
    if manager.writer() == Writer::Alone {
        return Ok(());
    }
    if manager
        .await_majority(position, secret, AWAIT_MAJORITY)
        .await
    {
        return Ok(());
    }
    // Nobody pulls this writer's commits: another must write (card #1231).
    manager.step_down();
    Err(DbError::Timeout(format!(
        "the commit is stored on the writer node, but no majority of the cluster had it \
         after {:?}: if the writer is replaced now, it is set aside; read before retrying",
        AWAIT_MAJORITY
    )))
}

/// Refuse unless this node may write for the cluster now: it is alone, or
/// it holds the writer's lease. A commit checks it last, so that a writer
/// paused past its lease does not commit when it wakes.
pub fn ensure_writer(manager: Option<&Arc<ClusterManager>>) -> Result<(), DbError> {
    let Some(manager) = manager else {
        return Ok(());
    };
    match manager.writer() {
        Writer::Alone => Ok(()),
        Writer::Node(node) if node == manager.local_node_id() => Ok(()),
        Writer::Node(node) => Err(DbError::Unavailable(format!(
            "this node is not the writer: transactions run on {node}; try again"
        ))),
        Writer::Unknown => Err(no_writer()),
    }
}

pub fn no_writer() -> DbError {
    DbError::Unavailable(
        "no writer node is elected right now (a node starting, or the writer \
         changing); try again in a few seconds"
            .to_string(),
    )
}

/// A node still receiving its first full sync (`ClusterManager::is_joining`)
/// refuses client writes with 503: it has neither the data nor, for a
/// moment, the unique indexes that would have it ask the writer
/// (`faults cluster`, disk-loss). Requests between nodes pass.
pub async fn joining_guard(
    State(state): State<AppState>,
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let writes = !matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    );
    let joining = state
        .cluster_manager
        .as_ref()
        .is_some_and(|m| m.is_joining());
    let internal = req.headers().contains_key("X-Cluster-Secret");
    if writes && joining && !internal && req.uri().path().starts_with("/_api/database/") {
        return DbError::Unavailable(
            "this node is joining the cluster and has not received its data yet; try again \
             in a few seconds, or on another node"
                .to_string(),
        )
        .into_response();
    }
    next.run(req).await
}
