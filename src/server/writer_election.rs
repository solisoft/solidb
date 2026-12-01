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
