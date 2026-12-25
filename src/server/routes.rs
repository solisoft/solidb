use axum::http::Method;
use axum::http::{header, HeaderValue};
use axum::{
    body::Body,
    extract::DefaultBodyLimit,
    http::Request,
    middleware::Next,
    response::Response,
    routing::{delete, get, post, put},
    Router,
};
use std::sync::Arc;
use std::time::Duration;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowHeaders, CorsLayer};
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;

/// Parse CORS allowed origins from environment variable.
/// Defaults to restrictive (no cross-origin) if not set.
/// Security: Empty string or wildcard in production is discouraged.
fn get_cors_allowed_origins() -> Vec<String> {
    let env_value = std::env::var("SOLIDB_CORS_ALLOWED_ORIGINS").unwrap_or_default();
    if env_value.is_empty() {
        return vec![];
    }
    if env_value == "*" || env_value == "*:*" {
        tracing::warn!(
            "CORS configured with wildcard '*'. This allows ANY origin. \
            Set SOLIDB_CORS_ALLOWED_ORIGINS to specific origins in production."
        );
        return vec!["*".to_string()];
    }
    env_value
        .split(',')
        .filter_map(|origin| {
            let origin = origin.trim();
            if origin.is_empty() || !is_valid_origin(origin) {
                if !origin.is_empty() {
                    tracing::warn!("Invalid CORS origin '{}' - skipping", origin);
                }
                return None;
            }
            Some(origin.to_string())
        })
        .collect()
}

/// An origin must look like `scheme://host[:port]` with no path/query/fragment.
/// `axum::http::Uri::parse` accepts paths and bare strings, which CORS shouldn't.
fn is_valid_origin(s: &str) -> bool {
    let parsed = match url::Url::parse(s) {
        Ok(u) => u,
        Err(_) => return false,
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if parsed.host_str().is_none() {
        return false;
    }
    // Must be exactly an origin: empty path, no query, no fragment.
    if parsed.path() != "/" && !parsed.path().is_empty() {
        return false;
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return false;
    }
    // url::Url stringifies origins with a trailing "/" — accept either form
    // but reject inputs that contained extra structure beyond host[:port].
    let canonical_no_slash = format!(
        "{}://{}{}",
        parsed.scheme(),
        parsed.host_str().unwrap(),
        parsed.port().map(|p| format!(":{}", p)).unwrap_or_default()
    );
    s == canonical_no_slash || s == format!("{}/", canonical_no_slash)
}

/// Middleware to count incoming requests
async fn request_counter_middleware(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    state
        .request_counter
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    next.run(request).await
}

/// Middleware to extract and store trace context from incoming requests
async fn trace_context_middleware(request: Request<Body>, next: Next) -> Response {
    use crate::observability::propagation::{extract_trace_context, TRACEPARENT_HEADER};

    let trace_ctx = extract_trace_context(&request);

    let mut req = request;
    if let Some(ctx) = trace_ctx {
        req.extensions_mut().insert(ctx);
    }

    let span = tracing::info_span!(
        "http_request",
        http.method = %req.method(),
        http.url = %req.uri(),
        traceparent = req.headers().get(TRACEPARENT_HEADER).map(|h| h.to_str().unwrap_or("")).unwrap_or("")
    );
    span.follows_from(tracing::Span::current());

    next.run(req).await
}

use super::handlers::*;
use super::nl_handlers;
use crate::scripting::engine::{LuaPool, ScriptCache, ScriptIndex};
use crate::scripting::ScriptStats;
use crate::server::cursor_store::CursorStore;
use crate::server::upload_session::UploadSessionStore;
use crate::storage::StorageEngine;

/// The log entries of writes stored as one, under the writer's `term`.
fn commit_entries(
    writes: Vec<crate::storage::foreign_keys::Cascaded>,
    term: Option<u64>,
    commit: Option<&crate::storage::group_commit::Commit>,
) -> Vec<crate::sync::log::LogEntry> {
    use crate::sync::log::LogEntry;
    use crate::sync::protocol::Operation;
    let entries = writes
        .into_iter()
        .map(|write| match write.document {
            Some(document) => LogEntry::new_op(
                write.database,
                write.collection,
                Operation::Update,
                write.key,
                serde_json::to_vec(&document).ok(),
            ),
            None => LogEntry::new_op(
                write.database,
                write.collection,
                Operation::Delete,
                write.key,
                None,
            ),
        })
        .collect::<Vec<_>>();
    // Several writes stored as one (a transaction's commit, or what one
    // delete cascaded into) are announced as such: a peer then applies them
    // as one write too (card #1076).
    // On the writer, every commit carries its election term, one write or
    // several: the next writer can then set aside those no majority had
    // (card #1086).
    match entries.first() {
        Some(first) if entries.len() > 1 || term.is_some() => {
            let mut payload = serde_json::json!({"writes": entries.len()});
            if let Some(term) = term {
                payload["term"] = serde_json::json!(term);
            }
            if let Some(commit) = commit {
                payload["commit"] = serde_json::json!(commit.id);
            }
            let marker = LogEntry::new_op(
                first.database.clone(),
                String::new(),
                Operation::TransactionBegin,
                String::new(),
                serde_json::to_vec(&payload).ok(),
            );
            std::iter::once(marker).chain(entries).collect()
        }
        _ => entries,
    }
}

/// Put in the replication log the commits this node stored as the writer
/// and was stopped before logging (`group_commit::unlogged_commits`). They
/// were acknowledged to nobody: the others apply them, or, when another
/// writer was elected since, they are past its fence and taken back.
pub fn log_unlogged_commits(storage: &StorageEngine, log: &crate::sync::log::SyncLog) {
    if !log.is_active() {
        return;
    }
    let unlogged = storage.unlogged_commits();
    if unlogged.is_empty() {
        return;
    }
    // A record outlives its log entry only by the instant it takes to
    // remove it: such a commit is among the last entries.
    let logged: std::collections::HashSet<String> = log
        .tail(20_000)
        .iter()
        .filter_map(|e| crate::sync::protocol::transaction_commit(e.operation, e.data.as_deref()))
        .collect();
    for found in unlogged {
        if !logged.contains(&found.commit.id) && !found.writes.is_empty() {
            tracing::warn!(
                "a commit of term {} was stored and not logged before the last stop: logging its \
                 {} write(s)",
                found.commit.term,
                found.writes.len()
            );
            log.append_batch(commit_entries(
                found.writes,
                Some(found.commit.term),
                Some(&found.commit),
            ));
        }
        storage.forget_unlogged(&found.commit);
    }
}

/// Put in the replication log the documents this node wrote outside a
/// transaction and was stopped before logging (`storage::unlogged`), as they
/// are stored now. A document is logged if the last entry about it since
/// holds its revision, or, when it is gone, deletes it.
pub fn log_unlogged_writes(storage: &StorageEngine, log: &crate::sync::log::SyncLog) {
    use crate::sync::log::LogEntry;
    use crate::sync::protocol::Operation;
    if !log.is_active() {
        return;
    }
    let (writes, records) = storage.unlogged_writes();
    if records.is_empty() {
        return;
    }
    // A record outlives its log entry by seconds. One older than what the
    // log still holds was logged, and its entry pruned.
    let end = log.current_sequence();
    let oldest = log.oldest_sequence().unwrap_or(end + 1);
    // Whether each document's revision is logged: `None` until an entry is
    // about it.
    let mut documents: std::collections::BTreeMap<
        (String, String, String),
        (bool, Option<LogEntry>),
    > = Default::default();
    let mut after = end;
    for write in writes.into_iter().filter(|w| w.after + 1 >= oldest) {
        after = after.min(write.after);
        for key in write.keys {
            let document = (write.database.clone(), write.collection.clone(), key);
            documents.entry(document).or_default().0 |= write.deleted;
        }
    }
    while after < end {
        let run = log.get_entries_after(after, 1_000);
        let Some(last) = run.last() else { break };
        after = last.sequence;
        for mut entry in run {
            let document = (
                std::mem::take(&mut entry.database),
                std::mem::take(&mut entry.collection),
                std::mem::take(&mut entry.key),
            );
            if entry.operation == Operation::TruncateCollection {
                for (_, (_, last)) in documents
                    .iter_mut()
                    .filter(|((db, coll, _), _)| (db, coll) == (&document.0, &document.1))
                {
                    *last = Some(entry.clone());
                }
            } else if let Some((_, last)) = documents.get_mut(&document) {
                *last = Some(entry);
            }
        }
    }
    let mut entries = Vec::new();
    for ((database, collection, key), (deleted, last)) in documents {
        let Ok(stored) = storage.get_collection(&format!("{database}:{collection}")) else {
            continue;
        };
        let (operation, data) = match stored.get(&key) {
            Ok(document) => {
                let logged = last.and_then(|entry| {
                    let data = serde_json::from_slice::<serde_json::Value>(&entry.data?).ok()?;
                    data.get("_rev")?.as_str().map(str::to_string)
                });
                if logged.as_deref() == Some(document.rev.as_str()) {
                    continue;
                }
                let data = serde_json::to_vec(&document.to_value()).ok();
                (Operation::Update, data)
            }
            // Gone without a delete of ours: expired, or truncated.
            Err(crate::error::DbError::DocumentNotFound(_)) if deleted => {
                if last.is_some_and(|entry| entry.data.is_none()) {
                    continue;
                }
                (Operation::Delete, None)
            }
            Err(_) => continue,
        };
        entries.push(LogEntry::new_op(database, collection, operation, key, data));
    }
    if !entries.is_empty() {
        tracing::warn!(
            "{} document(s) written and not logged before the last stop: logging them",
            entries.len()
        );
        while !entries.is_empty() {
            let rest = entries.split_off(entries.len().min(1_000));
            log.append_batch(std::mem::replace(&mut entries, rest));
        }
    }
    storage.forget_unlogged_writes(records);
}

#[allow(clippy::too_many_arguments)]
pub fn create_router(
    storage: StorageEngine,
    cluster_manager: Option<Arc<crate::cluster::manager::ClusterManager>>,
    replication_log: Option<Arc<crate::sync::log::SyncLog>>,
    shard_coordinator: Option<Arc<crate::sharding::ShardCoordinator>>,
    queue_worker: Option<Arc<crate::queue::QueueWorker>>,
    script_stats: Arc<ScriptStats>,
    stream_manager: Option<Arc<crate::stream::StreamManager>>,
    blob_rebalance_worker: Option<Arc<crate::sharding::BlobRebalanceWorker>>,
    _api_port: u16,
) -> Router {
    crate::sync::worker::register_api_key_hooks(
        super::auth::note_replicated_api_key_upsert,
        super::auth::note_replicated_api_key_delete,
    );
    // What a delete cascades into through a foreign key is written by
    // storage, below the handlers that feed the replication log: have it
    // logged as the writes it is, after the delete that caused it.
    // The same observer is told of every write a transaction's commit
    // stored, which no handler logs: they were never replicated. Only
    // while the log keeps entries: a node on its own copies nothing.
    if let Some(log) = replication_log.clone() {
        let listening = log.clone();
        storage.observe_commits_when(move || listening.is_active());
        let writer = cluster_manager.clone();
        storage.observe_cascades(move |writes, commit| {
            // The term the commit was checked under, not the one of now: a
            // writer paused between the two has none left, and its commit,
            // logged without a term, was applied by the others over the next
            // writer's (a ledger line without its accounts, `faults
            // cluster` writer-freeze, 2026-12-17).
            let term = match &commit {
                Some(commit) => Some(commit.term),
                None => writer.as_ref().and_then(|m| m.term_if_writer()),
            };
            let _cascaded = crate::storage::unlogged::Unrelated::begin();
            log.append_batch(commit_entries(writes, term, commit.as_ref()));
            if let (Some(manager), Some(commit)) = (writer.as_ref(), commit) {
                manager.note_late_commit(commit.term);
            }
        });
    }
    // Before this node takes part in an election: a commit it lost its
    // place with has to be in the log to be taken back.
    if let Some(log) = replication_log.as_ref() {
        log_unlogged_commits(&storage, log);
        log_unlogged_writes(&storage, log);
    }

    // On a cluster, a unique value is claimed on the writer node, not only
    // checked here (card #1075). Nodes vouch for each other with the
    // keyfile: without one there is no arbiter.
    if let Some(manager) = cluster_manager.clone() {
        let secret = storage
            .cluster_config()
            .and_then(|c| c.keyfile.clone())
            .unwrap_or_default();
        if !secret.is_empty() {
            crate::server::unique_claims::UniqueClaims::install(
                &storage,
                manager.clone(),
                secret.clone(),
            );
            // Which node is the writer (cards #1079–#1081).
            crate::server::writer_election::spawn(manager, secret);
        }
    }

    // Initialize Auth (create default admin if needed)
    tracing::info!("Initializing authentication...");

    // Auth init needs to know if we are in a cluster to maybe skip default admin creation
    // The previous logic checked cluster_config.peers.
    // New ClusterManager handles joining.
    // For now we pass replication_log to auth init.
    // Security: data_dir is passed to save admin password to a file instead of logging it
    if let Err(e) = crate::server::auth::AuthService::init(
        &storage,
        replication_log.as_deref(),
        storage.data_dir(),
    ) {
        tracing::error!("Failed to initialize authentication: {}", e);
    } else {
        tracing::info!("Authentication initialized successfully");
    }

    // Initialize system collections in _system db
    if let Ok(db) = storage.get_database("_system") {
        // Initialize _scripts collection
        if db.get_collection("_scripts").is_err() {
            tracing::info!("Initializing _scripts collection...");
            if let Err(e) = db.create_collection("_scripts".to_string(), None) {
                tracing::warn!("Failed to create _scripts collection (might exist): {}", e);
            }
        }

        // Initialize _roles collection for RBAC
        let roles_coll_exists = db.system_collection("_roles").is_ok();
        if !roles_coll_exists {
            tracing::info!("Initializing _roles collection...");
            if let Err(e) = db.create_collection("_roles".to_string(), None) {
                tracing::warn!("Failed to create _roles collection (might exist): {}", e);
            }
        }
        // Seed builtin roles if missing
        if let Ok(roles_coll) = db.system_collection("_roles") {
            use crate::server::authorization::Role;
            for role in Role::builtin_roles() {
                // Check if role already exists
                if roles_coll.get(&role.name).is_err() {
                    if let Ok(role_json) = serde_json::to_value(&role) {
                        if let Err(e) = roles_coll.insert(role_json) {
                            tracing::warn!("Failed to insert builtin role {}: {}", role.name, e);
                        } else {
                            tracing::info!("Created builtin role: {}", role.name);
                        }
                    }
                }
            }
        }

        // Initialize _user_roles collection for RBAC
        if db.system_collection("_user_roles").is_err() {
            tracing::info!("Initializing _user_roles collection...");
            if let Err(e) = db.create_collection("_user_roles".to_string(), None) {
                tracing::warn!(
                    "Failed to create _user_roles collection (might exist): {}",
                    e
                );
            }
        }
    }

    // Use the shared shard coordinator passed in from main.rs
    // This ensures all parts of the application share the same shard table cache

    // Initialize permission cache with builtin roles
    let permission_cache = crate::server::permission_cache::PermissionCache::new();
    permission_cache.initialize_builtin_roles();

    // Initialize sync session manager for offline-first client sync
    let sync_session_manager = Arc::new(crate::sync::SyncSessionManager::new());
    // Audit M2: without this, expired sessions were never dropped.
    sync_session_manager.spawn_cleanup_task();

    // Wrap storage in Arc before building the index
    let storage = Arc::new(storage);

    // Triggers fire from every committed write, whatever its path (card
    // #1215), not from the document handlers alone.
    storage.set_change_hook(Arc::new(crate::triggers::TriggerHook::new(
        &storage,
        queue_worker.as_ref().map(|w| w.notifier()),
    )));

    let (lua_pool, script_cache, script_index, service_cache) = match start_lua(&storage) {
        Some(parts) => parts,
        None => {
            tracing::warn!("{}", crate::scripting::lua_disabled_error());
            (
                None,
                Arc::new(ScriptCache::new(0)),
                Arc::new(ScriptIndex::new()),
                Arc::new(crate::server::service_cache::ServiceCache::new(0)),
            )
        }
    };

    let cursor_store = CursorStore::new(Duration::from_secs(300));
    cursor_store.spawn_cleanup_task();

    // Cached results past their TTL are not served; this frees them.
    tokio::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            crate::storage::query_cache::get_query_cache().remove_expired();
        }
    });

    let upload_session_store = UploadSessionStore::new(Duration::from_secs(24 * 60 * 60));
    {
        let storage_clone = storage.clone();
        upload_session_store.spawn_cleanup_task(move |db_name, coll_name, upload_id| {
            tracing::info!(
                "Cleaning up expired upload session {} for {}/{}",
                upload_id,
                db_name,
                coll_name
            );
            if let Ok(db) = storage_clone.get_database(db_name) {
                if let Ok(coll) = db.get_collection(coll_name) {
                    if let Err(e) = coll.delete_upload_chunks(upload_id) {
                        tracing::warn!(
                            "Failed to clean up temp chunks for upload {}: {}",
                            upload_id,
                            e
                        );
                    }
                }
            }
        });
    }

    let state = AppState::new(AppStateInner {
        storage,
        cursor_store,
        cluster_manager,
        replication_log,
        shard_coordinator,
        queue_worker,
        startup_time: std::time::Instant::now(),
        request_counter: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        advisor: Default::default(),
        query_counter: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        write_counter: Arc::new(std::sync::atomic::AtomicU64::new(0)),

        system_monitor: Arc::new(std::sync::Mutex::new(sysinfo::System::new())),
        script_stats,
        stream_manager,
        permission_cache,
        repl_sessions: crate::server::repl_session::ReplSessionStore::new(),
        channel_manager: Arc::new(crate::scripting::ChannelManager::new()),
        sync_session_manager: Some(sync_session_manager),
        lua_pool,
        script_cache,
        script_index,
        service_cache,
        blob_rebalance_worker,
        upload_session_store,
    });

    // The rate limiter is applied after `.with_state(state)` (it must sit
    // outside compression and tracing), by which point `state` is moved.
    let rate_limit_state = state.clone();

    // Protected API routes
    let api_routes = Router::new()
        // Database routes
        .route("/_api/database", post(create_database))
        .route("/_api/databases", get(list_databases))
        .route(
            "/_api/database/{db}/materialized-view/{name}",
            delete(delete_materialized_view),
        )
        .route("/_api/database/{name}", delete(delete_database))
        .route("/_api/database/{name}/rename", put(rename_database))
        // Physical backup (whole instance). Admin is enforced in the handler:
        // this route has no {db} segment, so the path-based authz middleware
        // cannot scope it to a database.
        .route("/_api/backup", post(create_backup))
        .route("/_api/backup/log", post(archive_log))
        // Collection routes
        .route("/_api/database/{db}/collection", post(create_collection))
        .route("/_api/database/{db}/collection", get(list_collections))
        .route(
            "/_api/database/{db}/collection/{name}",
            delete(delete_collection),
        )
        .route(
            "/_api/database/{db}/collection/{name}/truncate",
            put(truncate_collection),
        )
        .route(
            "/_api/database/{db}/collection/{name}/compact",
            put(compact_collection),
        )
        .route(
            "/_api/database/{db}/collection/{name}/prune",
            post(prune_collection),
        )
        .route(
            "/_api/database/{db}/collection/{name}/recount",
            put(recount_collection),
        )
        .route(
            "/_api/database/{db}/collection/{name}/repair",
            post(repair_collection),
        )
        .route(
            "/_api/database/{db}/collection/{name}/stats",
            get(get_collection_stats),
        )
        .route(
            "/_api/database/{db}/collection/{name}/sharding",
            get(get_sharding_details),
        )
        .route(
            "/_api/database/{db}/collection/{name}/count",
            get(get_collection_count),
        )
        .route(
            "/_api/database/{db}/collection/{name}/properties",
            put(update_collection_properties),
        )
        // A versioned collection's history (card #1001).
        .route(
            "/_api/database/{db}/collection/{name}/restore",
            post(restore_collection),
        )
        .route(
            "/_api/database/{db}/collection/{name}/version-tags",
            get(list_version_tags).post(create_version_tag),
        )
        .route(
            "/_api/database/{db}/collection/{name}/version-tags/{tag}",
            delete(delete_version_tag),
        )
        .route(
            "/_api/database/{db}/collection/{name}/export",
            get(export_collection),
        )
        .route(
            "/_api/database/{db}/collection/{name}/import",
            post(import_collection).layer(DefaultBodyLimit::max(500 * 1024 * 1024)),
        )
        .route(
            "/_api/database/{db}/collection/{name}/_copy_shard",
            post(copy_shard_data),
        )
        // Document routes
        .route(
            "/_api/database/{db}/document/{collection}",
            post(insert_document),
        )
        .route(
            "/_api/database/{db}/document/{collection}/_batch",
            post(insert_documents_batch),
        )
        .route(
            "/_api/database/{db}/document/{collection}/_replica",
            post(insert_documents_replica),
        )
        .route(
            "/_api/database/{db}/document/{collection}/_replicate",
            post(crate::server::handlers::documents::replicate_documents),
        )
        .route(
            "/_api/database/{db}/document/{collection}/_verify",
            post(verify_documents_exist),
        )
        .route(
            "/_api/database/{db}/document/{collection}/{key}",
            get(get_document),
        )
        .route(
            "/_api/database/{db}/document/{collection}/{key}",
            put(update_document),
        )
        .route(
            "/_api/database/{db}/document/{collection}/{key}",
            delete(delete_document),
        )
        // Blob routes
        .route(
            "/_api/blob/{db}/{collection}",
            post(upload_blob).layer(DefaultBodyLimit::max(500 * 1024 * 1024)),
        )
        .route("/_api/blob/{db}/{collection}/{key}", get(download_blob))
        // Resumable blob upload routes
        .route(
            "/_api/blob/{db}/{collection}/upload",
            post(create_upload_session),
        )
        .route(
            "/_api/blob/{db}/{collection}/upload/{upload_id}/{chunk_index}",
            post(upload_chunk).layer(DefaultBodyLimit::max(6 * 1024 * 1024)),
        )
        .route(
            "/_api/blob/{db}/{collection}/upload/{upload_id}/complete",
            post(complete_upload),
        )
        .route(
            "/_api/blob/{db}/{collection}/upload/{upload_id}/status",
            get(get_upload_status),
        )
        .route(
            "/_api/blob/{db}/{collection}/upload/{upload_id}/abort",
            delete(abort_upload),
        )
        // Query routes
        .route("/_api/database/{db}/cursor", post(execute_query))
        .route("/_api/database/{db}/query/current", get(current_queries))
        .route("/_api/database/{db}/query/advisor", get(index_advisor))
        .route("/_api/database/{db}/query/{id}", delete(kill_query))
        .route("/_api/cursor/{id}", put(get_next_batch))
        .route("/_api/cursor/{id}", delete(delete_cursor))
        .route("/_api/database/{db}/explain", post(explain_query))
        // Natural language query routes
        .route("/_api/database/{db}/nl", post(nl_handlers::nl_query))
        .route(
            "/_api/database/{db}/nl/feedback",
            post(nl_handlers::nl_feedback),
        )
        // Index routes
        .route("/_api/database/{db}/index/{collection}", post(create_index))
        .route("/_api/database/{db}/index/{collection}", get(list_indexes))
        .route(
            "/_api/database/{db}/index/{collection}/rebuild",
            put(rebuild_indexes),
        )
        .route(
            "/_api/database/{db}/index/{collection}/check",
            post(check_indexes),
        )
        .route(
            "/_api/database/{db}/index/{collection}/{name}",
            delete(delete_index),
        )
        // Geo index routes
        .route(
            "/_api/database/{db}/geo/{collection}",
            post(create_geo_index),
        )
        .route(
            "/_api/database/{db}/geo/{collection}",
            get(list_geo_indexes),
        )
        .route(
            "/_api/database/{db}/geo/{collection}/{name}",
            delete(delete_geo_index),
        )
        .route(
            "/_api/database/{db}/geo/{collection}/{field}/near",
            post(geo_near),
        )
        .route(
            "/_api/database/{db}/geo/{collection}/{field}/within",
            post(geo_within),
        )
        // Vector index routes
        .route(
            "/_api/database/{db}/vector/{collection}",
            post(create_vector_index),
        )
        .route(
            "/_api/database/{db}/vector/{collection}",
            get(list_vector_indexes),
        )
        .route(
            "/_api/database/{db}/vector/{collection}/{name}",
            delete(delete_vector_index),
        )
        .route(
            "/_api/database/{db}/vector/{collection}/{index}/search",
            post(vector_search),
        )
        .route(
            "/_api/database/{db}/vector/{collection}/{index}/quantize",
            post(quantize_vector_index),
        )
        .route(
            "/_api/database/{db}/vector/{collection}/{index}/dequantize",
            post(dequantize_vector_index),
        )
        // Hybrid search route (vector + fulltext)
        .route(
            "/_api/database/{db}/hybrid/{collection}/search",
            post(hybrid_search),
        )
        // Graph RAG: local expansion + global community retrieval
        .route("/_api/database/{db}/graph/neighbors", post(graph_neighbors))
        .route("/_api/database/{db}/graph/rag", post(graph_rag_search))
        .route(
            "/_api/database/{db}/graph/community/search",
            post(community_search),
        )
        // Global GraphRAG: community detection build + status + listing
        .route(
            "/_api/database/{db}/graph/community/build",
            post(build_communities),
        )
        .route(
            "/_api/database/{db}/graph/community/build/{request_id}",
            get(build_status),
        )
        .route(
            "/_api/database/{db}/graph/communities",
            get(list_communities),
        )
        // TTL index routes
        .route(
            "/_api/database/{db}/ttl/{collection}",
            post(create_ttl_index),
        )
        .route(
            "/_api/database/{db}/ttl/{collection}",
            get(list_ttl_indexes),
        )
        .route(
            "/_api/database/{db}/ttl/{collection}/{name}",
            delete(delete_ttl_index),
        )
        // Schema routes
        .route(
            "/_api/database/{db}/collection/{name}/schema",
            post(super::handlers::set_collection_schema),
        )
        .route(
            "/_api/database/{db}/collection/{name}/schema",
            get(super::handlers::get_collection_schema),
        )
        .route(
            "/_api/database/{db}/collection/{name}/schema",
            delete(super::handlers::delete_collection_schema),
        )
        // Field rules: required, type and bounds of top-level fields
        .route(
            "/_api/database/{db}/collection/{name}/rules",
            get(super::handlers::get_field_rules)
                .put(super::handlers::set_field_rules)
                .delete(super::handlers::delete_field_rules),
        )
        // Column blocks of a time series collection
        .route(
            "/_api/database/{db}/collection/{name}/blocks",
            get(super::handlers::get_column_blocks)
                .put(super::handlers::set_column_blocks)
                .delete(super::handlers::delete_column_blocks),
        )
        .route(
            "/_api/database/{db}/collection/{name}/blocks/seal",
            post(super::handlers::seal_column_blocks),
        )
        // Foreign key routes
        .route(
            "/_api/database/{db}/collection/{name}/foreign-keys",
            get(super::handlers::list_foreign_keys).post(super::handlers::create_foreign_key),
        )
        .route(
            "/_api/database/{db}/collection/{name}/foreign-keys/check",
            post(super::handlers::check_foreign_key),
        )
        .route(
            "/_api/database/{db}/collection/{name}/foreign-keys/ends",
            post(super::handlers::create_edge_end_keys),
        )
        .route(
            "/_api/database/{db}/collection/{name}/foreign-keys/{key}",
            delete(super::handlers::delete_foreign_key),
        )
        // Counter field routes
        .route(
            "/_api/database/{db}/collection/{name}/counters",
            get(super::handlers::list_counters).post(super::handlers::create_counter),
        )
        .route(
            "/_api/database/{db}/collection/{name}/counters/{field}",
            delete(super::handlers::delete_counter),
        )
        .route(
            "/_api/database/{db}/collection/{name}/counters/{field}/next",
            put(super::handlers::set_counter_next),
        )
        .route(
            "/_api/database/{db}/collection/{name}/counters/{field}/node",
            put(super::handlers::set_counter_node),
        )
        // Env var routes
        .route(
            "/_api/database/{db}/env",
            get(super::env_handlers::list_env_vars_handler),
        )
        .route(
            "/_api/database/{db}/env/{key}",
            put(super::env_handlers::set_env_var_handler),
        )
        .route(
            "/_api/database/{db}/env/{key}",
            delete(super::env_handlers::delete_env_var_handler),
        )
        // Columnar collection routes
        .route(
            "/_api/database/{db}/columnar",
            post(super::columnar_handlers::create_columnar_handler),
        )
        .route(
            "/_api/database/{db}/columnar",
            get(super::columnar_handlers::list_columnar_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}",
            get(super::columnar_handlers::get_columnar_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}",
            delete(super::columnar_handlers::delete_columnar_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/insert",
            post(super::columnar_handlers::insert_columnar_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/row/{id}",
            delete(super::columnar_handlers::delete_columnar_row_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/delete",
            post(super::columnar_handlers::delete_columnar_rows_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/truncate",
            put(super::columnar_handlers::truncate_columnar_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/tags",
            post(super::columnar_handlers::create_columnar_tag_handler)
                .get(super::columnar_handlers::list_columnar_tags_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/fold",
            post(super::columnar_handlers::shard_fold_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/rows",
            get(super::columnar_handlers::shard_rows_handler)
                .post(super::columnar_handlers::shard_insert_rows_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/export",
            get(super::columnar_handlers::export_columnar_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/branches",
            post(super::columnar_handlers::create_columnar_branch_handler)
                .get(super::columnar_handlers::list_columnar_branches_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/tags/{tag}",
            delete(super::columnar_handlers::drop_columnar_tag_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/tags/{tag}/restore",
            post(super::columnar_handlers::restore_columnar_tag_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/compact",
            post(super::columnar_handlers::compact_columnar_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/columns",
            post(super::columnar_handlers::add_columnar_column_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/columns/{column}",
            put(super::columnar_handlers::rename_columnar_column_handler)
                .delete(super::columnar_handlers::drop_columnar_column_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/retention",
            put(super::columnar_handlers::set_columnar_retention_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/prune",
            post(super::columnar_handlers::prune_columnar_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/aggregate",
            post(super::columnar_handlers::aggregate_columnar_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/query",
            post(super::columnar_handlers::query_columnar_handler),
        )
        // Columnar index routes
        .route(
            "/_api/database/{db}/columnar/{collection}/index",
            post(super::columnar_handlers::create_columnar_index_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/indexes",
            get(super::columnar_handlers::list_columnar_indexes_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/indexes/check",
            post(super::columnar_handlers::check_columnar_indexes_handler),
        )
        .route(
            "/_api/database/{db}/columnar/{collection}/index/{column}",
            get(super::columnar_handlers::get_columnar_index_handler)
                .delete(super::columnar_handlers::delete_columnar_index_handler),
        )
        // Transaction routes
        .route(
            "/_api/database/{db}/transaction/begin",
            post(super::transaction_handlers::begin_transaction),
        )
        .route(
            "/_api/database/{db}/transaction/{tx_id}/commit",
            post(super::transaction_handlers::commit_transaction),
        )
        .route(
            "/_api/database/{db}/transaction/{tx_id}/rollback",
            post(super::transaction_handlers::rollback_transaction),
        )
        // Transaction operations (missing routes added)
        .route(
            "/_api/database/{db}/transaction/{tx_id}/document/{collection}",
            post(super::transaction_handlers::insert_document_tx),
        )
        .route(
            "/_api/database/{db}/transaction/{tx_id}/document/{collection}/{key}",
            put(super::transaction_handlers::update_document_tx),
        )
        .route(
            "/_api/database/{db}/transaction/{tx_id}/document/{collection}/{key}",
            get(super::transaction_handlers::get_document_tx),
        )
        .route(
            "/_api/database/{db}/transaction/{tx_id}/document/{collection}/{key}",
            delete(super::transaction_handlers::delete_document_tx),
        )
        .route(
            "/_api/database/{db}/transaction/{tx_id}/query",
            post(super::transaction_handlers::execute_transactional_sdbql),
        )
        // Cluster routes
        .route("/_api/cluster/status", get(cluster_status))
        .route("/_api/cluster/info", get(cluster_info))
        .route("/_api/cluster/remove-node", post(cluster_remove_node))
        .route("/_api/cluster/rebalance", post(cluster_rebalance))
        .route("/_api/cluster/blob-distribution", get(blob_distribution))
        .route("/_api/cluster/blob-rebalance", post(blob_rebalance))
        .route("/_api/cluster/sync-log/stats", get(sync_log_stats))
        .route("/_api/cluster/sync-log/prune", post(sync_log_prune))
        // WebSocket routes (moved to public router)
        // .route("/_api/ws/changefeed", get(ws_changefeed_handler))
        // Auth management
        .route("/_api/auth/password", put(change_password_handler))
        .route("/_api/auth/api-keys", post(create_api_key_handler))
        .route("/_api/auth/api-keys", get(list_api_keys_handler))
        .route(
            "/_api/auth/api-keys/{key_id}",
            delete(delete_api_key_handler),
        )
        // Role management (RBAC)
        .route("/_api/auth/roles", get(super::role_handlers::list_roles))
        .route("/_api/auth/roles", post(super::role_handlers::create_role))
        .route(
            "/_api/auth/roles/{name}",
            get(super::role_handlers::get_role),
        )
        .route(
            "/_api/auth/roles/{name}",
            put(super::role_handlers::update_role),
        )
        .route(
            "/_api/auth/roles/{name}",
            delete(super::role_handlers::delete_role),
        )
        // User management
        .route("/_api/auth/users", get(super::role_handlers::list_users))
        .route("/_api/auth/users", post(super::role_handlers::create_user))
        .route(
            "/_api/auth/users/{username}",
            delete(super::role_handlers::delete_user),
        )
        .route(
            "/_api/auth/users/{username}/password",
            put(super::role_handlers::set_user_password),
        )
        // User role management
        .route(
            "/_api/auth/users/{username}/roles",
            get(super::role_handlers::get_user_roles),
        )
        .route(
            "/_api/auth/users/{username}/roles",
            post(super::role_handlers::assign_role),
        )
        .route(
            "/_api/auth/users/{username}/roles/{role}",
            delete(super::role_handlers::revoke_role),
        )
        // Self-service endpoints
        .route("/_api/auth/me", get(super::role_handlers::get_current_user))
        .route(
            "/_api/auth/me/permissions",
            get(super::role_handlers::get_my_permissions),
        )
        // Trigger Management
        .route(
            "/_api/database/{db}/triggers",
            get(super::trigger_handlers::list_triggers_handler),
        )
        .route(
            "/_api/database/{db}/triggers",
            post(super::trigger_handlers::create_trigger_handler),
        )
        .route(
            "/_api/database/{db}/triggers/{id}",
            get(super::trigger_handlers::get_trigger_handler),
        )
        .route(
            "/_api/database/{db}/triggers/{id}",
            put(super::trigger_handlers::update_trigger_handler),
        )
        .route(
            "/_api/database/{db}/triggers/{id}",
            delete(super::trigger_handlers::delete_trigger_handler),
        )
        .route(
            "/_api/database/{db}/triggers/{id}/toggle",
            post(super::trigger_handlers::toggle_trigger_handler),
        )
        .route(
            "/_api/database/{db}/collections/{coll}/triggers",
            get(super::trigger_handlers::list_collection_triggers_handler),
        )
        // Script management routes
        .route(
            "/_api/database/{db}/scripts",
            post(super::script_handlers::create_script_handler),
        )
        .route(
            "/_api/database/{db}/scripts",
            get(super::script_handlers::list_scripts_handler),
        )
        .route(
            "/_api/database/{db}/scripts/{script_id}",
            get(super::script_handlers::get_script_handler),
        )
        .route(
            "/_api/database/{db}/scripts/{script_id}",
            put(super::script_handlers::update_script_handler),
        )
        .route(
            "/_api/database/{db}/scripts/{script_id}",
            delete(super::script_handlers::delete_script_handler),
        )
        .route(
            "/_api/scripts/stats",
            get(super::script_handlers::get_script_stats_handler),
        )
        // Service management routes
        .route(
            "/_api/database/{db}/services",
            post(super::script_handlers::create_service_handler),
        )
        .route(
            "/_api/database/{db}/services",
            get(super::script_handlers::list_services_handler),
        )
        .route(
            "/_api/database/{db}/services/{key}",
            get(super::script_handlers::get_service_handler),
        )
        .route(
            "/_api/database/{db}/services/{key}",
            put(super::script_handlers::update_service_handler),
        )
        .route(
            "/_api/database/{db}/services/{key}",
            delete(super::script_handlers::delete_service_handler),
        )
        .route(
            "/_api/database/{db}/services/{key}/openapi",
            get(super::script_handlers::get_service_openapi_handler),
        )
        // REPL endpoint for interactive Lua execution
        .route(
            "/_api/database/{db}/repl",
            post(super::script_handlers::repl_eval_handler),
        )
        .route(
            "/_api/monitoring/ws",
            get(super::handlers::monitor_ws_handler),
        )
        // Generic AI content generation
        .route(
            "/_api/database/{db}/ai/generate",
            post(super::handlers::generate_content_handler),
        )
        // Live Query Token (short-lived token for WebSocket connections)
        .route("/_api/livequery/token", get(livequery_token_handler))
        // SQL compatibility layer
        .route(
            "/_api/database/{db}/sql",
            post(super::sql_handlers::execute_sql_handler),
        )
        .route(
            "/_api/sql/translate",
            post(super::sql_handlers::translate_sql_handler),
        )
        // Offline sync routes
        .route("/_api/sync/session", post(register_sync_session))
        .route("/_api/sync/pull", post(pull_changes))
        .route(
            "/_api/cluster/unique-claim",
            post(crate::server::unique_claims::unique_claim),
        )
        .route(
            "/_api/cluster/writer-lease",
            post(crate::server::writer_election::writer_lease),
        )
        .route(
            "/_api/cluster/writer-release",
            post(crate::server::writer_election::writer_release),
        )
        .route(
            "/_api/cluster/sync-now",
            post(crate::server::writer_election::sync_now),
        )
        .route(
            "/_api/cluster/shard-tables",
            post(crate::server::handlers::cluster::shard_tables)
                .get(crate::server::handlers::cluster::shard_tables_list),
        )
        .route(
            "/_api/cluster/shard-copy",
            post(crate::server::handlers::cluster::shard_copy),
        )
        .route("/_api/sync/push", post(push_changes))
        .route("/_api/sync/ack", post(acknowledge_changes))
        .route("/_api/sync/conflicts", get(list_conflicts))
        .route("/_api/sync/resolve", post(resolve_conflict))
        // A transaction request reaching a node that is not the writer is
        // passed on to it (card #1074), once authenticated and authorized
        // here: innermost of the three.
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::server::tx_forward::tx_writer_forward,
        ))
        // A node still receiving its first full sync takes no client write.
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::server::writer_election::joining_guard,
        ))
        // Per-database authorization. Added BEFORE the auth layer so that
        // auth (added last = outermost) runs first and provides Claims.
        // Routes without a {db} path param pass through and rely on their
        // handlers' own permission checks.
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::server::authz_middleware::db_authz_middleware,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::server::auth::auth_middleware,
        ));

    // Combine with public routes
    Router::new()
        .route("/auth/login", post(login_handler))
        // Health check endpoint for cluster node monitoring (no auth required)
        .route("/_api/health", get(health_check_handler))
        // Internal cluster endpoints (use cluster secret, no user auth)
        .route("/_api/cluster/cleanup", post(cluster_cleanup))
        .route("/_api/cluster/reshard", post(cluster_reshard))
        .route(
            "/_internal/blob/stats",
            get(super::handlers::cluster::local_blob_stats),
        )
        // Internal Blob Replication endpoint
        .route(
            "/_internal/blob/replicate/{db}/{collection}/{key}",
            post(super::handlers::blob_replication::receive_blob_replication)
                .layer(DefaultBodyLimit::max(500 * 1024 * 1024)),
        )
        // Internal Blob Chunk fetch endpoint
        .route(
            "/_internal/blob/replicate/{db}/{collection}/{key}/chunk/{chunk_idx}",
            get(super::handlers::blob_replication::get_blob_chunk),
        )
        // Internal Blob Upload endpoint (for shard coordinator forwarding)
        .route(
            "/_internal/blob/upload/{db}/{collection}",
            post(super::handlers::blob_replication::receive_blob_upload)
                .layer(DefaultBodyLimit::max(500 * 1024 * 1024)),
        )
        // WebSocket route (outside auth middleware - uses token in query param)
        .route("/_api/cluster/status/ws", get(cluster_status_ws))
        .route("/_api/ws/changefeed", get(ws_changefeed_handler))
        // Service-based Lua API endpoints: /api/{db}/{service}/{path}
        // (public, service/script handles own auth if needed)
        .route(
            "/api/{db}/{service}",
            get(super::script_handlers::execute_service_script_handler),
        )
        .route(
            "/api/{db}/{service}",
            post(super::script_handlers::execute_service_script_handler),
        )
        .route(
            "/api/{db}/{service}",
            put(super::script_handlers::execute_service_script_handler),
        )
        .route(
            "/api/{db}/{service}",
            delete(super::script_handlers::execute_service_script_handler),
        )
        .route(
            "/api/{db}/{service}/{*path}",
            get(super::script_handlers::execute_service_script_handler),
        )
        .route(
            "/api/{db}/{service}/{*path}",
            post(super::script_handlers::execute_service_script_handler),
        )
        .route(
            "/api/{db}/{service}/{*path}",
            put(super::script_handlers::execute_service_script_handler),
        )
        .route(
            "/api/{db}/{service}/{*path}",
            delete(super::script_handlers::execute_service_script_handler),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::server::auth::permissive_auth_middleware,
        ))
        // Prometheus metrics. Added after the route layer above, so outside
        // it: the handler authenticates the scrape itself, and the
        // middleware would reject `Authorization: Bearer <SOLIDB_METRICS_TOKEN>`
        // — the documented form — as an invalid JWT before it got there.
        .route("/metrics", get(super::metrics::metrics_handler))
        .merge(api_routes)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            trace_context_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            request_counter_middleware,
        ))
        .with_state(state)
        // Global request body limit: 10MB default (import/blob have 500MB override)
        .layer(DefaultBodyLimit::max(10 * 1024 * 1024))
        // Baseline response headers.
        //
        // `nosniff` matters here because Lua service endpoints under
        // `/api/{db}/{service}` return whatever content type a script sets,
        // from data a tenant stored — without it a browser can sniff a
        // response into HTML and execute it on this origin. `no-store` keeps
        // tokens and query results out of shared caches, and `DENY` stops the
        // API being framed.
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("DENY"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .layer(TraceLayer::new_for_http())
        .layer(
            CompressionLayer::new()
                .gzip(true)
                .zstd(true)
                .no_br()
                .no_deflate()
                // NOTE: `compress_when` REPLACES the default predicate, so we
                // explicitly AND our extra rules onto `DefaultPredicate`
                // (which skips responses smaller than 32 bytes, gRPC, images,
                // and SSE). The closure adds: don't bother gzip-ing 4xx/5xx
                // replies (avoids the encode + Content-Length negotiation on
                // every error), and skip already-compressed video/audio.
                .compress_when({
                    use tower_http::compression::predicate::{
                        DefaultPredicate, Predicate, SizeAbove,
                    };
                    // Gzip has a fixed per-response CPU cost that dwarfs its
                    // benefit on small bodies: measured on the cursor endpoint,
                    // compressing a ~300B JSON response cost ~216µs of server
                    // CPU per request — 65% of the entire request envelope —
                    // and a 65B health response actually *grew* to 88B. Any
                    // client that sends Accept-Encoding (every browser, most
                    // load generators) silently paid it on every call: the
                    // 1-doc query path measured 42.7k req/s with compression
                    // and 103k req/s without. DefaultPredicate's floor is only
                    // 32 bytes, so raise it: don't compress anything below
                    // SOLIDB_GZIP_MIN_BYTES (default 4096 — below that, even a
                    // 3:1 ratio saves at most ~2.7KB per response, well under
                    // one MTU, while the CPU cost stays the same).
                    let min_bytes: u16 = std::env::var("SOLIDB_GZIP_MIN_BYTES")
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(4096);
                    DefaultPredicate::new().and(SizeAbove::new(min_bytes)).and(
                        |status: axum::http::StatusCode,
                         _version: axum::http::Version,
                         headers: &axum::http::HeaderMap,
                         _extensions: &axum::http::Extensions| {
                            if status.is_client_error() || status.is_server_error() {
                                return false;
                            }
                            if let Some(ct) = headers.get(axum::http::header::CONTENT_TYPE) {
                                if let Ok(s) = ct.to_str() {
                                    // Already-compressed formats not covered
                                    // by DefaultPredicate.
                                    if s.starts_with("video/") || s.starts_with("audio/") {
                                        return false;
                                    }
                                }
                            }
                            true
                        },
                    )
                }),
        )
        // Per-client-IP request throttle. Sits just inside CORS so a 429 still
        // carries `Access-Control-Allow-Origin` — a browser that gets an
        // opaque CORS failure instead cannot read `Retry-After` and back off —
        // but outside tracing, compression and every handler, so a flood is
        // rejected before any real work.
        .layer(axum::middleware::from_fn_with_state(
            rate_limit_state,
            crate::server::rate_limit::api_rate_limit_middleware,
        ))
        .layer({
            use axum::http::header;
            use tower_http::cors::AllowOrigin;

            let allowed_origins = get_cors_allowed_origins();
            let is_wildcard = allowed_origins == ["*"];

            // Browsers reject `Access-Control-Allow-Origin: *` combined with
            // `Access-Control-Allow-Credentials: true`. Drop credentials in
            // wildcard mode rather than emit a config that browsers ignore.
            // tower-http likewise rejects `Access-Control-Allow-Headers: *`
            // alongside credentials, so use an explicit allowlist when we
            // need to emit credentials.
            let mut cors = CorsLayer::new()
                .allow_methods([
                    Method::GET,
                    Method::POST,
                    Method::PUT,
                    Method::DELETE,
                    Method::OPTIONS,
                ])
                .expose_headers([header::ACCEPT, header::CONTENT_TYPE])
                .max_age(Duration::from_secs(86400));
            if is_wildcard {
                cors = cors.allow_headers(AllowHeaders::any());
            } else {
                cors = cors
                    .allow_headers([
                        header::AUTHORIZATION,
                        header::CONTENT_TYPE,
                        header::ACCEPT,
                        header::HeaderName::from_static("x-api-key"),
                        header::HeaderName::from_static("x-cluster-secret"),
                        header::HeaderName::from_static("x-shard-direct"),
                        header::HeaderName::from_static("x-scatter-gather"),
                    ])
                    .allow_credentials(true);
            }

            if allowed_origins.is_empty() {
                // No explicit origins — deny any cross-origin request.
                cors = cors.allow_origin(AllowOrigin::predicate(|_, _| false));
            } else if is_wildcard {
                tracing::warn!("CORS wildcard mode - allowing any origin");
                cors = cors.allow_origin(AllowOrigin::any());
            } else {
                let origins: Vec<axum::http::header::HeaderValue> = allowed_origins
                    .iter()
                    .filter_map(|o| {
                        o.parse().ok().or_else(|| {
                            tracing::warn!("Failed to parse CORS origin '{}' - skipping", o);
                            None
                        })
                    })
                    .collect();
                if origins.is_empty() {
                    // Every configured origin was unparseable: deny rather than
                    // silently fall back to wildcard.
                    tracing::warn!(
                        "All configured CORS origins failed to parse - denying cross-origin"
                    );
                    cors = cors.allow_origin(AllowOrigin::predicate(|_, _| false));
                } else {
                    cors = cors.allow_origin(AllowOrigin::list(origins));
                }
            }
            cors
        })
}

/// What a server with Lua holds for scripts: the VM pool, the bytecode cache
/// warmed with every stored script, the route index and the service cache.
/// `None` when Lua is off, at build time (feature `lua`) or at start
/// (`--no-lua`).
#[allow(clippy::type_complexity)]
#[cfg(feature = "lua")]
fn start_lua(
    storage: &Arc<StorageEngine>,
) -> Option<(
    Option<Arc<LuaPool>>,
    Arc<ScriptCache>,
    Arc<ScriptIndex>,
    Arc<crate::server::service_cache::ServiceCache>,
)> {
    if !crate::scripting::lua_runtime_enabled() {
        return None;
    }
    let lua_pool = Arc::new(LuaPool::with_default_size());
    tracing::info!(
        "Lua VM pool initialized with {} states",
        lua_pool.stats().size
    );

    let script_cache = Arc::new(ScriptCache::with_default_size());
    let script_index = Arc::new(ScriptIndex::new());
    script_index.rebuild(storage);
    let index_stats = script_index.stats();
    tracing::info!(
        "Script index built: {} exact paths, {} pattern paths",
        index_stats.exact_entries,
        index_stats.pattern_entries
    );

    let service_cache = Arc::new(crate::server::service_cache::ServiceCache::new(5));
    {
        let mut scripts_warmed = 0u32;
        let mut services_warmed = 0u32;
        let temp_lua = mlua::Lua::new();

        for db_name in storage.list_databases() {
            if let Ok(db) = storage.get_database(&db_name) {
                if let Ok(collection) = db.get_collection("_scripts") {
                    for doc in collection.scan(None) {
                        if let Ok(script) =
                            serde_json::from_value::<crate::scripting::Script>(doc.to_value())
                        {
                            script_cache.get_or_analyze_needs(&script.key, &script.code);
                            let _ =
                                script_cache.get_or_compile(&script.key, &script.code, |code| {
                                    let chunk = temp_lua.load(code);
                                    let func = chunk.into_function()?;
                                    Ok(func.dump(false))
                                });
                            scripts_warmed += 1;
                        }
                    }
                }
                if let Ok(collection) = db.get_collection("_services") {
                    for doc in collection.scan(None) {
                        if let Ok(service) =
                            serde_json::from_value::<crate::scripting::Service>(doc.to_value())
                        {
                            let key = service.key.clone();
                            service_cache.insert(&db_name, &key, service);
                            services_warmed += 1;
                        }
                    }
                }
            }
        }
        tracing::info!(
            "Caches pre-warmed: {} scripts (needs + bytecode), {} services",
            scripts_warmed,
            services_warmed
        );
    }

    Some((Some(lua_pool), script_cache, script_index, service_cache))
}

#[allow(clippy::type_complexity)]
#[cfg(not(feature = "lua"))]
fn start_lua(
    _storage: &Arc<StorageEngine>,
) -> Option<(
    Option<Arc<LuaPool>>,
    Arc<ScriptCache>,
    Arc<ScriptIndex>,
    Arc<crate::server::service_cache::ServiceCache>,
)> {
    None
}
