// ==================== Transaction Handlers ====================

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::handlers::AppState;
use crate::error::DbError;
use crate::storage::query_cache;
use crate::transaction::{IsolationLevel, TransactionId};

fn isolation_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeginTransactionRequest {
    #[serde(
        rename = "isolationLevel",
        alias = "isolation_level",
        alias = "isolation",
        default,
        deserialize_with = "isolation_string"
    )]
    pub isolation_level: Option<String>,
    /// The database of the URL again, as Soli up to 3.5.0 sends it.
    #[serde(default)]
    pub database: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct BeginTransactionResponse {
    pub id: String,
    #[serde(rename = "isolationLevel")]
    pub isolation_level: String,
    pub status: String,
    /// The node the transaction lives on, in a cluster: every request of
    /// the transaction goes to it (card #1077).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
}

pub async fn begin_transaction(
    State(state): State<AppState>,
    Path(db_name): Path<String>,
    Json(req): Json<BeginTransactionRequest>,
) -> Result<Json<BeginTransactionResponse>, DbError> {
    if let Some(named) = req.database.as_deref().filter(|named| *named != db_name) {
        return Err(DbError::InvalidDocument(format!(
            "The body names database '{named}', the URL '{db_name}'"
        )));
    }

    // Ensure database exists
    let _ = state.storage.get_database(&db_name)?;

    // Initialize transaction manager if needed
    let tx_manager = state.storage.transaction_manager()?;

    // Parse isolation level
    let isolation_level = match req.isolation_level.as_deref() {
        Some("read_uncommitted") => IsolationLevel::ReadUncommitted,
        Some("read_committed") | None => IsolationLevel::ReadCommitted,
        Some("repeatable_read") => IsolationLevel::RepeatableRead,
        Some("serializable") => IsolationLevel::Serializable,
        Some(level) => {
            return Err(DbError::InvalidDocument(format!(
                "Unknown isolation level: {}",
                level
            )))
        }
    };

    // Begin transaction
    let tx_id = tx_manager.begin(isolation_level)?;

    Ok(Json(BeginTransactionResponse {
        id: tx_id.to_string(),
        isolation_level: format!("{:?}", isolation_level),
        status: "active".to_string(),
        node: state
            .cluster_manager
            .as_ref()
            .map(|manager| manager.local_node_id()),
    }))
}

#[derive(Debug, Serialize)]
pub struct CommitTransactionResponse {
    pub id: String,
    pub status: String,
}

/// A negative HTTP response alone cannot say whether the write landed.
/// Only a failure known to precede the local commit is a refusal.
pub(super) fn commit_failure(
    id: &str,
    error: DbError,
    local: Option<bool>,
) -> (StatusCode, Json<Value>) {
    let kind = format!("{error:?}")
        .split(['(', ' '])
        .next()
        .unwrap_or("Error")
        .to_owned();
    let message = error.to_string();
    let status = error.into_response().status();
    let outcome = if local == Some(false) {
        "rejected"
    } else {
        "unknown"
    };
    (
        status,
        Json(
            serde_json::json!({"id":id,"error":message,"type":kind,"code":status.as_u16(),"commitOutcome":outcome,"localCommitted":local}),
        ),
    )
}

pub(crate) fn commit_rejected(error: &DbError) -> bool {
    matches!(
        error,
        DbError::TransactionConflict(_)
            | DbError::ConflictError(_)
            | DbError::SchemaValidationError(_)
            | DbError::TransactionTimeout(_)
    )
}

pub async fn commit_transaction(
    State(state): State<AppState>,
    Path((_db_name, tx_id_str)): Path<(String, String)>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    // Parse transaction ID
    let tx_id_value: u64 = tx_id_str
        .strip_prefix("tx:")
        .unwrap_or(&tx_id_str)
        .parse()
        .map_err(|_| {
            commit_failure(
                &tx_id_str,
                DbError::InvalidDocument("Invalid transaction ID".into()),
                Some(false),
            )
        })?;
    let tx_id = TransactionId::from_u64(tx_id_value);

    // Commit transaction. It re-reads every touched document and ends in a
    // local storage write, so keep it off the async workers.
    // In a cluster only the writer commits, and only while its lease holds
    // (card #1081): checked here, as late as the commit allows.
    let term = crate::server::writer_election::writer_term(state.cluster_manager.as_ref())
        .map_err(|e| commit_failure(&tx_id_str, e, Some(false)))?;
    let storage = state.storage.clone();
    tokio::task::spawn_blocking(move || storage.commit_transaction_under(tx_id, term))
        .await
        .map_err(|e| {
            commit_failure(
                &tx_id_str,
                DbError::InternalError(format!("Commit task failed: {e}")),
                None,
            )
        })?
        .map_err(|e| {
            let local = commit_rejected(&e).then_some(false);
            commit_failure(&tx_id_str, e, local)
        })?;

    // Invalidate query cache since committed data is now visible
    query_cache::get_query_cache().invalidate_all();

    // Where this node's log stands, the commit in it: a node that passed
    // the commit on waits until it has applied that much (card #1074).
    let sequence = state
        .replication_log
        .as_ref()
        .map(|log| log.own_sequence())
        .unwrap_or(0);
    // Acknowledged once a majority holds it (card #1086).
    let position = state
        .replication_log
        .as_ref()
        .map(|log| log.current_sequence())
        .unwrap_or(0);
    crate::server::writer_election::await_majority(
        state.cluster_manager.as_ref(),
        position,
        &state.cluster_secret(),
        term,
    )
    .await
    .map_err(|e| commit_failure(&tx_id_str, e, Some(true)))?;
    Ok((
        [(
            crate::server::tx_forward::LOG_SEQUENCE_HEADER,
            sequence.to_string(),
        )],
        Json(
            serde_json::json!({"id":tx_id.to_string(),"status":"committed","commitOutcome":"confirmed","localCommitted":true}),
        ),
    ))
}

pub async fn rollback_transaction(
    State(state): State<AppState>,
    Path((_db_name, tx_id_str)): Path<(String, String)>,
) -> Result<Json<CommitTransactionResponse>, DbError> {
    // Parse transaction ID
    let tx_id_value: u64 = tx_id_str
        .strip_prefix("tx:")
        .unwrap_or(&tx_id_str)
        .parse()
        .map_err(|_| DbError::InvalidDocument("Invalid transaction ID".to_string()))?;
    let tx_id = TransactionId::from_u64(tx_id_value);

    // Rollback transaction
    state.storage.rollback_transaction(tx_id)?;

    Ok(Json(CommitTransactionResponse {
        id: tx_id.to_string(),
        status: "aborted".to_string(),
    }))
}

// Transaction document operations

/// Resolve a collection for a transactional document operation.
///
/// SEC-179: these handlers used to discard the `{db}` path segment and pass the
/// bare collection name to `StorageEngine::get_collection`, which resolves a
/// column family by literal name and then falls back to `_system:{name}`. A
/// principal scoped to one database could therefore write into `_system`
/// collections — authorization had already run against the `{db}` it ignored —
/// while ordinary collections were unreachable, because `{db}:{collection}` was
/// never tried.
///
/// Going through `Database` applies the `{db}:` prefix and the
/// credential-collection guard, exactly as every non-transactional handler does.
///
/// SEC-180: that guard is only the *first* of the three tiers in
/// `storage::protected`. `get_collection` rejects the five credential
/// collections and nothing else, so `_scripts`, `_services`, `_triggers`,
/// `_views`, `_graphs`, `_config`, `_rag_pipelines` and `_jobs` stayed writable
/// by name through here — and `_scripts` is how Lua gets installed for the
/// service router to execute. Write paths resolve through
/// `get_collection_for_write`, which runs `check_write_access` for all three
/// tiers against the caller.
///
/// The actor is always the *caller*, never `WriteActor::Server`: the collection
/// name arrived over the wire.
fn collection_for_write_in_database(
    state: &AppState,
    db_name: &str,
    coll_name: &str,
    actor: crate::storage::WriteActor,
) -> Result<crate::storage::Collection, DbError> {
    state
        .storage
        .get_database(db_name)?
        .get_collection_for_write(coll_name, actor)
}

pub async fn insert_document_tx(
    State(state): State<AppState>,
    claims: Option<axum::Extension<crate::server::auth::Claims>>,
    Path((db_name, tx_id_str, coll_name)): Path<(String, String, String)>,
    Json(data): Json<Value>,
) -> Result<Json<Value>, DbError> {
    // Parse transaction ID
    let tx_id_value: u64 = tx_id_str
        .strip_prefix("tx:")
        .unwrap_or(&tx_id_str)
        .parse()
        .map_err(|_| DbError::InvalidDocument("Invalid transaction ID".to_string()))?;
    let tx_id = TransactionId::from_u64(tx_id_value);

    // Get transaction manager
    let tx_manager = state.storage.transaction_manager()?;

    // Get transaction
    let tx_arc = tx_manager.get(tx_id)?;
    // Resolve the write identity before taking the transaction lock: the
    // scoped-admin check awaits, and the lock guard is not held across it.
    let actor = crate::server::handlers::query::write_actor_for_collection(
        &state,
        claims.as_deref(),
        &db_name,
        &coll_name,
    )
    .await;
    let mut tx = tx_arc.write().unwrap();

    // Scoped to the database named in the path (SEC-179), and resolved through
    // the write getter so all three protection tiers apply (SEC-180).
    let collection = collection_for_write_in_database(&state, &db_name, &coll_name, actor)?;

    // Perform transactional insert
    let wal = tx_manager.wal().clone();
    let lock_manager = tx_manager.lock_manager().clone();
    let doc = collection.insert_tx(&mut tx, &wal, &lock_manager, data)?;

    Ok(Json(doc.to_value()))
}

/// `GET …/transaction/{tx_id}/document/{collection}/{key}`: the document as
/// the transaction sees it — its own uncommitted insert or update, missing
/// after its own delete, otherwise the committed document.
pub async fn get_document_tx(
    State(state): State<AppState>,
    Path((db_name, tx_id_str, coll_name, key)): Path<(String, String, String, String)>,
) -> Result<Json<Value>, DbError> {
    let tx_id_value: u64 = tx_id_str
        .strip_prefix("tx:")
        .unwrap_or(&tx_id_str)
        .parse()
        .map_err(|_| DbError::InvalidDocument("Invalid transaction ID".to_string()))?;
    let tx_id = TransactionId::from_u64(tx_id_value);
    let tx_manager = state.storage.transaction_manager()?;
    let tx_arc = tx_manager.get(tx_id)?;

    // Scoped to the database named in the path (SEC-179), as a plain read.
    let collection = state
        .storage
        .get_database(&db_name)?
        .get_collection(&coll_name)?;

    // A sharded document is read from the node that holds its shard, as a
    // read outside the transaction: the transaction cannot have written it
    // (card #1072). At the levels that check reads at commit, nothing would
    // check this one, and `get_tx_view` refuses it.
    let tracks_reads = tx_arc.read().unwrap().isolation_level.tracks_reads();
    if !tracks_reads
        && collection
            .get_shard_config()
            .is_some_and(|config| config.num_shards > 0)
    {
        if let Some(coordinator) = state.shard_coordinator.as_ref() {
            return coordinator.get(&db_name, &coll_name, &key).await.map(Json);
        }
    }

    let tx = tx_arc.read().unwrap();
    let lock_manager = tx_manager.lock_manager().clone();
    match collection.get_tx_view(&tx, &lock_manager, &key)? {
        Some(doc) => Ok(Json(doc.to_value())),
        None => Err(DbError::DocumentNotFound(key)),
    }
}

pub async fn update_document_tx(
    State(state): State<AppState>,
    claims: Option<axum::Extension<crate::server::auth::Claims>>,
    Path((db_name, tx_id_str, coll_name, key)): Path<(String, String, String, String)>,
    Json(data): Json<Value>,
) -> Result<Json<Value>, DbError> {
    // Parse transaction ID
    let tx_id_value: u64 = tx_id_str
        .strip_prefix("tx:")
        .unwrap_or(&tx_id_str)
        .parse()
        .map_err(|_| DbError::InvalidDocument("Invalid transaction ID".to_string()))?;
    let tx_id = TransactionId::from_u64(tx_id_value);

    // Get transaction manager
    let tx_manager = state.storage.transaction_manager()?;

    // Get transaction
    let tx_arc = tx_manager.get(tx_id)?;
    // Resolve the write identity before taking the transaction lock: the
    // scoped-admin check awaits, and the lock guard is not held across it.
    let actor = crate::server::handlers::query::write_actor_for_collection(
        &state,
        claims.as_deref(),
        &db_name,
        &coll_name,
    )
    .await;
    let mut tx = tx_arc.write().unwrap();

    // Scoped to the database named in the path (SEC-179), and resolved through
    // the write getter so all three protection tiers apply (SEC-180).
    let collection = collection_for_write_in_database(&state, &db_name, &coll_name, actor)?;

    // Perform transactional update
    let wal = tx_manager.wal().clone();
    let lock_manager = tx_manager.lock_manager().clone();
    let doc = collection.update_tx(&mut tx, &wal, &lock_manager, &key, data)?;

    Ok(Json(doc))
}

pub async fn delete_document_tx(
    State(state): State<AppState>,
    claims: Option<axum::Extension<crate::server::auth::Claims>>,
    Path((db_name, tx_id_str, coll_name, key)): Path<(String, String, String, String)>,
) -> Result<StatusCode, DbError> {
    // Parse transaction ID
    let tx_id_value: u64 = tx_id_str
        .strip_prefix("tx:")
        .unwrap_or(&tx_id_str)
        .parse()
        .map_err(|_| DbError::InvalidDocument("Invalid transaction ID".to_string()))?;
    let tx_id = TransactionId::from_u64(tx_id_value);

    // Get transaction manager
    let tx_manager = state.storage.transaction_manager()?;

    // Get transaction
    let tx_arc = tx_manager.get(tx_id)?;
    // Resolve the write identity before taking the transaction lock: the
    // scoped-admin check awaits, and the lock guard is not held across it.
    let actor = crate::server::handlers::query::write_actor_for_collection(
        &state,
        claims.as_deref(),
        &db_name,
        &coll_name,
    )
    .await;
    let mut tx = tx_arc.write().unwrap();

    // Scoped to the database named in the path (SEC-179), and resolved through
    // the write getter so all three protection tiers apply (SEC-180).
    let collection = collection_for_write_in_database(&state, &db_name, &coll_name, actor)?;

    // Perform transactional delete
    let wal = tx_manager.wal().clone();
    let lock_manager = tx_manager.lock_manager().clone();
    collection.delete_tx(&mut tx, &wal, &lock_manager, &key)?;

    Ok(StatusCode::NO_CONTENT)
}

// Transactional SDBQL execution

#[derive(Debug, Deserialize)]
pub struct ExecuteSdbqlTransactionalRequest {
    pub query: String,
    #[serde(
        default,
        deserialize_with = "crate::server::handlers::query::requested_profile"
    )]
    pub profile: Option<crate::server::handlers::query::QueryProfile>,
    /// `bindVars`, as `/cursor` takes it, or `bind_vars`. Only `bind_vars`
    /// was read: `bindVars` was dropped without a word, and a missing bind
    /// variable evaluates to null, so a filtered UPDATE updated nothing.
    #[serde(default, alias = "bindVars")]
    pub bind_vars: std::collections::HashMap<String, Value>,
}

pub async fn execute_transactional_sdbql(
    State(state): State<AppState>,
    Path((db_name, tx_id_str)): Path<(String, String)>,
    axum::Extension(claims): axum::Extension<crate::server::auth::Claims>,
    Json(req): Json<ExecuteSdbqlTransactionalRequest>,
) -> Result<Json<Value>, DbError> {
    let rows = transaction_query(state, db_name, tx_id_str, claims, req).await?;
    let mut response = rows.acknowledgement.unwrap_or_default();
    response.insert("result".into(), Value::Array(rows.results));
    if let Some(stats) = rows.stats {
        response.insert("stats".into(), serde_json::to_value(stats)?);
    }
    Ok(Json(Value::Object(response)))
}

/// Keep rows and totals typed until the caller chooses the transaction
/// response or the first cursor page. Neither path re-encodes the results.
pub(crate) struct TransactionRows {
    pub results: Vec<Value>,
    pub acknowledgement: Option<serde_json::Map<String, Value>>,
    pub stats: Option<super::handlers::query::QueryCounters>,
}

pub(crate) async fn transaction_query(
    state: AppState,
    db_name: String,
    tx_id_str: String,
    claims: crate::server::auth::Claims,
    req: ExecuteSdbqlTransactionalRequest,
) -> Result<TransactionRows, DbError> {
    use crate::sdbql::{get_prepared_statement_cache, QueryExecutor};
    let prepared = get_prepared_statement_cache().parse_if_needed(&req.query)?;
    let mutates = prepared.mutates();
    let query = prepared.query.clone();

    // The authz middleware only required Read for the /query suffix; upgrade
    // to Write when the transactional query mutates.
    if mutates {
        crate::server::authz_middleware::enforce(
            &claims,
            &state,
            crate::server::authorization::PermissionAction::Write,
            Some(&db_name),
        )
        .await?;
    }

    // Parse transaction ID
    let tx_id_value: u64 = tx_id_str
        .strip_prefix("tx:")
        .unwrap_or(&tx_id_str)
        .parse()
        .map_err(|_| DbError::InvalidDocument("Invalid transaction ID".to_string()))?;
    let tx_id = TransactionId::from_u64(tx_id_value);

    let tx_manager = state.storage.transaction_manager()?;
    let tx_arc = tx_manager.get(tx_id)?;

    // The query runs on the ordinary executor, so every clause it supports
    // (JOIN, COLLECT, graph traversals, windows, SORT/LIMIT, RETURN...) works
    // here too. Its writes are staged on the transaction instead of applied,
    // and land at commit. Collections are resolved through the executor's
    // write getter under the caller's principal, so the database scoping
    // (SEC-179) and the three protection tiers (SEC-180) apply as for /cursor.
    let principal =
        crate::server::handlers::query::principal_for_writes(&state, &claims, &db_name, mutates)
            .await;
    // Only document writes can be staged; anything else would apply at once
    // and survive a rollback.
    if query.has_unstageable_writes() {
        return Err(DbError::OperationNotSupported(
            "streams, materialized views and state-changing functions cannot run \
             inside a transaction; they would apply immediately and survive a rollback"
                .to_string(),
        ));
    }
    let writer = crate::sdbql::executor::TxWriter::new(tx_arc, &tx_manager);
    let storage = state.storage.clone();
    let coordinator = state.shard_coordinator.clone();
    let bind_vars = req.bind_vars;
    // On the blocking pool, as for /cursor: gathering a sharded collection
    // waits on the other nodes.
    let reads = req
        .profile
        .map(|_| std::sync::Arc::new(crate::storage::keyspace::DocumentReads::default()));
    let worker_reads = reads.clone();
    let (outcome, ms) = tokio::task::spawn_blocking(move || {
        let mut executor = QueryExecutor::with_database_and_bind_vars(&storage, db_name, bind_vars)
            .with_principal(principal)
            .with_timeout(std::time::Duration::from_secs(30));
        // A sharded collection is read from its shards, as outside a
        // transaction: without the coordinator it read as this node's empty
        // collection (card #1073). At `repeatable_read` and `serializable`
        // that read is refused (`refuse_untracked_read`), and a write to it
        // is refused at every level (card #1072).
        if let Some(coordinator) = coordinator {
            executor = executor.with_shard_coordinator(coordinator);
        }
        // A query that only reads is attached too: it reads the
        // transaction's own writes by key, and at `repeatable_read` and
        // `serializable` what it reads is recorded for the commit to check.
        let start = worker_reads.as_ref().map(|_| std::time::Instant::now());
        executor
            .with_transaction(writer)
            .with_document_reads(worker_reads)
            .execute_with_stats(&query)
            .map(|out| (out, start.map(|t| t.elapsed().as_secs_f64() * 1000.)))
    })
    .await
    .map_err(|e| DbError::InternalError(format!("Query task failed: {}", e)))??;

    let stats = reads.map(|r| {
        super::handlers::query::QueryCounters::new(r.total(), outcome.results.len(), false, ms)
    });
    let acknowledgement = mutates.then(|| {
        let mut response = serde_json::Map::new();
        let staged = outcome.mutations.total();
        response.insert("mutationCount".into(), Value::from(staged));
        response.insert(
            "message".into(),
            Value::from(format!(
                "{} operation(s) staged in transaction. Commit to apply changes.",
                staged
            )),
        );
        response
    });
    Ok(TransactionRows {
        results: outcome.results,
        acknowledgement,
        stats,
    })
}
