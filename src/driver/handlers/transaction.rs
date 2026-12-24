use crate::driver::handlers::DriverHandler;
use crate::driver::protocol::{Command, DriverError, IsolationLevel, Response};
use crate::transaction::IsolationLevel as TxIsolationLevel;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

pub fn handle_begin_transaction(
    handler: &mut DriverHandler,
    database: String,
    isolation_level: IsolationLevel,
) -> Response {
    match handler.storage.get_database(&database) {
        Ok(_) => {
            let tx_isolation: TxIsolationLevel = isolation_level.into();
            match handler.storage.transaction_manager() {
                Ok(tx_manager) => match tx_manager.begin(tx_isolation) {
                    Ok(tx_id) => {
                        let tx_id_str = tx_id.to_string();
                        handler.transactions.insert(tx_id_str.clone(), tx_id);
                        Response::ok_tx(tx_id_str)
                    }
                    Err(e) => Response::error(DriverError::TransactionError(e.to_string())),
                },
                Err(e) => Response::error(DriverError::TransactionError(e.to_string())),
            }
        }
        Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
    }
}

/// Begin a transaction: here, or on the writer node when that is another
/// node (card #1074).
pub async fn begin(
    handler: &mut DriverHandler,
    database: String,
    isolation_level: IsolationLevel,
) -> Response {
    match super::tx_remote::writer_elsewhere(handler) {
        Err(e) => Response::error(e),
        Ok(Some(writer)) => {
            super::tx_remote::begin(handler, writer, database, isolation_level).await
        }
        Ok(None) => handle_begin_transaction(handler, database, isolation_level),
    }
}

/// Roll a transaction back, wherever it lives.
pub async fn rollback(handler: &mut DriverHandler, tx_id: String) -> Response {
    if let Some(remote) = handler.remote_transactions.remove(&tx_id) {
        return super::tx_remote::rollback(handler, remote, tx_id).await;
    }
    handle_rollback_transaction(handler, tx_id)
}

fn commit_error(e: crate::error::DbError) -> Response {
    let tag = if crate::server::transaction_handlers::commit_rejected(&e) {
        "COMMIT_REJECTED"
    } else {
        "COMMIT_UNKNOWN"
    };
    Response::error(DriverError::TransactionError(format!("{tag}: {e}")))
}

pub fn handle_commit_transaction(handler: &mut DriverHandler, tx_id: String) -> Response {
    commit_in_place(handler, tx_id, None)
}

fn commit_in_place(handler: &mut DriverHandler, tx_id: String, term: Option<u64>) -> Response {
    match handler.transactions.remove(&tx_id) {
        Some(tx) => {
            // Read the touched collections before commit consumes the
            // transaction; the cache is dropped only once the writes landed.
            let touched = touched_collections(handler, tx);
            let storage = &handler.storage;
            match off_the_worker(|| storage.commit_transaction_under(tx, term)) {
                Ok(_) => {
                    for c in touched {
                        crate::storage::query_cache::get_query_cache().invalidate_collection(&c);
                    }
                    Response::ok_empty()
                }
                Err(e) => commit_error(e),
            }
        }
        None => Response::error(DriverError::TransactionError(
            "Transaction not found".to_string(),
        )),
    }
}

/// [`handle_commit_transaction`] as the server runs it: on a busy server
/// whose engine merges batches, the commit goes to the group committer
/// and this connection waits for it as a future, with no thread held.
pub async fn handle_commit(handler: &mut DriverHandler, tx_id: String) -> Response {
    if let Some(remote) = handler.remote_transactions.remove(&tx_id) {
        return super::tx_remote::commit(handler, remote, tx_id).await;
    }
    let term = match super::tx_remote::may_commit_here(handler) {
        Ok(term) => term,
        Err(e) => {
            return Response::error(DriverError::TransactionError(format!(
                "COMMIT_REJECTED: {e}"
            )))
        }
    };
    let response = commit_here(handler, tx_id, term).await;
    if matches!(response, Response::Ok { .. }) {
        // Acknowledged once a majority holds it (card #1086).
        if let Err(e) = super::tx_remote::await_majority(handler, term).await {
            return Response::error(DriverError::TransactionError(format!(
                "COMMIT_UNKNOWN: {e}"
            )));
        }
    }
    response
}

async fn commit_here(handler: &mut DriverHandler, tx_id: String, term: Option<u64>) -> Response {
    if !commits_in_groups(handler) {
        return commit_in_place(handler, tx_id, term);
    }
    let Some(tx) = handler.transactions.remove(&tx_id) else {
        return Response::error(DriverError::TransactionError(
            "Transaction not found".to_string(),
        ));
    };
    let touched = touched_collections(handler, tx);
    match handler
        .storage
        .commit_transaction_grouped_under(tx, term)
        .await
    {
        Ok(_) => {
            for c in touched {
                crate::storage::query_cache::get_query_cache().invalidate_collection(&c);
            }
            Response::ok_empty()
        }
        Err(e) => commit_error(e),
    }
}

/// Under the load at which a commit would leave its worker
/// ([`off_the_worker`]), and only there: on a quiet server the commit in
/// place is the shortest path.
fn commits_in_groups(handler: &DriverHandler) -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    HANDOFF.leaving.0.load(Ordering::Relaxed)
        && *ENABLED.get_or_init(|| std::env::var("SOLIDB_TX_GROUP_COMMIT").as_deref() != Ok("0"))
        && handler.storage.groups_commits()
        && tokio::runtime::Handle::try_current()
            .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
}

/// Begin, run each step in the transaction, commit: a whole transaction in
/// one round trip (`Command::RunTransaction`).
///
/// Answers `{"committed": true, "results": [...]}`, one result per step as
/// `transaction_command` would have answered it, or `{"committed": false,
/// "stopped_at": i}` when step `i` has `require_rows` and its query returned
/// no row: the transaction is rolled back, nothing it staged lands. A step
/// that fails rolls it back too, and its error names the step.
pub async fn handle_run_transaction(
    handler: &mut DriverHandler,
    database: String,
    isolation_level: IsolationLevel,
    steps: Vec<crate::driver::protocol::TransactionStep>,
) -> Response {
    for (i, step) in steps.iter().enumerate() {
        if !matches!(
            step.command,
            Command::Insert { .. }
                | Command::Update { .. }
                | Command::Delete { .. }
                | Command::Query { .. }
        ) {
            return Response::error(DriverError::TransactionError(format!(
                "step {i}: only insert, update, delete and query can run in a transaction"
            )));
        }
        if step.command.database() != Some(database.as_str()) {
            return Response::error(DriverError::TransactionError(format!(
                "step {i}: every step must name the transaction's database, {database}"
            )));
        }
    }
    let tx_id = match begin(handler, database.clone(), isolation_level).await {
        Response::Ok {
            tx_id: Some(id), ..
        } => id,
        other => return other,
    };
    let mut results = Vec::with_capacity(steps.len());
    for (i, step) in steps.into_iter().enumerate() {
        // Each step needs what it would need on its own. A query that
        // writes is upgraded to Write when it is staged.
        if let Some(action) = step.command.required_action() {
            if let Err(e) = crate::server::AuthorizationService::check_permission_raw(
                &handler.session_permissions,
                action,
                Some(&database),
                handler.session_scoped_databases.as_deref(),
            ) {
                let _ = rollback(handler, tx_id).await;
                return Response::error(DriverError::AuthError(format!("step {i}: {e}")));
            }
        }
        let response =
            handle_transaction_command(handler, tx_id.clone(), Box::new(step.command)).await;
        let value = match step_value(response) {
            Ok(value) => value,
            Err(e) => {
                let _ = rollback(handler, tx_id).await;
                return Response::error(at_step(i, e));
            }
        };
        if step.require_rows && value.as_array().is_none_or(|rows| rows.is_empty()) {
            let _ = rollback(handler, tx_id).await;
            return Response::ok(serde_json::json!({"committed": false, "stopped_at": i}));
        }
        results.push(value);
    }
    match handle_commit(handler, tx_id).await {
        Response::Ok { .. } => {
            Response::ok(serde_json::json!({"committed": true, "results": results}))
        }
        other => other,
    }
}

/// A step's answer as a value: rows a read-only query sent already encoded
/// (shared with the cache, or copied from storage) are decoded.
fn step_value(response: Response) -> Result<serde_json::Value, DriverError> {
    match response {
        Response::Ok { data, .. } => Ok(data.unwrap_or(serde_json::Value::Null)),
        Response::Rows { data } => Ok(serde_json::Value::Array(data.0.as_ref().clone())),
        Response::RawRows { data } => rmp_serde::from_slice(&data.0)
            .map_err(|e| DriverError::ProtocolError(format!("rows: {e}"))),
        Response::Error { error } => Err(error),
        Response::Pong { .. } | Response::Batch { .. } => Err(DriverError::ProtocolError(
            "unexpected answer to a transaction step".to_string(),
        )),
    }
}

/// `e`, saying which step it came from.
fn at_step(i: usize, e: DriverError) -> DriverError {
    match e {
        DriverError::ConnectionError(m) => DriverError::ConnectionError(format!("step {i}: {m}")),
        DriverError::ProtocolError(m) => DriverError::ProtocolError(format!("step {i}: {m}")),
        DriverError::DatabaseError(m) => DriverError::DatabaseError(format!("step {i}: {m}")),
        DriverError::AuthError(m) => DriverError::AuthError(format!("step {i}: {m}")),
        DriverError::TransactionError(m) => DriverError::TransactionError(format!("step {i}: {m}")),
        DriverError::InvalidCommand(m) => DriverError::InvalidCommand(format!("step {i}: {m}")),
        other => other,
    }
}

/// A value on cache lines of its own.
#[repr(align(128))]
struct OwnCacheLines<T>(T);

/// Whether commits leave their async worker, decided from how many driver
/// connections have sent requests lately rather than from what runs at
/// this instant: a server where some commits stay and some leave does
/// worse than either (33,000 transfers per second at four clients all
/// staying, 31,000 all leaving, 25,000 mixed). Requests being executed
/// cannot be the measure: while commits stay, there are never more of them
/// than worker threads.
struct Handoff {
    /// The window being counted: 4 ms of the server's life, numbered from 1.
    window: AtomicU64,
    /// Connections that sent a request in it.
    seen: OwnCacheLines<AtomicUsize>,
    /// Connections per window, averaged over the last few, in 256ths.
    average: AtomicUsize,
    /// Read by every commit, written when the answer changes.
    leaving: OwnCacheLines<AtomicBool>,
    /// No more active connections than workers: read by every connection
    /// between two requests (see [`connections_are_few`]).
    few: OwnCacheLines<AtomicBool>,
}

static HANDOFF: Handoff = Handoff {
    window: AtomicU64::new(0),
    seen: OwnCacheLines(AtomicUsize::new(0)),
    average: AtomicUsize::new(0),
    leaving: OwnCacheLines(AtomicBool::new(false)),
    few: OwnCacheLines(AtomicBool::new(false)),
};

/// Whether the connections that sent requests lately are no more than the
/// async workers: each can then have a worker to itself.
pub(super) fn connections_are_few() -> bool {
    HANDOFF.few.0.load(Ordering::Relaxed)
}

/// Count the connection whose last counted window is `counted` as active
/// now. Called once per request; all but the first of a window in each
/// connection only read the clock.
pub(super) fn note_request(counted: &mut u64) {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let window = 1
        + (START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_micros() as u64
            >> 12);
    if *counted == window {
        return;
    }
    *counted = window;
    let workers = || tokio::runtime::Handle::try_current().map_or(1, |h| h.metrics().num_workers());
    HANDOFF.note(window, workers);
}

impl Handoff {
    /// One more connection is active in `window`. The first to say so of a
    /// new window closes the one before.
    fn note(&self, window: u64, workers: impl FnOnce() -> usize) {
        let current = self.window.load(Ordering::Relaxed);
        if current != window
            && self
                .window
                .compare_exchange(current, window, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            let active = self.seen.0.swap(0, Ordering::Relaxed);
            if current != 0 {
                self.close_window(active, workers());
            }
        }
        self.seen.0.fetch_add(1, Ordering::Relaxed);
    }

    /// A window ended with `active` connections, on a runtime of `workers`
    /// threads. Commits leave their worker from an average of more than
    /// two active connections per worker, until it is back under one and a
    /// half.
    fn close_window(&self, active: usize, workers: usize) -> bool {
        let old = self.average.load(Ordering::Relaxed);
        let average = old - old / 4 + active.min(1 << 20) * 64;
        self.average.store(average, Ordering::Relaxed);
        let few = average <= workers * 256;
        if few != self.few.0.load(Ordering::Relaxed) {
            self.few.0.store(few, Ordering::Relaxed);
        }
        let leaving = self.leaving.0.load(Ordering::Relaxed);
        let now = if leaving {
            average * 2 >= workers * 3 * 256
        } else {
            average > workers * 2 * 256
        };
        if now != leaving {
            self.leaving.0.store(now, Ordering::Relaxed);
        }
        now
    }
}

/// Run work that waits (a commit waits for its fsync) where it costs
/// least. On a busy server, off the async worker: `block_in_place` hands
/// the worker's other connections to another thread, so that they go on
/// (and their commits join this one's fsync) while it waits. On a quiet
/// one, in place: the hand-off wakes a thread per commit and the
/// connection's next request runs on another core, which at one client
/// was 14 of a transfer's 64 µs (13,300 transfers per second against
/// 19,400), and staying is no slower up to two active connections per
/// worker thread. The server runs on the multi-threaded runtime; anywhere
/// else (unit tests) the work runs as is.
fn off_the_worker<T>(work: impl FnOnce() -> T) -> T {
    let on_workers = tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
    if on_workers && HANDOFF.leaving.0.load(Ordering::Relaxed) {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

/// Names of the collections a transaction has written to so far.
fn touched_collections(
    handler: &DriverHandler,
    id: crate::transaction::TransactionId,
) -> Vec<String> {
    let Ok(manager) = handler.storage.transaction_manager() else {
        return Vec::new();
    };
    let Ok(tx) = manager.get(id) else {
        return Vec::new();
    };
    let tx = tx.read().unwrap();
    let mut names: Vec<String> = tx
        .operations
        .iter()
        .map(|op| op.collection().to_string())
        .collect();
    names.sort();
    names.dedup();
    names
}

pub fn handle_rollback_transaction(handler: &mut DriverHandler, tx_id: String) -> Response {
    match handler.transactions.remove(&tx_id) {
        Some(tx) => match handler.storage.rollback_transaction(tx) {
            Ok(_) => Response::ok_empty(),
            Err(e) => Response::error(DriverError::TransactionError(e.to_string())),
        },
        None => Response::error(DriverError::TransactionError(
            "Transaction not found".to_string(),
        )),
    }
}

/// Run one command inside an open transaction.
///
/// Single-document writes (`Insert`, `Update`, `Delete`) and queries that
/// write are staged: recorded on the transaction and applied at commit, so a
/// rollback discards them. A read-only query reads committed data. Anything
/// else is refused. It used to run the inner command outside the
/// transaction, which committed the write immediately and made `Rollback` a
/// no-op without saying so.
pub async fn handle_transaction_command(
    handler: &mut DriverHandler,
    tx_id: String,
    command: Box<Command>,
) -> Response {
    if let Some(remote) = handler.remote_transactions.get(&tx_id).cloned() {
        // A remote writer does not forward per-execution counters yet.
        handler.query_reads = None;
        return super::tx_remote::command(handler, remote, tx_id, *command).await;
    }
    let Some(&id) = handler.transactions.get(&tx_id) else {
        return Response::error(DriverError::TransactionError(
            "Transaction not found".to_string(),
        ));
    };

    match *command {
        Command::Insert {
            database,
            collection,
            key,
            mut document,
        } => {
            if let Some(k) = key {
                if let Some(obj) = document.as_object_mut() {
                    obj.insert("_key".to_string(), serde_json::json!(k));
                }
            }
            stage(
                handler,
                id,
                &database,
                &collection,
                |coll, tx, wal, locks| {
                    coll.insert_tx(tx, wal, locks, document)
                        .map(|doc| Some(doc.to_value()))
                },
            )
        }
        // `update_tx` always merges into the stored document, like `update`.
        Command::Update {
            database,
            collection,
            key,
            document,
            ..
        } => stage(
            handler,
            id,
            &database,
            &collection,
            |coll, tx, wal, locks| coll.update_tx(tx, wal, locks, &key, document).map(Some),
        ),
        Command::Delete {
            database,
            collection,
            key,
        } => stage(
            handler,
            id,
            &database,
            &collection,
            |coll, tx, wal, locks| coll.delete_tx(tx, wal, locks, &key).map(|_| None),
        ),
        // A query runs as it does through HTTP's `…/transaction/{tx}/query`:
        // it reads committed data, so it does not see this transaction's
        // staged writes, and the writes of one that mutates are staged on
        // the transaction instead of applied.
        Command::Query {
            database,
            sdbql,
            bind_vars,
            cache,
        } => {
            let prepared =
                match crate::sdbql::get_prepared_statement_cache().parse_if_needed(&sdbql) {
                    Ok(p) => p,
                    Err(e) => {
                        return Response::error(DriverError::DatabaseError(format!(
                            "Parse error: {}",
                            e
                        )))
                    }
                };
            let mutates = prepared.query.has_mutations();
            // A query that only reads still runs on the transaction when it
            // has something to see there (its own staged writes, by key) or
            // to record (the levels that track reads). Otherwise it is an
            // ordinary query.
            if !mutates && !reads_through_transaction(handler, id) {
                return Box::pin(handler.execute_command(Command::Query {
                    database,
                    sdbql,
                    bind_vars,
                    cache,
                }))
                .await;
            }
            stage_query(
                handler,
                id,
                database,
                prepared.query.clone(),
                bind_vars.unwrap_or_default(),
                mutates,
            )
            .await
        }
        _ => Response::error(DriverError::TransactionError(
            "only Insert, Update, Delete and Query can run inside a transaction".to_string(),
        )),
    }
}

/// Whether a read-only query has a reason to run on transaction `id`: the
/// transaction tracks its reads, or has staged writes the query may read.
fn reads_through_transaction(
    handler: &DriverHandler,
    id: crate::transaction::TransactionId,
) -> bool {
    let Ok(manager) = handler.storage.transaction_manager() else {
        return false;
    };
    let Ok(tx) = manager.get(id) else {
        return false;
    };
    let tx = tx.read().unwrap_or_else(|e| e.into_inner());
    tx.isolation_level.tracks_reads() || !tx.operations.is_empty()
}

/// Stage a query that writes on transaction `id`, as the HTTP transactional
/// query does: the executor records its writes on the transaction, they land
/// at commit, and an `UPDATE` computed from a document the query read is
/// refused with a conflict if that document changed since (card #796). The
/// rows it returns come back as for any query, so a client tells whether a
/// filtered write matched from them (`… UPDATE a … RETURN 1`).
async fn stage_query(
    handler: &DriverHandler,
    id: crate::transaction::TransactionId,
    database: String,
    query: std::sync::Arc<crate::sdbql::Query>,
    bind_vars: std::collections::HashMap<String, serde_json::Value>,
    mutates: bool,
) -> Response {
    // The dispatch check only required Read for a query.
    if mutates {
        if let Err(e) = crate::server::AuthorizationService::check_permission_raw(
            &handler.session_permissions,
            crate::server::PermissionAction::Write,
            Some(&database),
            handler.session_scoped_databases.as_deref(),
        ) {
            return Response::error(DriverError::AuthError(e.to_string()));
        }
    }
    if query.has_unstageable_writes() {
        return Response::error(DriverError::TransactionError(
            "streams, materialized views and state-changing functions cannot run inside a \
             transaction; they would apply immediately and survive a rollback"
                .to_string(),
        ));
    }
    let manager = match handler.storage.transaction_manager() {
        Ok(m) => m,
        Err(e) => return Response::error(DriverError::TransactionError(e.to_string())),
    };
    let writer = match manager.get(id) {
        Ok(tx) => crate::sdbql::executor::TxWriter::new(tx, &manager),
        Err(e) => return Response::error(DriverError::TransactionError(e.to_string())),
    };
    let principal = handler.query_principal(&database);
    let storage = handler.storage.clone();
    // A sharded collection waits on other nodes: never inline.
    let inline = is_point_statement(&query) && !names_sharded(handler, &database, &query);
    let coordinator = handler.shard_coordinator.clone();
    let reads = handler.query_reads.clone();
    let run = move || {
        let mut executor =
            crate::sdbql::QueryExecutor::with_database_and_bind_vars(&storage, database, bind_vars)
                .with_principal(principal)
                .with_timeout(std::time::Duration::from_secs(
                    super::query::QUERY_TIMEOUT_SECS,
                ));
        // A sharded collection is read from its shards, as outside a
        // transaction, or refused at the levels that track reads (card
        // #1073); writing one is refused (card #1072).
        if let Some(coordinator) = coordinator {
            executor = executor.with_shard_coordinator(coordinator);
        }
        executor
            .with_transaction(writer)
            .with_document_reads(reads)
            .execute(&query)
    };
    let outcome = if inline {
        run()
    } else {
        // Anything that may loop or scan: on the blocking pool, as for any
        // query.
        match tokio::task::spawn_blocking(run).await {
            Ok(outcome) => outcome,
            Err(e) => {
                return Response::error(DriverError::DatabaseError(format!(
                    "Task join error: {}",
                    e
                )))
            }
        }
    };
    match outcome {
        Ok(rows) => Response::ok(serde_json::Value::Array(rows)),
        Err(e) => Response::error(DriverError::TransactionError(e.to_string())),
    }
}

/// Whether the collection a point statement ([`is_point_statement`]) names
/// is sharded.
fn names_sharded(handler: &DriverHandler, database: &str, query: &crate::sdbql::Query) -> bool {
    use crate::sdbql::ast::BodyClause;
    let name = match query.body_clauses.first() {
        Some(BodyClause::Insert(insert)) => &insert.collection,
        Some(BodyClause::For(f)) => &f.collection,
        _ => return false,
    };
    handler
        .storage
        .get_database(database)
        .and_then(|db| db.get_collection(name))
        .is_ok_and(|coll| coll.get_shard_config().is_some_and(|c| c.num_shards > 0))
}

/// Whether a staged statement reaches documents only by key: `FOR d IN c
/// FILTER d._key == <constant or bind variable> [FILTER …] [LET …]` then one
/// `UPDATE` / `REPLACE` / `REMOVE`, or a single `INSERT`, with no heavy
/// expression anywhere. Staging one is a few microseconds of work, less
/// than the round trip to the blocking pool (two thread wake-ups), so it
/// runs inline, as point reads do in `handle_query`.
fn is_point_statement(query: &crate::sdbql::Query) -> bool {
    use crate::sdbql::ast::BodyClause;
    use crate::server::handlers::query::expression_is_heavy as heavy;
    if !query.set_operations.is_empty()
        || !query.join_clauses.is_empty()
        || query.with_clause.is_some()
        || query.window_clause.is_some()
        || query.let_clauses.iter().any(|l| heavy(&l.expression))
        || query
            .return_clause
            .as_ref()
            .is_some_and(|r| heavy(&r.expression))
    {
        return false;
    }
    match query.body_clauses.as_slice() {
        [BodyClause::Insert(insert)] => !heavy(&insert.document),
        [BodyClause::For(f), rest @ ..] => {
            if f.source_expression.is_some()
                || f.system_time.is_some()
                || f.valid_time.is_some()
                || f.source_variable
                    .as_ref()
                    .is_some_and(|s| s != &f.collection)
            {
                return false;
            }
            let Some((write, between)) = rest.split_last() else {
                return false;
            };
            let write_light = match write {
                BodyClause::Update(u) => !heavy(&u.selector) && !heavy(&u.changes),
                BodyClause::Remove(r) => !heavy(&r.selector),
                _ => false,
            };
            let mut keyed = false;
            let between_light = between.iter().all(|clause| match clause {
                BodyClause::Filter(filter) => {
                    keyed |= key_equality(&filter.expression, &f.variable);
                    !heavy(&filter.expression)
                }
                BodyClause::Let(l) => !heavy(&l.expression),
                _ => false,
            });
            write_light && between_light && keyed
        }
        _ => false,
    }
}

/// `var._key == <constant or bind variable>`, either way round, possibly
/// one side of an `AND`.
fn key_equality(e: &crate::sdbql::ast::Expression, var: &str) -> bool {
    use crate::sdbql::ast::{BinaryOperator, Expression};
    let is_key = |e: &Expression| {
        matches!(e, Expression::FieldAccess(base, field)
            if field == "_key" && matches!(base.as_ref(), Expression::Variable(v) if v == var))
    };
    let constant =
        |e: &Expression| matches!(e, Expression::BindVariable(_) | Expression::Literal(_));
    match e {
        Expression::BinaryOp {
            left,
            op: BinaryOperator::Equal,
            right,
        } => (is_key(left) && constant(right)) || (is_key(right) && constant(left)),
        Expression::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => key_equality(left, var) || key_equality(right, var),
        _ => false,
    }
}

/// Resolve the collection through the write getter (so the protection tiers
/// apply, as for a plain driver write) and hand it the transaction.
fn stage<F>(
    handler: &DriverHandler,
    id: crate::transaction::TransactionId,
    database: &str,
    collection: &str,
    op: F,
) -> Response
where
    F: FnOnce(
        &crate::storage::Collection,
        &mut crate::transaction::Transaction,
        &std::sync::Arc<crate::transaction::wal::WalWriter>,
        &std::sync::Arc<crate::transaction::lock_manager::LockManager>,
    ) -> crate::error::DbResult<Option<serde_json::Value>>,
{
    let coll = match handler.get_collection_for_write(database, collection) {
        Ok(c) => c,
        Err(e) => return Response::error(e),
    };
    let manager = match handler.storage.transaction_manager() {
        Ok(m) => m,
        Err(e) => return Response::error(DriverError::TransactionError(e.to_string())),
    };
    let tx_arc = match manager.get(id) {
        Ok(t) => t,
        Err(e) => return Response::error(DriverError::TransactionError(e.to_string())),
    };
    let mut tx = tx_arc.write().unwrap();
    match op(&coll, &mut tx, manager.wal(), manager.lock_manager()) {
        Ok(Some(value)) => Response::ok(value),
        Ok(None) => Response::ok_empty(),
        Err(e) => Response::error(DriverError::TransactionError(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    /// Commits stay on their worker while few connections are active,
    /// leave once there are lastingly more than two per worker thread, and
    /// come back only under one and a half: one busy window does not flip
    /// it, nor does a load at the edge make it alternate.
    #[test]
    fn commits_leave_their_worker_only_under_lasting_load() {
        use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
        let fresh = || super::Handoff {
            window: AtomicU64::new(0),
            seen: super::OwnCacheLines(AtomicUsize::new(0)),
            average: AtomicUsize::new(0),
            leaving: super::OwnCacheLines(AtomicBool::new(false)),
            few: super::OwnCacheLines(AtomicBool::new(false)),
        };
        let workers = 8;
        let settle = |h: &super::Handoff, active| {
            (0..100)
                .map(|_| h.close_window(active, workers))
                .last()
                .unwrap()
        };

        let h = fresh();
        for quiet in [0, 1, 8, 16] {
            assert!(!settle(&h, quiet), "{quiet} active");
        }
        // One busy window among quiet ones changes nothing.
        assert!(!settle(&h, 4));
        assert!(!h.close_window(40, workers));
        assert!(!settle(&h, 4));
        // Lasting load does, and not in its first window.
        assert!(!h.close_window(32, workers));
        assert!(settle(&h, 32));
        // Between the two thresholds it stays as it was, from either side.
        assert!(settle(&h, 14));
        assert!(!settle(&h, 11));
        assert!(!settle(&h, 14));
        assert!(settle(&h, 17));

        // Windows are counted as connections report in: each connection
        // once, and the first of a new window closes the last.
        let h = fresh();
        let mut window = 1;
        for _ in 0..50 {
            for _connection in 0..32 {
                h.note(window, || workers);
            }
            window += 1;
        }
        assert_eq!(h.seen.0.load(Ordering::Relaxed), 32);
        assert!(h.leaving.0.load(Ordering::Relaxed));
        for _ in 0..50 {
            h.note(window, || workers);
            window += 1;
        }
        assert!(!h.leaving.0.load(Ordering::Relaxed));
    }

    use super::*;
    use crate::driver::protocol::IsolationLevel;
    use crate::storage::StorageEngine;
    use serde_json::json;
    use std::sync::Arc;

    fn handler() -> (tempfile::TempDir, DriverHandler) {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
        engine.create_database("d".to_string()).unwrap();
        engine
            .get_database("d")
            .unwrap()
            .create_collection("c".to_string(), None)
            .unwrap();
        (tmp, DriverHandler::new(engine, None))
    }

    fn begin(h: &mut DriverHandler) -> String {
        match handle_begin_transaction(h, "d".to_string(), IsolationLevel::ReadCommitted) {
            Response::Ok {
                tx_id: Some(id), ..
            } => id,
            other => panic!("begin failed: {:?}", other),
        }
    }

    fn insert(key: &str) -> Box<Command> {
        Box::new(Command::Insert {
            database: "d".to_string(),
            collection: "c".to_string(),
            key: Some(key.to_string()),
            document: json!({"v": 1}),
        })
    }

    fn exists(h: &DriverHandler, key: &str) -> bool {
        h.get_collection("d", "c").unwrap().get(key).is_ok()
    }

    #[tokio::test]
    async fn rollback_discards_staged_insert() {
        let (_t, mut h) = handler();
        let tx = begin(&mut h);
        let r = handle_transaction_command(&mut h, tx.clone(), insert("k1")).await;
        assert!(matches!(r, Response::Ok { .. }), "{:?}", r);
        assert!(!exists(&h, "k1"), "staged write must not be visible yet");
        handle_rollback_transaction(&mut h, tx);
        assert!(!exists(&h, "k1"));
    }

    #[tokio::test]
    async fn commit_applies_staged_insert() {
        let (_t, mut h) = handler();
        let tx = begin(&mut h);
        handle_transaction_command(&mut h, tx.clone(), insert("k2")).await;
        let r = handle_commit_transaction(&mut h, tx);
        assert!(matches!(r, Response::Ok { .. }), "{:?}", r);
        assert!(exists(&h, "k2"));
    }

    #[tokio::test]
    async fn committed_transaction_records_version_history() {
        let (_t, mut h) = handler();
        h.get_collection("d", "c")
            .unwrap()
            .enable_versioning()
            .unwrap();
        let tx = begin(&mut h);
        handle_transaction_command(&mut h, tx.clone(), insert("k3")).await;
        let upd = Box::new(Command::Update {
            database: "d".to_string(),
            collection: "c".to_string(),
            key: "k3".to_string(),
            document: json!({"v": 2}),
            merge: true,
        });
        handle_transaction_command(&mut h, tx.clone(), upd).await;
        handle_commit_transaction(&mut h, tx);

        let coll = h.get_collection("d", "c").unwrap();
        let history = coll.doc_history("k3");
        assert_eq!(history.len(), 2, "{:?}", history);
        assert_eq!(history[0]["value"]["v"], json!(2));
        assert_eq!(history[1]["value"]["v"], json!(1));
    }

    /// A commit caps the history it added like a single write does (card
    /// #995): 121 versions of one key in one transaction keep the newest 100
    /// (SOLIDB_MAX_VERSIONS unset in CI).
    #[tokio::test]
    async fn a_commit_prunes_the_history_it_added() {
        let (_t, mut h) = handler();
        h.get_collection("d", "c")
            .unwrap()
            .enable_versioning()
            .unwrap();
        let tx = begin(&mut h);
        handle_transaction_command(&mut h, tx.clone(), insert("k4")).await;
        for v in 1..=120 {
            let upd = Box::new(Command::Update {
                database: "d".to_string(),
                collection: "c".to_string(),
                key: "k4".to_string(),
                document: json!({"v": v}),
                merge: true,
            });
            handle_transaction_command(&mut h, tx.clone(), upd).await;
        }
        handle_commit_transaction(&mut h, tx);

        let history = h.get_collection("d", "c").unwrap().doc_history("k4");
        assert_eq!(history.len(), 100);
        assert_eq!(history[0]["value"]["v"], json!(120), "the newest is kept");
    }

    fn query(sdbql: &str, binds: serde_json::Value) -> Box<Command> {
        Box::new(Command::Query {
            database: "d".to_string(),
            sdbql: sdbql.to_string(),
            bind_vars: serde_json::from_value(binds).unwrap(),
            cache: false,
        })
    }

    /// `Query` is dispatched through `execute_command`, which insists on a
    /// session.
    fn admin_session(h: &mut DriverHandler) {
        h.authenticated_db = Some("d".to_string());
        h.session_permissions
            .insert(crate::server::Permission::global_admin());
    }

    fn balance(h: &DriverHandler, key: &str) -> serde_json::Value {
        h.get_collection("d", "c")
            .unwrap()
            .get(key)
            .unwrap()
            .to_value()["n"]
            .clone()
    }

    /// The checks of `serializable` hold when the commits are written by
    /// the group committer: of two transactions that each counted the
    /// documents on call and took one off, the second is refused, nothing
    /// of it lands, and the collection's commit gate is free afterwards.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_grouped_commit_checks_what_its_transaction_read() {
        let (_t, mut h) = handler();
        admin_session(&mut h);
        let c = h.get_collection("d", "c").unwrap();
        for key in ["a", "b"] {
            c.insert(json!({"_key": key, "call": true})).unwrap();
        }
        let begin = |h: &mut DriverHandler| match handle_begin_transaction(
            h,
            "d".to_string(),
            IsolationLevel::Serializable,
        ) {
            Response::Ok {
                tx_id: Some(id), ..
            } => id,
            other => panic!("begin failed: {:?}", other),
        };
        let (t1, t2) = (begin(&mut h), begin(&mut h));
        for (tx, key) in [(&t1, "a"), (&t2, "b")] {
            let r = handle_transaction_command(
                &mut h,
                tx.clone(),
                query(
                    "FOR x IN c FILTER x.call == true COLLECT WITH COUNT INTO n RETURN n",
                    json!({}),
                ),
            )
            .await;
            assert!(
                matches!(&r, Response::Ok { data: Some(d), .. } if d == &json!([2])),
                "{:?}",
                r
            );
            let r = handle_transaction_command(
                &mut h,
                tx.clone(),
                query("UPDATE @k WITH {call: false} IN c", json!({"k": key})),
            )
            .await;
            assert!(!matches!(r, Response::Error { .. }), "{:?}", r);
        }
        let (t1, t2) = (
            h.transactions.remove(&t1).unwrap(),
            h.transactions.remove(&t2).unwrap(),
        );
        h.storage.commit_transaction_grouped(t1).await.unwrap();
        let refused = h.storage.commit_transaction_grouped(t2).await;
        assert!(
            matches!(refused, Err(crate::error::DbError::TransactionConflict(_))),
            "{:?}",
            refused
        );
        assert_eq!(c.get("a").unwrap().to_value()["call"], json!(false));
        assert_eq!(c.get("b").unwrap().to_value()["call"], json!(true));

        // The gate the refused commit held exclusively is free.
        let t3 = begin(&mut h);
        let r = handle_transaction_command(
            &mut h,
            t3.clone(),
            query("UPDATE 'b' WITH {call: false} IN c", json!({})),
        )
        .await;
        assert!(!matches!(r, Response::Error { .. }), "{:?}", r);
        let t3 = h.transactions.remove(&t3).unwrap();
        h.storage.commit_transaction_grouped(t3).await.unwrap();
        assert_eq!(c.get("b").unwrap().to_value()["call"], json!(false));
    }

    #[tokio::test]
    async fn query_in_transaction_reads_committed_data() {
        let (_t, mut h) = handler();
        admin_session(&mut h);
        let tx = begin(&mut h);
        let r =
            handle_transaction_command(&mut h, tx.clone(), query("FOR x IN c RETURN x", json!({})))
                .await;
        // Either `Ok` or the raw-rows fast path; what matters is it ran.
        assert!(!matches!(r, Response::Error { .. }), "{:?}", r);
        handle_commit_transaction(&mut h, tx);
    }

    /// A query that writes is staged: invisible until the commit, applied by
    /// it, and its rows say whether a filtered write matched.
    #[tokio::test]
    async fn a_query_that_writes_is_staged_until_the_commit() {
        let (_t, mut h) = handler();
        admin_session(&mut h);
        h.get_collection("d", "c")
            .unwrap()
            .insert(json!({"_key": "a", "n": 10}))
            .unwrap();
        let debit = "FOR x IN c FILTER x._key == @k FILTER x.n >= @v \
                     UPDATE x WITH {n: x.n - @v} IN c RETURN 1";
        let tx = begin(&mut h);
        let r =
            handle_transaction_command(&mut h, tx.clone(), query(debit, json!({"k": "a", "v": 4})))
                .await;
        assert!(
            matches!(&r, Response::Ok { data: Some(d), .. } if d == &json!([1])),
            "{:?}",
            r
        );
        // Too much: the FILTER drops the row, nothing is staged.
        let r = handle_transaction_command(
            &mut h,
            tx.clone(),
            query(debit, json!({"k": "a", "v": 99})),
        )
        .await;
        assert!(
            matches!(&r, Response::Ok { data: Some(d), .. } if d == &json!([])),
            "{:?}",
            r
        );
        let r = handle_transaction_command(
            &mut h,
            tx.clone(),
            query("INSERT {_key: 'ledger1', v: 4} INTO c", json!({})),
        )
        .await;
        assert!(!matches!(r, Response::Error { .. }), "{:?}", r);
        assert_eq!(balance(&h, "a"), json!(10), "staged, not applied");
        assert!(!exists(&h, "ledger1"));

        assert!(matches!(
            handle_commit_transaction(&mut h, tx),
            Response::Ok { .. }
        ));
        assert_eq!(balance(&h, "a"), json!(6));
        assert!(exists(&h, "ledger1"));
    }

    #[tokio::test]
    async fn a_rollback_discards_what_a_query_staged() {
        let (_t, mut h) = handler();
        admin_session(&mut h);
        let tx = begin(&mut h);
        let r = handle_transaction_command(
            &mut h,
            tx.clone(),
            query("INSERT {_key: 'q'} INTO c", json!({})),
        )
        .await;
        assert!(!matches!(r, Response::Error { .. }), "{:?}", r);
        assert!(matches!(
            handle_rollback_transaction(&mut h, tx),
            Response::Ok { .. }
        ));
        assert!(
            !exists(&h, "q"),
            "a rolled-back query must not have written"
        );
    }

    /// A query reads by key what its transaction staged, so an `UPDATE` it
    /// computes there builds on the staged write. A scan reads committed
    /// data, but an `UPDATE` computed from it over the staged version is
    /// evaluated again on that version (the transaction holds its lock):
    /// it builds on the staged write too, instead of overwriting it
    /// (card #796) or being refused (as up to 2.9.3).
    #[tokio::test]
    async fn an_update_builds_on_a_staged_write_read_by_key_or_by_a_scan() {
        let (_t, mut h) = handler();
        admin_session(&mut h);
        h.get_collection("d", "c")
            .unwrap()
            .insert(json!({"_key": "a", "n": 10}))
            .unwrap();
        let tx = begin(&mut h);
        let r = handle_transaction_command(
            &mut h,
            tx.clone(),
            Box::new(Command::Update {
                database: "d".to_string(),
                collection: "c".to_string(),
                key: "a".to_string(),
                document: json!({"n": 1}),
                merge: true,
            }),
        )
        .await;
        assert!(!matches!(r, Response::Error { .. }), "{:?}", r);
        let r = handle_transaction_command(
            &mut h,
            tx.clone(),
            query(
                "FOR x IN c FILTER x._key == 'a' UPDATE x WITH {n: x.n + 1} IN c RETURN NEW.n",
                json!({}),
            ),
        )
        .await;
        assert!(
            matches!(&r, Response::Ok { data: Some(d), .. } if d == &json!([2])),
            "{:?}",
            r
        );
        // A read-only query in the transaction sees it too.
        let r = handle_transaction_command(
            &mut h,
            tx.clone(),
            query("FOR x IN c FILTER x._key == 'a' RETURN x.n", json!({})),
        )
        .await;
        assert!(
            matches!(&r, Response::Ok { data: Some(d), .. } if d == &json!([2])),
            "{:?}",
            r
        );
        let r = handle_transaction_command(
            &mut h,
            tx.clone(),
            query(
                "FOR x IN c FILTER x.n >= 0 UPDATE x WITH {n: x.n + 1} IN c RETURN NEW.n",
                json!({}),
            ),
        )
        .await;
        assert!(
            matches!(&r, Response::Ok { data: Some(d), .. } if d == &json!([3])),
            "{:?}",
            r
        );
        assert_eq!(balance(&h, "a"), json!(10), "staged, not applied");
        assert!(matches!(
            handle_commit_transaction(&mut h, tx),
            Response::Ok { .. }
        ));
        assert_eq!(balance(&h, "a"), json!(3));
    }

    fn step(command: Command, require_rows: bool) -> crate::driver::protocol::TransactionStep {
        crate::driver::protocol::TransactionStep {
            command,
            require_rows,
        }
    }

    fn transfer(from: &str, to: &str, x: i64) -> Vec<crate::driver::protocol::TransactionStep> {
        let debit = "FOR a IN c FILTER a._key == @k FILTER a.n >= @x \
                     UPDATE a WITH {n: a.n - @x} IN c RETURN 1";
        let credit = "FOR a IN c FILTER a._key == @k UPDATE a WITH {n: a.n + @x} IN c RETURN 1";
        vec![
            step(*query(debit, json!({"k": from, "x": x})), true),
            step(*query(credit, json!({"k": to, "x": x})), true),
            step(*insert(&format!("ledger-{from}-{to}-{x}")), false),
        ]
    }

    async fn run(
        h: &mut DriverHandler,
        steps: Vec<crate::driver::protocol::TransactionStep>,
    ) -> Response {
        handle_run_transaction(h, "d".to_string(), IsolationLevel::ReadCommitted, steps).await
    }

    fn accounts(h: &DriverHandler) {
        let c = h.get_collection("d", "c").unwrap();
        c.insert(json!({"_key": "a", "n": 100})).unwrap();
        c.insert(json!({"_key": "b", "n": 0})).unwrap();
    }

    #[tokio::test]
    async fn a_run_transaction_commits_every_step() {
        let (_t, mut h) = handler();
        admin_session(&mut h);
        accounts(&h);
        let r = run(&mut h, transfer("a", "b", 30)).await;
        let Response::Ok { data: Some(d), .. } = &r else {
            panic!("{r:?}")
        };
        assert_eq!(d["committed"], json!(true), "{d}");
        assert_eq!(d["results"][0], json!([1]));
        assert_eq!(d["results"][1], json!([1]));
        assert_eq!(balance(&h, "a"), json!(70));
        assert_eq!(balance(&h, "b"), json!(30));
        assert!(exists(&h, "ledger-a-b-30"));
        assert!(h.transactions.is_empty(), "no transaction left open");
    }

    #[tokio::test]
    async fn a_required_step_that_matches_nothing_rolls_back() {
        let (_t, mut h) = handler();
        admin_session(&mut h);
        accounts(&h);
        // b holds 0: the debit matches nothing, the credit and the ledger
        // row are not applied.
        let r = run(&mut h, transfer("b", "a", 5)).await;
        let Response::Ok { data: Some(d), .. } = &r else {
            panic!("{r:?}")
        };
        assert_eq!(d, &json!({"committed": false, "stopped_at": 0}));
        assert_eq!(balance(&h, "a"), json!(100));
        assert!(!exists(&h, "ledger-b-a-5"));
        assert!(h.transactions.is_empty());
    }

    #[tokio::test]
    async fn a_failing_step_rolls_back_and_names_itself() {
        let (_t, mut h) = handler();
        admin_session(&mut h);
        accounts(&h);
        // Updating a document that does not exist fails as it is staged,
        // at step 3.
        let mut steps = transfer("a", "b", 10);
        steps.push(step(
            Command::Update {
                database: "d".to_string(),
                collection: "c".to_string(),
                key: "missing".to_string(),
                document: json!({"n": 1}),
                merge: true,
            },
            false,
        ));
        let r = run(&mut h, steps).await;
        assert!(
            matches!(&r, Response::Error { error } if error.to_string().contains("step 3")),
            "{r:?}"
        );
        // Inserting a key that exists is refused by the commit.
        let mut steps = transfer("a", "b", 10);
        steps.push(step(*insert("a"), false));
        let r = run(&mut h, steps).await;
        assert!(matches!(r, Response::Error { .. }), "{r:?}");
        // Neither left anything behind.
        assert_eq!(balance(&h, "a"), json!(100));
        assert_eq!(balance(&h, "b"), json!(0));
        assert!(!exists(&h, "ledger-a-b-10"));
        assert!(h.transactions.is_empty());
    }

    #[tokio::test]
    async fn a_run_transaction_stays_in_its_database_and_needs_write() {
        let (_t, mut h) = handler();
        admin_session(&mut h);
        accounts(&h);
        let elsewhere = vec![step(
            Command::Insert {
                database: "other".to_string(),
                collection: "c".to_string(),
                key: Some("x".to_string()),
                document: json!({}),
            },
            false,
        )];
        let r = run(&mut h, elsewhere).await;
        assert!(matches!(r, Response::Error { .. }), "{r:?}");

        let (_t2, mut reader) = handler();
        reader.authenticated_db = Some("d".to_string());
        reader
            .session_permissions
            .insert(crate::server::Permission::database_permission(
                crate::server::PermissionAction::Read,
                "d",
            ));
        accounts(&reader);
        let r = run(&mut reader, transfer("a", "b", 1)).await;
        assert!(matches!(r, Response::Error { .. }), "{r:?}");
        assert_eq!(balance(&reader, "a"), json!(100));
        assert!(reader.transactions.is_empty());
    }

    /// `RETURN OLD` and `RETURN NEW` of a staged update: OLD is the document
    /// the query read, NEW the staged one.
    #[tokio::test]
    async fn a_staged_update_returns_old_and_new() {
        let (_t, mut h) = handler();
        admin_session(&mut h);
        h.get_collection("d", "c")
            .unwrap()
            .insert(json!({"_key": "a", "n": 10}))
            .unwrap();
        let tx = begin(&mut h);
        let r = handle_transaction_command(
            &mut h,
            tx.clone(),
            query(
                "FOR x IN c FILTER x._key == @k UPDATE x WITH {n: x.n + 1} IN c \
                 RETURN [OLD.n, NEW.n]",
                json!({"k": "a"}),
            ),
        )
        .await;
        assert!(
            matches!(&r, Response::Ok { data: Some(d), .. } if d == &json!([[10, 11]])),
            "{r:?}"
        );
        handle_commit_transaction(&mut h, tx);
        assert_eq!(balance(&h, "a"), json!(11));
    }

    #[test]
    fn point_statements_are_recognised() {
        let point = |q: &str| is_point_statement(&crate::sdbql::parse(q).unwrap());
        assert!(point(
            "FOR a IN c FILTER a._key == @k FILTER a.n >= @x UPDATE a WITH {n: a.n - @x} IN c RETURN 1"
        ));
        assert!(point("FOR a IN c FILTER 'x' == a._key REMOVE a IN c"));
        assert!(point("INSERT {_key: @id, n: 1} INTO c"));
        // A scan, a range, or a loop: the blocking pool.
        assert!(!point(
            "FOR a IN c FILTER a.n > 3 UPDATE a WITH {n: 0} IN c"
        ));
        assert!(!point("FOR a IN c UPDATE a WITH {n: 0} IN c"));
        assert!(!point("FOR i IN 1..10 INSERT {i} INTO c"));
        assert!(!point(
            "FOR a IN c FILTER a._key == a.other UPDATE a WITH {n: 0} IN c"
        ));
    }

    #[tokio::test]
    async fn a_query_that_writes_needs_write_permission() {
        let (_t, mut h) = handler();
        h.authenticated_db = Some("d".to_string());
        h.session_permissions
            .insert(crate::server::Permission::database_permission(
                crate::server::PermissionAction::Read,
                "d",
            ));
        let tx = begin(&mut h);
        let r = handle_transaction_command(
            &mut h,
            tx.clone(),
            query("INSERT {_key: 'q'} INTO c", json!({})),
        )
        .await;
        assert!(matches!(r, Response::Error { .. }), "{:?}", r);
        handle_commit_transaction(&mut h, tx);
        assert!(!exists(&h, "q"));
    }

    #[tokio::test]
    async fn unique_indexes_are_enforced_inside_a_transaction() {
        let (_t, mut h) = handler();
        h.get_collection("d", "c")
            .unwrap()
            .create_index(
                "uniq".to_string(),
                vec!["email".to_string()],
                crate::storage::index::IndexType::Persistent,
                true,
            )
            .unwrap();
        let with_email = |key: &str| {
            Box::new(Command::Insert {
                database: "d".to_string(),
                collection: "c".to_string(),
                key: Some(key.to_string()),
                document: json!({"email": "same@example.com"}),
            })
        };
        let tx = begin(&mut h);
        handle_transaction_command(&mut h, tx.clone(), with_email("u1")).await;
        let second = handle_transaction_command(&mut h, tx.clone(), with_email("u2")).await;
        let commit = handle_commit_transaction(&mut h, tx);

        // Either the second insert or the commit must refuse it, and never
        // both documents may land.
        let refused =
            matches!(second, Response::Error { .. }) || matches!(commit, Response::Error { .. });
        assert!(refused, "second={:?} commit={:?}", second, commit);
        assert!(
            !(exists(&h, "u1") && exists(&h, "u2")),
            "duplicate unique value stored"
        );
    }

    #[tokio::test]
    async fn unsupported_inner_command_is_refused() {
        let (_t, mut h) = handler();
        let tx = begin(&mut h);
        let cmd = Box::new(Command::Get {
            database: "d".to_string(),
            collection: "c".to_string(),
            key: "x".to_string(),
        });
        let r = handle_transaction_command(&mut h, tx, cmd).await;
        assert!(matches!(r, Response::Error { .. }), "{:?}", r);
    }
}
