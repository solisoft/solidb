//! Unique values on a cluster, the server's side (card #1075).
//!
//! Every node checks a unique value against its own data
//! (`Collection::check_unique_constraints`); two nodes inserting the same
//! value both passed, and replication then stored both documents on every
//! node. With this arbiter (`storage::unique_arbiter`), a value that passed
//! here is claimed on the writer node (`ClusterManager::writer_node`) for
//! the document: the writer checks it against its own data and against the
//! values it was asked for in the last [`HOLD`], which its data does not
//! show until they are replicated to it.
//!
//! A node that cannot reach the writer refuses the write: a unique index
//! that held only while the network did would not be one.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::{extract::State, Extension, Json};
use once_cell::sync::Lazy;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::cluster::election::Writer;
use crate::cluster::manager::ClusterManager;
use crate::error::{DbError, DbResult};
use crate::server::auth::{Claims, CLUSTER_INTERNAL_SUB};
use crate::server::handlers::AppState;
use crate::storage::unique_arbiter::Claim;

/// How long the writer holds a value claimed for a document before the
/// document's own replication shows it there.
const HOLD: Duration = Duration::from_secs(60);

/// How long a node waits for the writer's answer.
const ASK_TIMEOUT: Duration = Duration::from_secs(5);

/// The calls to the writer run here, never on the server's workers: the
/// write waiting for one blocks its thread, and on the server's runtime
/// enough of them would leave no thread to drive the calls.
static ASKS: Lazy<tokio::runtime::Runtime> = Lazy::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("solidb-unique")
        .enable_all()
        .build()
        .expect("the unique-claim runtime starts")
});

static INSTALLED: OnceLock<Arc<UniqueClaims>> = OnceLock::new();

pub struct UniqueClaims {
    manager: Arc<ClusterManager>,
    secret: String,
    /// (collection, token) -> (document key, when claimed).
    held: Mutex<HashMap<(String, String), (String, Instant)>>,
}

impl UniqueClaims {
    /// Arbitrate the unique values of `storage`'s writes through the
    /// cluster's writer node.
    pub fn install(
        storage: &crate::storage::StorageEngine,
        manager: Arc<ClusterManager>,
        secret: String,
    ) {
        let claims = INSTALLED
            .get_or_init(|| {
                Arc::new(UniqueClaims {
                    manager,
                    secret,
                    held: Mutex::new(HashMap::new()),
                })
            })
            .clone();
        storage.set_unique_arbiter(Arc::new(move |claim: &Claim<'_>| claims.claim(claim)));
    }

    fn claim(&self, claim: &Claim<'_>) -> DbResult<()> {
        match self.manager.writer() {
            // Alone: this node's own check is the whole check.
            Writer::Alone => Ok(()),
            // A node of a cluster that knows no writer yet (starting, or the
            // writer changing) cannot tell whether another holds the value
            // (card #1079).
            Writer::Unknown => Err(DbError::Unavailable(
                "unique values are checked by the writer node, and none is elected right \
                 now; try again in a few seconds"
                    .to_string(),
            )),
            Writer::Node(writer) if writer == self.manager.local_node_id() => {
                self.hold(claim.collection, claim.key, &claim.tokens)
            }
            Writer::Node(writer) => self.ask(&writer, claim),
        }
    }

    /// On the writer: hold `tokens` for `key`, unless another document
    /// holds one of them.
    fn hold(&self, collection: &str, key: &str, tokens: &[String]) -> DbResult<()> {
        let now = Instant::now();
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if held.len() > 4096 {
            held.retain(|_, (_, at)| now.duration_since(*at) < HOLD);
        }
        for token in tokens {
            if let Some((holder, at)) = held.get(&(collection.to_string(), token.clone())) {
                if holder != key && now.duration_since(*at) < HOLD {
                    let index = token.split(':').next().unwrap_or(token);
                    return Err(DbError::InvalidDocument(format!(
                        "Unique constraint violated: the value of index '{index}' is held by \
                         document '{holder}', written through another node or by a transaction \
                         not committed yet"
                    )));
                }
            }
        }
        for token in tokens {
            held.insert(
                (collection.to_string(), token.clone()),
                (key.to_string(), now),
            );
        }
        Ok(())
    }

    /// On any other node: have the writer check and hold the values.
    fn ask(&self, writer: &str, claim: &Claim<'_>) -> DbResult<()> {
        let unreachable = |why: String| {
            DbError::InternalError(format!(
                "unique values are checked by the writer node {writer}, which cannot be \
                 reached: {why}"
            ))
        };
        let address = self
            .manager
            .get_node_api_address(writer)
            .ok_or_else(|| unreachable("its address is unknown".to_string()))?;
        let url = crate::cluster::http::peer_url(&address, "/_api/cluster/unique-claim");
        let body = json!({
            "collection": claim.collection,
            "key": claim.key,
            "document": claim.document,
        });
        let secret = self.secret.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        ASKS.spawn(async move {
            let answer = async {
                let response = crate::storage::http_client::get_http_client()
                    .post(&url)
                    .header("X-Cluster-Secret", secret)
                    .header("X-Shard-Direct", "true")
                    .json(&body)
                    .timeout(ASK_TIMEOUT)
                    .send()
                    .await
                    .map_err(|e| e.to_string())?;
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                Ok::<_, String>((status, text))
            }
            .await;
            let _ = tx.send(answer);
        });
        let (status, text) = rx
            .recv_timeout(ASK_TIMEOUT + Duration::from_secs(1))
            .map_err(|_| unreachable("no answer".to_string()))?
            .map_err(unreachable)?;
        if status.is_success() {
            return Ok(());
        }
        let message = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
            .unwrap_or(text);
        if status == reqwest::StatusCode::BAD_REQUEST {
            Err(DbError::InvalidDocument(message))
        } else if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            // The writer changed: the next attempt asks the new one.
            Err(DbError::Unavailable(message))
        } else {
            Err(unreachable(format!("{status}: {message}")))
        }
    }
}

#[derive(Deserialize)]
pub struct UniqueClaimRequest {
    /// `db:coll`
    collection: String,
    key: String,
    document: Value,
}

/// `POST /_api/cluster/unique-claim`, between nodes only: check the
/// document's unique values against this node's data and hold them for
/// it, as a write of it here would.
pub async fn unique_claim(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(req): Json<UniqueClaimRequest>,
) -> Result<Json<Value>, DbError> {
    if claims.sub != CLUSTER_INTERNAL_SUB {
        return Err(DbError::Forbidden(
            "only a node of the cluster claims unique values".to_string(),
        ));
    }
    // Only the writer holds values: a node that lost the lease, or has not
    // caught up since it was elected, would hold them against stale data.
    crate::server::writer_election::ensure_writer(state.cluster_manager.as_ref())?;
    let collection = state.storage.get_collection(&req.collection).ok();
    // A collection not here yet (created on the asking node, not
    // replicated) has nothing to conflict with, nor an index to read the
    // values with.
    tokio::task::spawn_blocking(move || match collection {
        Some(collection) => collection.check_unique_constraints(&req.key, &req.document),
        None => Ok(()),
    })
    .await
    .map_err(|e| DbError::InternalError(format!("unique claim task failed: {e}")))??;
    Ok(Json(json!({"ok": true})))
}
