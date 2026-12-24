use super::query::write_actor_for_collection;
use super::system::{is_physical_shard_collection, is_protected_collection, AppState};
use crate::{
    error::DbError,
    server::response::ApiResponse,
    storage::{http_client::get_http_client, query_cache},
    sync::{LogEntry, Operation},
    transaction::TransactionId,
};
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Json,
};
use serde::Deserialize;
use serde_json::Value;

// ==================== Helper Functions ====================

/// True when the request is a peer node's direct shard operation: it carries
/// `X-Shard-Direct` *and* `auth_middleware` verified the cluster secret.
///
/// Audit C1: the header alone used to be enough, and it is client-settable —
/// any caller could skip shard routing, or reach the replica/verify
/// endpoints, by adding it next to their own token.
fn is_verified_shard_direct(
    headers: &HeaderMap,
    claims: Option<&crate::server::auth::Claims>,
) -> bool {
    headers.contains_key("X-Shard-Direct")
        && claims.is_some_and(crate::server::auth::is_cluster_internal)
}

/// Refuse node-to-node endpoints to anything but the verified cluster identity.
fn require_cluster_internal(
    claims: Option<&crate::server::auth::Claims>,
    endpoint: &str,
) -> Result<(), DbError> {
    if claims.is_some_and(crate::server::auth::is_cluster_internal) {
        Ok(())
    } else {
        Err(DbError::Forbidden(format!(
            "{} is an internal cluster endpoint",
            endpoint
        )))
    }
}

pub fn get_transaction_id(headers: &HeaderMap) -> Result<Option<TransactionId>, DbError> {
    let mut ids = headers.get_all("X-Transaction-ID").iter();
    let Some(value) = ids.next() else {
        return Ok(None);
    };
    let invalid = || DbError::BadRequest("Invalid transaction ID".into());
    if ids.next().is_some() {
        return Err(invalid());
    }
    let raw = value.to_str().map_err(|_| invalid())?;
    let id = raw
        .strip_prefix("tx:")
        .unwrap_or(raw)
        .parse::<u64>()
        .map_err(|_| invalid())?;
    Ok(Some(TransactionId::from_u64(id)))
}

/// Inject auto-generated embeddings into a document for any vector indexes
/// on the collection that declare an `embedding_source`.
/// This is the API-layer hook that enables "just insert text" semantic search / GraphRAG.
async fn inject_auto_embeddings_if_needed(
    storage: &std::sync::Arc<crate::storage::StorageEngine>,
    db_name: &str,
    collection: &crate::storage::Collection,
    mut data: serde_json::Value,
) -> Result<serde_json::Value, DbError> {
    use crate::server::llm_client::LLMClient;
    use crate::storage::index::VectorIndexConfig;

    let configs: Vec<VectorIndexConfig> = collection.get_all_vector_index_configs();
    if configs.is_empty() {
        return Ok(data);
    }

    // Only act on objects
    if !data.is_object() {
        return Ok(data);
    }

    let obj = data.as_object_mut().unwrap();

    for config in configs {
        if let Some(ref source_field) = config.embedding_source {
            let target_field = config.field.clone();
            // If the target vector field is already present and looks valid, skip
            if let Some(existing) = obj.get(&target_field) {
                if let Some(arr) = existing.as_array() {
                    if arr.len() == config.dimension {
                        continue;
                    }
                }
            }

            // Get source text (owned, so we can mutate `obj` afterwards).
            let text = match obj.get(source_field).and_then(|v| v.as_str()) {
                Some(t) if !t.trim().is_empty() => t.to_string(),
                _ => continue,
            };

            // Embeddings default to OpenAI; the chat/NL default stays Anthropic.
            // An index may override the provider via `embedding_provider`.
            let provider = config
                .embedding_provider
                .clone()
                .unwrap_or_else(|| "openai".to_string());

            // Auto-embedding is best-effort: a provider/config error, a transient
            // outage, or a dimension mismatch must NOT fail the insert (that would
            // brick every write to the collection). Log and store the document
            // without a vector instead.
            let client = match LLMClient::from_storage(
                storage,
                db_name,
                Some(&provider),
                config.embedding_model.clone(),
            ) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(
                        "Auto-embedding skipped for vector index '{}' (provider {}): {}",
                        config.name,
                        provider,
                        e
                    );
                    continue;
                }
            };
            let emb = match client.embed(&text).await {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!(
                        "Auto-embedding failed for field '{}' in vector index '{}': {}",
                        source_field,
                        config.name,
                        e
                    );
                    continue;
                }
            };
            if emb.len() != config.dimension {
                tracing::warn!(
                    "Auto-embedding dimension mismatch for index '{}': provider returned {}, \
                     expected {} — storing document without vector",
                    config.name,
                    emb.len(),
                    config.dimension
                );
                continue;
            }
            obj.insert(target_field, serde_json::json!(emb));
        }
    }

    Ok(data)
}

// ==================== Structs ====================

/// Copy shard data from a source node (used for healing)
#[derive(Debug, Deserialize)]
pub struct CopyShardRequest {
    pub source_address: String,
}

// ==================== Handlers ====================

/// Held around a write that is appended to the replication log next, so
/// that a process killed in between logs it when it starts again. `None` for
/// a sharded collection, whose documents are not logged.
fn watch_log(
    state: &AppState,
    collection: &crate::storage::Collection,
    database: &str,
    name: &str,
) -> Option<crate::storage::unlogged::Watch> {
    let log = state.replication_log.as_ref()?;
    if state.storage.is_physical_shard(database, name) || collection.get_shard_config().is_some() {
        return None;
    }
    log.watch()
}

pub async fn insert_document(
    State(state): State<AppState>,
    claims: Option<axum::Extension<crate::server::auth::Claims>>,
    Path((db_name, coll_name)): Path<(String, String)>,
    headers: HeaderMap,
    Json(data): Json<Value>,
) -> Result<Json<Value>, DbError> {
    let transaction_id = get_transaction_id(&headers)?;
    let database = state.storage.get_database(&db_name)?;
    // Auto-create document collection on first insert, mirroring the blob
    // pattern in `blobs.rs` / `blob_upload.rs`. Indexes / unique constraints
    // still have to be added by an explicit migration; this only handles
    // the bare collection so the first `Model.create(...)` doesn't 404 on a
    // fresh database.
    let actor = write_actor_for_collection(&state, claims.as_deref(), &db_name, &coll_name).await;
    let collection = match database.get_collection_for_write(&coll_name, actor) {
        Ok(coll) => coll,
        Err(DbError::CollectionNotFound(_)) => {
            // Each auto-creation is a `create_cf`, which rewrites and fsyncs
            // the whole OPTIONS file — a cost proportional to the instance's
            // *total* column-family count. An instance whose schema is
            // managed elsewhere can refuse them outright.
            if !crate::storage::cf_ops::auto_create_enabled() {
                return Err(DbError::CollectionNotFound(coll_name));
            }
            crate::storage::cf_ops::record_autocreate();
            tracing::info!(
                "Auto-creating document collection {}/{}",
                db_name,
                coll_name
            );
            if claims
                .as_deref()
                .is_some_and(crate::server::auth::is_cluster_internal)
            {
                database.create_collection(coll_name.clone(), None)?;
            } else {
                database.create_user_collection(coll_name.clone(), None)?;
            }
            database.get_collection_for_write(&coll_name, actor)?
        }
        Err(e) => return Err(e),
    };

    // Auto-embeddings: if vector indexes declare embedding_source, synthesize vectors
    // from text fields before the core insert (supports full _env + provider config).
    let data =
        inject_auto_embeddings_if_needed(&state.storage, &db_name, &collection, data).await?;

    // Check for transaction context
    if let Some(tx_id) = transaction_id {
        let tx_manager = state.storage.transaction_manager()?;
        let tx_arc = tx_manager.get(tx_id)?;
        let mut tx = tx_arc
            .write()
            .map_err(|_| DbError::InternalError("Transaction lock poisoned".into()))?;
        let wal = tx_manager.wal().clone();
        let lock_manager = tx_manager.lock_manager().clone();

        let doc = collection.insert_tx(&mut tx, &wal, &lock_manager, data)?;

        // No replication log for transactional write yet (will happen on commit)

        return Ok(Json(doc.to_value()));
    }

    // Check for sharding
    // If sharded and we have a coordinator, use it
    if let Some(shard_config) = collection.get_shard_config() {
        tracing::info!(
            "[INSERT] shard_config found: num_shards={}",
            shard_config.num_shards
        );
        if shard_config.num_shards > 0 {
            if let Some(ref coordinator) = state.shard_coordinator {
                // A forwarded key claim targets the logical name, while
                // the final primary write addresses the physical shard.
                let direct = is_verified_shard_direct(&headers, claims.as_deref());
                let forwarded = direct && headers.contains_key("X-Key-Claim");
                if !direct || forwarded {
                    let keep_times = forwarded
                        && headers
                            .get("X-Keep-Timestamps")
                            .is_some_and(|v| v == "true");
                    let doc = coordinator
                        .insert_claimed(
                            &db_name,
                            &coll_name,
                            &shard_config,
                            data,
                            keep_times,
                            forwarded,
                        )
                        .await?;

                    // NOTE: Don't add to replication log here!
                    // If we forwarded to another node, that node adds to its log.
                    // If we stored locally (we're the primary), ShardCoordinator already
                    // returned from collection.insert() which doesn't add to log -
                    // but the X-Shard-Direct path on the primary handles replication.
                    // So replication log entry is only added by the PRIMARY node via X-Shard-Direct path.

                    return Ok(Json(doc));
                }
                // If X-Shard-Direct header present, fall through to direct insert (replica receiving forwarded data)
            } else {
                // Sharded collection but no coordinator - this is an error state
                tracing::error!(
                    "[INSERT] Sharded collection {}/{} but no shard_coordinator available!",
                    db_name,
                    coll_name
                );
                return Err(DbError::InternalError(
                    "Sharded collection requires ShardCoordinator".to_string(),
                ));
            }
        }
    }

    // Only reach here for:
    // 1. Non-sharded collections
    // 2. Sharded with X-Shard-Direct header (PRIMARY receiving forwarded insert)
    if state.storage.is_physical_shard(&db_name, &coll_name) {
        if let Some(ref coordinator) = state.shard_coordinator {
            coordinator.check_primary(&db_name, &coll_name)?;
        }
    }
    let doc = if is_verified_shard_direct(&headers, claims.as_deref())
        && headers
            .get("X-Keep-Timestamps")
            .is_some_and(|v| v == "true")
    {
        collection
            .insert_batch_keeping_times(vec![data])?
            .pop()
            .ok_or_else(|| DbError::InternalError("Missing inserted row".into()))?
    } else {
        let _unlogged = watch_log(&state, &collection, &db_name, &coll_name);
        collection.insert(data)?
    };
    // A write to this node's copy of a shard, as its primary: the
    // shard's replicas get it before it is answered (card #1091).
    if state.storage.is_physical_shard(&db_name, &coll_name) {
        if let Some(ref coordinator) = state.shard_coordinator {
            coordinator
                .replicate_if_primary(
                    &db_name,
                    &coll_name,
                    vec![(doc.key.clone(), Some(doc.to_value()))],
                )
                .await?;
        }
    }

    // Add to replication log ONLY for non-sharded collections
    // Physical shard collections are partitioned across the cluster - do NOT replicate them
    // to all nodes (that would defeat the purpose of sharding for horizontal scaling)
    let is_shard = state.storage.is_physical_shard(&db_name, &coll_name);
    if !is_shard {
        if let Some(ref log) = state.replication_log {
            let entry = LogEntry {
                sequence: 0,
                node_id: "".to_string(),
                database: db_name.clone(),
                collection: coll_name.clone(),
                operation: Operation::Insert,
                key: doc.key.clone(),
                data: serde_json::to_vec(&doc.to_value()).ok(),
                timestamp: chrono::Utc::now().timestamp_millis() as u64,
                origin_sequence: None,
            };
            let position = log.append(entry);
            if let Some(ref mgr) = state.cluster_manager {
                if mgr.cluster_size() > 1 {
                    let secret = state.cluster_secret();
                    if !mgr
                        .await_majority(
                            position,
                            &secret,
                            crate::server::writer_election::AWAIT_MAJORITY,
                        )
                        .await
                    {
                        return Err(DbError::Timeout(
                            "the document insert is stored locally, but no majority of the cluster had it yet; read before retrying".to_string(),
                        ));
                    }
                }
            }
        }
    }

    // Invalidate query cache for this collection
    query_cache::get_query_cache().invalidate_collection(&coll_name);

    Ok(Json(doc.to_value()))
}

/// Batch insert endpoint for internal shard forwarding
/// Accepts an array of documents and inserts them all in one request
pub async fn insert_documents_batch(
    State(state): State<AppState>,
    claims: Option<axum::Extension<crate::server::auth::Claims>>,
    Path((db_name, coll_name)): Path<(String, String)>,
    headers: HeaderMap,
    Json(documents): Json<Vec<Value>>,
) -> Result<Json<Value>, DbError> {
    // This is always a direct shard operation (internal API)
    // X-Shard-Direct should be required
    if !headers.contains_key("X-Shard-Direct") {
        return Err(DbError::BadRequest(
            "Batch endpoint requires X-Shard-Direct header".to_string(),
        ));
    }
    require_cluster_internal(claims.as_deref(), "_batch")?;

    let database = state.storage.get_database(&db_name)?;
    let actor = write_actor_for_collection(&state, claims.as_deref(), &db_name, &coll_name).await;
    let collection = database.get_collection_for_write(&coll_name, actor)?;

    // Use upsert for physical shard collections (prevents duplicates during resharding)
    // Physical shards have names like "users_s0", "users_s1", etc.
    let is_physical_shard = solidb_types::shard::physical_shard_name(&coll_name);
    let is_migration = headers.contains_key("X-Migration");

    if is_physical_shard && !is_migration {
        if let Some(ref coordinator) = state.shard_coordinator {
            coordinator.check_primary(&db_name, &coll_name)?;
        }
    }

    let (insert_count, stored_ops) = if is_physical_shard {
        // Convert documents to (key, doc) pairs for upsert
        let keyed_docs: Vec<(String, Value)> = documents
            .iter()
            .map(|doc| {
                let key = doc
                    .get("_key")
                    .and_then(|k| k.as_str())
                    .unwrap_or("")
                    .to_string();
                (key, doc.clone())
            })
            .filter(|(key, _)| !key.is_empty())
            .collect();
        let keys: Vec<String> = keyed_docs.iter().map(|(k, _)| k.clone()).collect();
        let count = collection.upsert_batch_primary(keyed_docs)?;
        let ops: Vec<(String, Option<Value>)> = keys
            .iter()
            .map(|k| match collection.get(k) {
                Ok(d) => Ok((k.clone(), Some(d.to_value()))),
                // Concurrent DELETE removed the key between upsert and read-back;
                // replicate the absence instead of failing the rest of the batch.
                Err(DbError::DocumentNotFound(_)) => Ok((k.clone(), None)),
                Err(e) => Err(e),
            })
            .collect::<Result<Vec<_>, _>>()?;
        (count, ops)
    } else {
        (
            collection.insert_batch(documents.clone())?.len(),
            Vec::new(),
        )
    };

    // Invalidate query cache for this collection
    query_cache::get_query_cache().invalidate_collection(&coll_name);

    // NOTE: Do NOT log to replication log for sharded data!
    // This endpoint is for internal shard operations (X-Shard-Direct).
    // Each node only stores its assigned shards - data is partitioned across the cluster.

    // Forward stored docs (with primary `_rev`/timestamps) to all holders
    // (including syncing copies) via `replicate_if_primary`. Skip only for migrations.
    if is_migration {
        tracing::debug!(
            "BATCH: Skipping replica forwarding - migration operation for {}/{}",
            db_name,
            coll_name
        );
    } else if is_physical_shard {
        if let Some(ref coordinator) = state.shard_coordinator {
            coordinator
                .replicate_if_primary(&db_name, &coll_name, stored_ops)
                .await?;
        }
    }

    Ok(Json(serde_json::json!({
        "inserted": insert_count,
        "success": true
    })))
}

/// `POST /_api/database/{db}/document/{shard}/_replicate`, between nodes
/// only: a shard's primary hands its replicas the writes it just made
/// (card #1091). `[{"key", "doc"}]`, `doc` null for a delete. Stored as
/// they are (`upsert_replicated` keeps the primary's `_rev`), without a
/// log entry or a foreign-key check, like any replicated write.
pub async fn replicate_documents(
    State(state): State<AppState>,
    claims: Option<axum::Extension<crate::server::auth::Claims>>,
    Path((db_name, coll_name)): Path<(String, String)>,
    headers: HeaderMap,
    Json(ops): Json<Vec<Value>>,
) -> Result<Json<Value>, DbError> {
    if !headers.contains_key("X-Shard-Direct") {
        return Err(DbError::BadRequest(
            "Replicate endpoint requires X-Shard-Direct header".to_string(),
        ));
    }
    require_cluster_internal(claims.as_deref(), "_replicate")?;
    if !is_physical_shard_collection(&coll_name) {
        return Err(DbError::BadRequest(format!(
            "'{coll_name}' is not a shard's collection"
        )));
    }
    if let Some(ref coordinator) = state.shard_coordinator {
        let version = headers
            .get("X-Shard-Table-Version")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        coordinator.accept_replication(&db_name, &coll_name, version)?;
    }
    let database = state.storage.get_database(&db_name)?;
    let collection = match database.get_collection(&coll_name) {
        Ok(c) => c,
        // The replica's copy is created with the shard; one that is not
        // there yet is made now rather than lose the write.
        Err(DbError::CollectionNotFound(_)) => {
            database.create_collection(coll_name.clone(), None)?;
            database.get_collection(&coll_name)?
        }
        Err(e) => return Err(e),
    };
    let applied = tokio::task::spawn_blocking(move || {
        crate::storage::foreign_keys::unchecked(|| -> Result<usize, DbError> {
            let mut applied = 0;
            for op in ops {
                let Some(key) = op.get("key").and_then(Value::as_str) else {
                    continue;
                };
                match op.get("doc") {
                    Some(doc) if !doc.is_null() => {
                        collection.upsert_replicated(vec![(key.to_string(), doc.clone())])?;
                    }
                    _ => match collection.delete(key) {
                        Ok(()) | Err(DbError::DocumentNotFound(_)) => {}
                        Err(e) => return Err(e),
                    },
                }
                applied += 1;
            }
            Ok(applied)
        })
    })
    .await
    .map_err(|e| DbError::InternalError(format!("replicate task failed: {e}")))??;
    query_cache::get_query_cache().invalidate_collection(&coll_name);
    Ok(Json(serde_json::json!({"applied": applied})))
}

/// Replica insert endpoint - stores documents without further forwarding
/// This is called by primary nodes to replicate data to their replicas
pub async fn insert_documents_replica(
    State(state): State<AppState>,
    claims: Option<axum::Extension<crate::server::auth::Claims>>,
    Path((db_name, coll_name)): Path<(String, String)>,
    headers: HeaderMap,
    Json(documents): Json<Vec<Value>>,
) -> Result<Json<Value>, DbError> {
    // Require X-Shard-Direct header
    if !headers.contains_key("X-Shard-Direct") {
        return Err(DbError::BadRequest(
            "Replica endpoint requires X-Shard-Direct header".to_string(),
        ));
    }
    // Audit C1: this upserts by name into any collection, protected ones
    // included, so only a peer that proved the cluster secret may call it.
    require_cluster_internal(claims.as_deref(), "_replica")?;

    let database = state.storage.get_database(&db_name)?;
    // A verified peer replicating its own data is the server acting on its
    // own behalf, so the write tiers do not apply — but the lookup still goes
    // through the write gate rather than bypassing it.
    let collection =
        database.get_collection_for_write(&coll_name, crate::storage::WriteActor::Server)?;

    // Use upsert to prevent duplicates (replicas may already have some data)
    // Convert documents to (key, doc) pairs for upsert
    let keyed_docs: Vec<(String, Value)> = documents
        .iter()
        .map(|doc| {
            let key = doc
                .get("_key")
                .and_then(|k| k.as_str())
                .unwrap_or("")
                .to_string();
            (key, doc.clone())
        })
        .filter(|(key, _)| !key.is_empty())
        .collect();

    let insert_count = collection.upsert_replicated(keyed_docs)?;

    // Invalidate query cache for this collection
    query_cache::get_query_cache().invalidate_collection(&coll_name);

    tracing::debug!(
        "REPLICA: Stored {} docs for {}/{}",
        insert_count,
        db_name,
        coll_name
    );

    Ok(Json(serde_json::json!({
        "inserted": insert_count,
        "success": true
    })))
}

/// Verify that documents exist in a collection
/// Used by migration to confirm documents arrived before deleting from source
/// POST /_api/database/{db}/document/{coll}/_verify
/// Body: { "keys": ["key1", "key2", ...] }
/// Returns: { "found": ["key1"], "missing": ["key2"], "total_checked": 2 }
pub async fn verify_documents_exist(
    State(state): State<AppState>,
    claims: Option<axum::Extension<crate::server::auth::Claims>>,
    Path((db_name, coll_name)): Path<(String, String)>,
    Json(request): Json<serde_json::Value>,
) -> Result<Json<Value>, DbError> {
    // Audit C1: a key-existence oracle on any collection (`_admins`
    // included) for anyone with Read; only migration between peers uses it.
    require_cluster_internal(claims.as_deref(), "_verify")?;

    let keys = request
        .get("keys")
        .and_then(|k| k.as_array())
        .ok_or_else(|| DbError::BadRequest("Missing 'keys' array in request body".to_string()))?;

    let database = state.storage.get_database(&db_name)?;
    let collection = database.get_collection(&coll_name)?;

    let mut found: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();

    for key_value in keys {
        if let Some(key) = key_value.as_str() {
            match collection.get(key) {
                Ok(_) => found.push(key.to_string()),
                Err(_) => missing.push(key.to_string()),
            }
        }
    }

    let total_checked = found.len() + missing.len();
    tracing::debug!(
        "VERIFY: Checked {} docs in {}/{}: {} found, {} missing",
        total_checked,
        db_name,
        coll_name,
        found.len(),
        missing.len()
    );

    Ok(Json(serde_json::json!({
        "found": found,
        "missing": missing,
        "total_checked": total_checked
    })))
}

pub async fn copy_shard_data(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<CopyShardRequest>,
) -> Result<Json<Value>, DbError> {
    // This endpoint is only ever called node-to-node (shard rebalancing in
    // `sharding::coordinator` and `sharding::healing`, both of which already
    // send the secret). It forwards `X-Cluster-Secret` to `source_address`,
    // and that secret grants admin on every route via `auth_middleware`'s
    // `X-Shard-Direct` bypass — so without these two checks any principal
    // with Write on any database could point it at a listener they control
    // and read the secret straight out of the outgoing request.
    let secret = state.require_cluster_secret(&headers)?;
    state.require_known_peer(&request.source_address)?;

    tracing::info!(
        "COPY_SHARD: Copying {}/{} from {}",
        db_name,
        coll_name,
        request.source_address
    );

    // Step 1: Check Source Count using Metadata API
    let client = get_http_client();

    // Get doc count first to avoid massive transfer if already in sync
    // `…/count`: the bare collection path has no GET (only DELETE), so the
    // check never ran and every copy was a full one.
    let meta_url = format!(
        "{}://{}/_api/database/{}/collection/{}/count",
        crate::cluster::http::cluster_scheme(),
        request.source_address,
        db_name,
        coll_name
    );
    let meta_res = client
        .get(&meta_url)
        .header("X-Cluster-Secret", &secret)
        .header("X-Shard-Direct", "true")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await;

    let mut source_count = 0;
    let mut check_count = false;

    if let Ok(res) = meta_res {
        if res.status().is_success() {
            if let Ok(json) = res.json::<serde_json::Value>().await {
                if let Some(c) = json.get("count").and_then(|v| v.as_u64()) {
                    source_count = c as usize;
                    check_count = true;
                }
            }
        }
    }

    // Ensure collection exists locally
    let database = state.storage.get_database(&db_name)?;
    let collection = match database.get_collection(&coll_name) {
        Ok(c) => c,
        Err(_) => {
            database.create_collection(coll_name.clone(), None)?;
            database.get_collection(&coll_name)?
        }
    };

    // Skip if in sync (count matches)
    if check_count {
        let local_count = collection.count();
        if local_count == source_count {
            // Already in sync
            tracing::info!(
                "COPY_SHARD: Skipping sync for {}/{} (Count match: {})",
                db_name,
                coll_name,
                local_count
            );
            return Ok(Json(serde_json::json!({
                "copied": 0,
                "success": true,
                "skipped": true
            })));
        }
        tracing::info!(
            "COPY_SHARD: Count mismatch for {}/{} (Local: {}, Source: {}). Truncating before sync.",
            db_name,
            coll_name,
            local_count,
            source_count
        );
        let _ = collection.truncate();
    }

    // Query all documents from source shard
    let url = format!(
        "{}://{}/_api/database/{}/cursor",
        crate::cluster::http::cluster_scheme(),
        request.source_address,
        db_name
    );
    let query = format!("FOR doc IN {} RETURN doc", coll_name);
    // Reuse secret from above or fetch again
    // let secret = state.cluster_secret();
    // We already have 'secret' and 'client' in scope from earlier meta check block

    let res = client
        .post(&url)
        .header("X-Cluster-Secret", &secret)
        // Without it the source treats the call as a user one: 401.
        .header("X-Shard-Direct", "true")
        .json(&serde_json::json!({ "query": query }))
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await
        .map_err(|e| DbError::InternalError(format!("Request failed: {}", e)))?;

    if !res.status().is_success() {
        let status = res.status();
        let body_text = res
            .text()
            .await
            .unwrap_or_else(|_| "Could not read error body".to_string());
        tracing::error!(
            "COPY_SHARD: Source query failed. Status: {}, Body: {}",
            status,
            body_text
        );
        return Err(DbError::InternalError(format!(
            "Source query failed: {}. Body: {}",
            status, body_text
        )));
    }

    let mut body: serde_json::Value = res
        .json()
        .await
        .map_err(|e| DbError::InternalError(format!("Parse failed: {}", e)))?;

    let mut count = 0usize;
    loop {
        let docs = body
            .get("result")
            .and_then(|r| r.as_array())
            .ok_or_else(|| DbError::InternalError("No result array".to_string()))?;

        // Use upsert to prevent duplicates (shard may already have some data)
        let keyed_docs: Vec<(String, serde_json::Value)> = docs
            .iter()
            .map(|doc| {
                let key = doc
                    .get("_key")
                    .and_then(|k| k.as_str())
                    .unwrap_or("")
                    .to_string();
                (key, doc.clone())
            })
            .filter(|(key, _)| !key.is_empty())
            .collect();
        count += keyed_docs.len();
        if !keyed_docs.is_empty() {
            collection.upsert_replicated(keyed_docs)?;
        }

        let has_more = body
            .get("has_more")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let cursor_id = body.get("id").and_then(|v| v.as_str()).map(String::from);
        if !has_more {
            break;
        }
        let Some(cursor_id) = cursor_id else {
            return Err(DbError::InternalError(
                "COPY_SHARD: source indicated has_more without a cursor id".to_string(),
            ));
        };
        let next_url = crate::cluster::http::peer_url(
            &request.source_address,
            &format!("/_api/cursor/{cursor_id}"),
        );
        let next_res = client
            .put(&next_url)
            .header("X-Cluster-Secret", &secret)
            .header("X-Shard-Direct", "true")
            .timeout(std::time::Duration::from_secs(120))
            .send()
            .await
            .map_err(|e| DbError::InternalError(format!("Next batch request failed: {}", e)))?;
        if !next_res.status().is_success() {
            let status = next_res.status();
            let body_text = next_res
                .text()
                .await
                .unwrap_or_else(|_| "Could not read error body".to_string());
            return Err(DbError::InternalError(format!(
                "COPY_SHARD: next batch failed: {}. Body: {}",
                status, body_text
            )));
        }
        body = next_res
            .json()
            .await
            .map_err(|e| DbError::InternalError(format!("Next batch parse failed: {}", e)))?;
    }

    tracing::info!(
        "COPY_SHARD: Copied {} docs to {}/{}",
        count,
        db_name,
        coll_name
    );

    Ok(Json(serde_json::json!({
        "copied": count,
        "success": true
    })))
}

pub async fn get_document(
    State(state): State<AppState>,
    Path((db_name, coll_name, key)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<ApiResponse<Value>, DbError> {
    if let Some(id) = get_transaction_id(&headers)? {
        let Json(doc) = crate::server::transaction_handlers::get_document_tx(
            State(state),
            Path((db_name, id.to_string(), coll_name, key)),
        )
        .await?;
        return Ok(ApiResponse::new(doc, &headers));
    }
    let database = state.storage.get_database(&db_name)?;
    let collection = database.get_collection(&coll_name)?;

    // Check for sharding
    if let Some(shard_config) = collection.get_shard_config() {
        if shard_config.num_shards > 0 {
            if let Some(ref coordinator) = state.shard_coordinator {
                let doc = coordinator.get(&db_name, &coll_name, &key).await?;

                let mut doc_value = doc;
                let replicas = coordinator.document_replicas(
                    &db_name,
                    &coll_name,
                    &key,
                    &doc_value,
                    &shard_config,
                );
                if let Value::Object(ref mut map) = doc_value {
                    map.insert("_replicas".to_string(), serde_json::json!(replicas));
                }

                return Ok(ApiResponse::new(doc_value, &headers));
            }
        }
    }

    let doc = collection.get(&key)?;
    Ok(ApiResponse::new(doc.to_value(), &headers))
}

/// Update replies say whether the write was a wholesale replace, so a node
/// forwarding a sharded REPLACE can tell a peer that applied it from an older
/// one that ignored `replace=true` and merged instead.
fn update_reply(
    document: Value,
    replaced: bool,
) -> ([(&'static str, &'static str); 1], Json<Value>) {
    (
        [("x-replace-applied", if replaced { "true" } else { "false" })],
        Json(document),
    )
}

pub async fn update_document(
    State(state): State<AppState>,
    claims: Option<axum::Extension<crate::server::auth::Claims>>,
    Path((db_name, coll_name, key)): Path<(String, String, String)>,
    headers: HeaderMap,
    Query(params): Query<std::collections::HashMap<String, String>>,
    Json(mut data): Json<Value>,
) -> Result<([(&'static str, &'static str); 1], Json<Value>), DbError> {
    let database = state.storage.get_database(&db_name)?;
    let actor = write_actor_for_collection(&state, claims.as_deref(), &db_name, &coll_name).await;
    let collection = database.get_collection_for_write(&coll_name, actor)?;

    // Check for upsert query param
    let upsert = params.get("upsert").map(|v| v == "true").unwrap_or(false);
    // `replace=true` swaps the whole document instead of merging into it
    // (used to forward a sharded REPLACE to the node that owns the shard).
    let replace = params.get("replace").map(|v| v == "true").unwrap_or(false);

    // Conditional update via If-Match (optimistic CAS on _rev).
    let if_match = headers
        .get(axum::http::header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim_matches('"').to_string());

    // Check for transaction context
    if let Some(tx_id) = get_transaction_id(&headers)? {
        // A staged operation merges; asking for a replace and getting a merge
        // would keep the fields the caller meant to drop.
        if replace {
            return Err(DbError::BadRequest(
                "replace=true is not supported inside a transaction".to_string(),
            ));
        }
        let tx_manager = state.storage.transaction_manager()?;
        let tx_arc = tx_manager.get(tx_id)?;
        let mut tx = tx_arc
            .write()
            .map_err(|_| DbError::InternalError("Transaction lock poisoned".into()))?;
        let wal = tx_manager.wal().clone();
        let lock_manager = tx_manager.lock_manager().clone();

        let doc = collection.update_tx(&mut tx, &wal, &lock_manager, &key, data)?;
        return Ok(update_reply(doc, false));
    }

    // Check for sharding
    // If sharded and we have a coordinator, use it
    if let Some(shard_config) = collection.get_shard_config() {
        if shard_config.num_shards > 0 {
            if let Some(ref coordinator) = state.shard_coordinator {
                // Check for direct shard access
                if !is_verified_shard_direct(&headers, claims.as_deref()) {
                    if replace {
                        // A replace has no compare-and-swap through the
                        // coordinator: an If-Match would be dropped and a
                        // concurrent write overwritten.
                        if if_match.is_some() {
                            return Err(DbError::BadRequest(
                                "If-Match is not supported for a replace on a sharded collection"
                                    .to_string(),
                            ));
                        }
                        let doc = coordinator
                            .replace(&db_name, &coll_name, &shard_config, &key, data)
                            .await?;
                        return Ok(update_reply(doc, true));
                    }
                    // The shard that holds the document compares the
                    // revision under the key's lock.
                    let doc = coordinator
                        .update_guarded(
                            &db_name,
                            &coll_name,
                            &shard_config,
                            &key,
                            data,
                            if_match.as_deref(),
                        )
                        .await?
                        .ok_or_else(|| {
                            DbError::ConflictError(format!(
                                "Document '{}' has been modified. Expected revision '{}'",
                                key,
                                if_match.as_deref().unwrap_or_default()
                            ))
                        })?;
                    return Ok(update_reply(doc, false));
                }
            }
        }
    }

    if state.storage.is_physical_shard(&db_name, &coll_name) {
        if let Some(ref coordinator) = state.shard_coordinator {
            coordinator.check_primary(&db_name, &coll_name)?;
        }
    }
    // Try update, or insert if upsert=true and document not found
    // Whether the write was an insert: triggers learn it from storage now
    // (card #1215).
    let unlogged = watch_log(&state, &collection, &db_name, &coll_name);
    let (doc, _upserted) = if replace {
        (
            collection.replace_existing(&key, if_match.as_deref(), data.clone())?,
            false,
        )
    } else {
        match if_match {
            Some(rev) => (collection.update_with_rev(&key, &rev, data.clone())?, false),
            None => match collection.update(&key, data.clone()) {
                Ok(doc) => (doc, false),
                Err(DbError::DocumentNotFound(_)) if upsert => {
                    // Ensure _key is set for insert
                    if let Value::Object(ref mut obj) = data {
                        obj.insert("_key".to_string(), Value::String(key.clone()));
                    }
                    (collection.insert(data)?, true)
                }
                Err(e) => return Err(e),
            },
        }
    };
    drop(unlogged);

    if state.storage.is_physical_shard(&db_name, &coll_name) {
        if let Some(ref coordinator) = state.shard_coordinator {
            coordinator
                .replicate_if_primary(
                    &db_name,
                    &coll_name,
                    vec![(doc.key.clone(), Some(doc.to_value()))],
                )
                .await?;
        }
    }

    // Record to replication log ONLY for non-sharded collections
    // Physical shard collections are partitioned across the cluster - do NOT replicate them
    // to all nodes (that would defeat the purpose of sharding for horizontal scaling)
    let is_shard = state.storage.is_physical_shard(&db_name, &coll_name);
    let is_sharded_logical = collection.get_shard_config().is_some();
    if !is_shard && !is_sharded_logical {
        if let Some(ref log) = state.replication_log {
            let entry = LogEntry {
                sequence: 0,
                node_id: "".to_string(),
                database: db_name.clone(),
                collection: coll_name.clone(),
                operation: Operation::Update,
                key: doc.key.clone(),
                data: serde_json::to_vec(&doc.to_value()).ok(),
                timestamp: chrono::Utc::now().timestamp_millis() as u64,
                origin_sequence: None,
            };
            let position = log.append(entry);
            if let Some(ref mgr) = state.cluster_manager {
                if mgr.cluster_size() > 1 {
                    let secret = state.cluster_secret();
                    if !mgr
                        .await_majority(
                            position,
                            &secret,
                            crate::server::writer_election::AWAIT_MAJORITY,
                        )
                        .await
                    {
                        return Err(DbError::Timeout(
                            "the document update is stored locally, but no majority of the cluster had it yet; read before retrying".to_string(),
                        ));
                    }
                }
            }
        }
    }

    // Invalidate query cache for this collection
    query_cache::get_query_cache().invalidate_collection(&coll_name);

    Ok(update_reply(doc.to_value(), replace))
}

pub async fn delete_document(
    State(state): State<AppState>,
    claims: Option<axum::Extension<crate::server::auth::Claims>>,
    Path((db_name, coll_name, key)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, DbError> {
    // Protect system collections from direct document deletion
    if is_protected_collection(&db_name, &coll_name) {
        return Err(DbError::BadRequest(format!(
            "Cannot delete documents from protected collection: {}",
            coll_name
        )));
    }

    let database = state.storage.get_database(&db_name)?;
    let actor = write_actor_for_collection(&state, claims.as_deref(), &db_name, &coll_name).await;
    let collection = database.get_collection_for_write(&coll_name, actor)?;

    // Check for transaction context
    if let Some(tx_id) = get_transaction_id(&headers)? {
        let tx_manager = state.storage.transaction_manager()?;
        let tx_arc = tx_manager.get(tx_id)?;
        let mut tx = tx_arc
            .write()
            .map_err(|_| DbError::InternalError("Transaction lock poisoned".into()))?;
        let wal = tx_manager.wal().clone();
        let lock_manager = tx_manager.lock_manager().clone();

        collection.delete_tx(&mut tx, &wal, &lock_manager, &key)?;
        return Ok(StatusCode::NO_CONTENT);
    }

    // Check for sharding
    if let Some(shard_config) = collection.get_shard_config() {
        if shard_config.num_shards > 0 {
            if let Some(ref coordinator) = state.shard_coordinator {
                if !is_verified_shard_direct(&headers, claims.as_deref()) {
                    coordinator
                        .delete(&db_name, &coll_name, &shard_config, &key)
                        .await?;
                    return Ok(StatusCode::NO_CONTENT);
                }
            }
        }
    }

    if state.storage.is_physical_shard(&db_name, &coll_name) {
        if let Some(ref coordinator) = state.shard_coordinator {
            coordinator.check_primary(&db_name, &coll_name)?;
        }
    }
    {
        let _unlogged = watch_log(&state, &collection, &db_name, &coll_name);
        collection.delete(&key)?;
    }
    if state.storage.is_physical_shard(&db_name, &coll_name) {
        if let Some(ref coordinator) = state.shard_coordinator {
            coordinator
                .replicate_if_primary(&db_name, &coll_name, vec![(key.clone(), None)])
                .await?;
        }
    }

    // Invalidate query cache for this collection
    query_cache::get_query_cache().invalidate_collection(&coll_name);

    // No compaction here: `delete` has already removed the blob's chunks, and
    // compacting flushed the memtable every collection shares, inside the
    // request (70 ms after any write on tmpfs, ~800 ms seen in an app). The
    // space comes back with background compaction, or at once with
    // `PUT …/collection/{name}/compact`.

    // Record to replication log ONLY for non-sharded collections
    // Physical shard collections are partitioned across the cluster - do NOT replicate them
    // to all nodes (that would defeat the purpose of sharding for horizontal scaling)
    let is_shard = state.storage.is_physical_shard(&db_name, &coll_name);
    let is_sharded_logical = collection.get_shard_config().is_some();
    if !is_shard && !is_sharded_logical {
        if let Some(ref log) = state.replication_log {
            let entry = LogEntry {
                sequence: 0,
                node_id: state
                    .cluster_manager
                    .as_ref()
                    .map(|m| m.local_node_id())
                    .unwrap_or_else(|| "".to_string()),
                database: db_name.clone(),
                collection: coll_name.clone(),
                operation: Operation::Delete,
                key: key.clone(),
                data: None,
                timestamp: chrono::Utc::now().timestamp_millis() as u64,
                origin_sequence: None,
            };
            let position = log.append(entry);
            if let Some(ref mgr) = state.cluster_manager {
                if mgr.cluster_size() > 1 {
                    let secret = state.cluster_secret();
                    if !mgr
                        .await_majority(
                            position,
                            &secret,
                            crate::server::writer_election::AWAIT_MAJORITY,
                        )
                        .await
                    {
                        return Err(DbError::Timeout(
                            "the document delete is stored locally, but no majority of the cluster had it yet; read before retrying".to_string(),
                        ));
                    }
                }
            }
        }
    }

    Ok(StatusCode::NO_CONTENT)
}
