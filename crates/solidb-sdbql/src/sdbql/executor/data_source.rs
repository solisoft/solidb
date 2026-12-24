//! Data source operations for SDBQL executor.
//!
//! This module contains data retrieval logic:
//! - get_for_source_docs: Get documents for FOR clause source
//! - scatter_gather_docs: Scatter-gather for sharded collections
//! - get_collection: Collection lookup with database context

use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;

use super::types::Context;
use super::{to_bool, QueryExecutor};
use crate::error::{DbError, DbResult};
use crate::sdbql::ast::{ForClause, GraphTraversalClause};
#[cfg(not(target_arch = "wasm32"))]
use crate::storage::http_client::get_blocking_http_client;

/// A collection's row policy compiled for one principal (see
/// [`QueryExecutor::row_policy_gate`]).
pub(super) struct RowPolicyGate {
    /// `None` when the stored predicate does not parse: deny every row.
    expr: Option<crate::sdbql::ast::Expression>,
    binding: String,
    user: String,
}

impl<'a> QueryExecutor<'a> {
    /// A collection the query reads. In a transaction that tracks its reads
    /// the handle records them (`keyspace::ReadTracker`).
    pub(super) fn get_collection(&self, name: &str) -> DbResult<crate::storage::Collection> {
        let mut collection = self.get_collection_untracked(name)?;
        if let Some(reads) = self.tx_writer.as_ref().and_then(|tw| tw.reads.as_ref()) {
            collection = reads.track(&collection);
        }
        if let Some(reads) = &self.document_reads {
            // Check before even a failed point lookup. Otherwise a
            // hidden key and an absent key could be distinguished.
            if self.row_policy_gate_for(&collection, name).is_some() {
                reads.unavailable();
            } else {
                collection.set_document_reads(reads.clone());
            }
        }
        Ok(collection)
    }

    /// A read the transaction's read tracking cannot see (`what`) is refused
    /// at the levels that promise it is checked, rather than left unchecked.
    pub(super) fn refuse_untracked_read(&self, what: &str) -> DbResult<()> {
        self.unmeasured_read();
        match self.tx_writer.as_ref().and_then(|tw| tw.reads.as_ref()) {
            Some(_) => Err(DbError::OperationNotSupported(format!(
                "reading {} is not supported in a transaction at repeatable_read or \
                 serializable; use read_committed",
                what
            ))),
            None => Ok(()),
        }
    }

    /// A transaction that tracks its reads is about to read the columnar
    /// collection `name`: hold it to the range rule on the collection that
    /// backs it, whose write generation every columnar write moves
    /// (`ColumnarCollection::wrote_on_release`). Called before the read.
    /// Such a read used to be refused (card #894).
    pub(super) fn note_columnar_read(
        &self,
        database: &crate::storage::Database,
        name: &str,
    ) -> DbResult<()> {
        self.unmeasured_read();
        let Some(reads) = self.tx_writer.as_ref().and_then(|tw| tw.reads.as_ref()) else {
            return Ok(());
        };
        let backing = database.system_collection(&format!("_columnar_{name}"))?;
        reads.track(&backing).note_range_read();
        Ok(())
    }

    fn get_collection_untracked(&self, name: &str) -> DbResult<crate::storage::Collection> {
        // Credential collections (`_env`, `_admins`, `_api_keys`) are ordinary
        // column families, so without this a `FOR d IN _env RETURN d` hands
        // provider API keys to anyone with Read on the database. Server-side
        // readers of these collections use the storage API directly and do not
        // come through here. See tasks/review/SEC-176.
        if crate::storage::is_protected_collection(name) {
            return Err(crate::storage::protected_collection_error(name));
        }

        // If we have a database context, get collection through the database
        // This ensures we use the same cached Collection instances as the handlers
        if let Some(ref db_name) = self.database {
            let database = self.storage.get_database(db_name)?;
            database.get_collection(name)
        } else {
            // No database context - fall back to legacy storage method
            self.storage.get_collection(name)
        }
    }

    /// Whether `name` is a collection the query could read (document or
    /// columnar), or a protected one: what `FOR x IN name` may mean besides
    /// a variable of the row. Asked of storage once per query and name.
    pub(super) fn names_a_collection(&self, name: &str) -> bool {
        if let Some(&known) = self.caches.collection_names.lock().get(name) {
            return known;
        }
        let known = crate::storage::is_protected_collection(name)
            || self.get_collection_untracked(name).is_ok()
            || self.columnar_database(name).is_some();
        self.caches
            .collection_names
            .lock()
            .insert(name.to_string(), known);
        known
    }

    /// Resolve a collection a query is about to *write* to.
    ///
    /// Adds the write-only tier to [`Self::get_collection`]'s guard: `FOR d IN
    /// _scripts RETURN d` stays a documented read, but `INSERT {...} INTO
    /// _scripts` is how a principal with Write installed Lua that the service
    /// router then executed, and `INSERT ... INTO _views` is how a `REFRESH`
    /// was pointed at another tenant's collection.
    pub(super) fn get_collection_for_write(
        &self,
        name: &str,
    ) -> DbResult<crate::storage::Collection> {
        crate::storage::check_write_access(name, self.write_actor())?;
        // A columnar collection is no document collection: say so, where
        // the name used to be reported as not found.
        if self.columnar_database(name).is_some() {
            return Err(DbError::OperationNotSupported(format!(
                "'{name}' is a columnar collection: SDBQL can INSERT into it, but not UPDATE, \
                 UPSERT or REMOVE (rows are deleted with POST …/columnar/{name}/delete)"
            )));
        }
        // Not the tracked handle: what a write reads on its way (a unique
        // value, the document it replaces) is checked by the commit itself.
        let collection = self.get_collection_untracked(name)?;
        // In a transaction, a sharded write would go to the owning nodes at
        // once, outside the transaction, or be staged here where no read
        // looks (card #1072): refused, as the transactional writes are.
        if self.tx_writer.is_some()
            && collection
                .get_shard_config()
                .is_some_and(|config| config.num_shards > 0)
        {
            return Err(DbError::OperationNotSupported(format!(
                "collection '{name}' is sharded: a transaction commits on one node and \
                 cannot write a sharded collection; write it outside the transaction"
            )));
        }
        Ok(collection)
    }

    /// The query's database, when `name` is one of its columnar collections.
    pub(super) fn columnar_database(&self, name: &str) -> Option<crate::storage::Database> {
        let database = self.storage.get_database(self.database.as_deref()?).ok()?;
        self.is_columnar(&database, name).then_some(database)
    }

    /// `INSERT … INTO` a columnar collection: the document of every row,
    /// inserted in one call (checked against the schema, sealed as blocks
    /// when there are enough, logged for the peers). `None` when the
    /// target is not columnar.
    pub(super) fn insert_into_columnar(
        &self,
        clause: &crate::sdbql::ast::InsertClause,
        rows: &[Context],
    ) -> DbResult<Option<usize>> {
        let Some(database) = self.columnar_database(&clause.collection) else {
            return Ok(None);
        };
        crate::storage::check_write_access(&clause.collection, self.write_actor())?;
        if self.tx_writer.is_some() {
            return Err(DbError::OperationNotSupported(
                "inserting into a columnar collection is not supported in a transaction"
                    .to_string(),
            ));
        }
        if clause.options != crate::sdbql::ast::MutationOptions::default()
            || clause.binds_new
            || clause.binds_old
        {
            return Err(DbError::OperationNotSupported(
                "INSERT INTO a columnar collection takes no OPTIONS and binds no NEW or OLD"
                    .to_string(),
            ));
        }
        let documents = rows
            .iter()
            .map(|ctx| self.evaluate_expr_with_context(&clause.document, ctx))
            .collect::<DbResult<Vec<Value>>>()?;
        // A sharded collection's rows go to its shards (card #899).
        let sharded = crate::storage::ColumnarCollection::load(
            clause.collection.clone(),
            &database.name,
            database.db_arc(),
        )
        .is_ok_and(|col| col.sharding().is_some());
        if sharded {
            let ids = crate::sharding::columnar::insert(
                self.shard_coordinator.as_deref(),
                &database,
                &clause.collection,
                documents,
            )?;
            return Ok(Some(ids.len()));
        }
        let inserted = crate::sync::columnar::insert(
            &database,
            self.replication,
            &clause.collection,
            documents,
        )?;
        Ok(Some(inserted.len()))
    }

    /// Who this executor writes as: the principal a client handler attached,
    /// or the server itself when none was (queue worker, triggers, tests).
    pub(super) fn write_actor(&self) -> crate::storage::WriteActor {
        match &self.principal {
            Some(p) => crate::storage::WriteActor::client(p.can_admin || p.admin_of_database),
            None => crate::storage::WriteActor::Server,
        }
    }

    /// Resolve a fully-qualified `{database}:{collection}` name supplied by a
    /// query (only `DOCUMENT()` accepts this form).
    ///
    /// SEC-178: the qualified form resolves **only inside the executor's own
    /// database**. Collections are column families named `"{db}:{collection}"`,
    /// so handing a caller-supplied qualified name to the storage engine opened
    /// any column family on the instance by name — a read-only key scoped to one
    /// database could read every other tenant's documents, plus
    /// `_system:_admins` password hashes, via
    /// `DOCUMENT("victim:secrets/k1")`. Per-database authorization is enforced
    /// once, against the `{db}` path parameter, and `DOCUMENT()` never touches
    /// that parameter.
    ///
    /// This is fixed by removing the cross-database capability rather than by
    /// permission-checking it: the executor holds no `Claims` to check a second
    /// database against, and nothing needs the capability.
    ///
    /// A foreign database is reported as `CollectionNotFound` on the name as
    /// given — deliberately the same answer as a genuinely absent collection, so
    /// the error cannot be used to probe which databases exist.
    pub(super) fn qualified_collection(&self, name: &str) -> DbResult<crate::storage::Collection> {
        let Some((database, collection)) = name.split_once(':') else {
            // Callers only reach here when the name contains ':'.
            return Err(DbError::CollectionNotFound(name.to_string()));
        };

        // An executor with no database context has nothing to authorize
        // against, so the qualified form is unusable there too.
        if self.database.as_deref() != Some(database) {
            return Err(DbError::CollectionNotFound(name.to_string()));
        }

        // Resolve the bare name through the ordinary context path, which
        // applies the credential-collection guard and reuses the handlers'
        // cached `Collection` instances.
        self.get_collection(collection)
    }

    /// Read rows from a columnar collection as a FOR source.
    ///
    /// Returns `Ok(None)` when `name` is not a columnar collection, so the
    /// caller falls through to the ordinary document path.
    ///
    /// Every column is materialised. A narrower read is possible — the storage
    /// layer supports column pruning via `read_columns` and index-aware chunk
    /// skipping via `scan_filtered` — but the projection and filter live in
    /// clauses this function cannot see. Pushing them down is the obvious next
    /// step and is what turns this from "columnar is queryable" into "columnar
    /// is fast to query".
    pub fn columnar_source_rows(
        &self,
        name: &str,
        limit: Option<usize>,
    ) -> DbResult<Option<Vec<Value>>> {
        let Some(columnar) = self.columnar_source(name)? else {
            return Ok(None);
        };
        let meta = columnar.metadata()?;
        let column_names: Vec<&str> = meta.columns.iter().map(|c| c.name.as_str()).collect();
        // Stops at the limit: every row used to be built and the rest
        // thrown away.
        Ok(Some(columnar.read_columns_limited(&column_names, limit)?))
    }

    /// The columnar collection `name` when a `FOR` reads one, with the
    /// guards every read of it goes through.
    pub fn columnar_source(
        &self,
        name: &str,
    ) -> DbResult<Option<crate::storage::ColumnarCollection>> {
        // This runs before the document path's guard, so keep the invariant
        // uniform: a credential name is never served from a query, whatever
        // storage layout happens to sit behind it. (A columnar collection
        // named `_env` is a different column family from the real `_env`, so
        // this shadows rather than leaks — but the shadow is confusing.)
        if crate::storage::is_protected_collection(name) {
            return Err(crate::storage::protected_collection_error(name));
        }
        let Some(ref db_name) = self.database else {
            return Ok(None);
        };
        let Ok(database) = self.storage.get_database(db_name) else {
            return Ok(None);
        };
        if !self.is_columnar(&database, name) {
            return Ok(None);
        }
        self.note_columnar_read(&database, name)?;

        Ok(Some(self.open_columnar(name, db_name, &database)?))
    }

    /// Try to optimize columnar aggregation queries
    /// Pattern: FOR x IN columnar_collection COLLECT AGGREGATE sum = SUM(x.field) RETURN ...
    /// Remember that the scan behind `for_clause` only needs `fields`.
    pub(super) fn record_scan_projection(&self, for_clause: &ForClause, fields: Vec<String>) {
        self.caches.scan_projections.lock().insert(
            for_clause as *const ForClause as usize,
            (for_clause.collection.clone(), fields.into()),
        );
    }

    /// Remember that the documents `for_clause` scans are read only through
    /// `paths` (`projection::scan_paths`), under the address two past the
    /// clause's (the address one past is a traversal's edges).
    pub(super) fn record_scan_paths(
        &self,
        for_clause: &ForClause,
        paths: crate::storage::raw_rows::RowProjection,
    ) {
        self.caches.scan_projections.lock().insert(
            for_clause as *const ForClause as usize + 2,
            (format!("{}#paths", for_clause.collection), paths),
        );
    }

    /// What decodes `for_clause`'s documents reads of them: its paths when
    /// some were recorded, its fields otherwise.
    pub(super) fn scan_decode_projection_for(
        &self,
        for_clause: &ForClause,
    ) -> Option<crate::storage::raw_rows::RowProjection> {
        let map = self.caches.scan_projections.lock();
        let id = for_clause as *const ForClause as usize;
        map.get(&(id + 2))
            .filter(|(collection, _)| {
                collection.strip_suffix("#paths") == Some(for_clause.collection.as_str())
            })
            .or_else(|| {
                map.get(&id)
                    .filter(|(collection, _)| collection == &for_clause.collection)
            })
            .map(|(_, projection)| projection.clone())
    }

    /// Remember that the vertices of `traversal` are read only through
    /// `fields`.
    pub(super) fn record_traversal_projection(
        &self,
        traversal: &GraphTraversalClause,
        fields: Vec<String>,
    ) {
        self.caches.scan_projections.lock().insert(
            traversal as *const GraphTraversalClause as usize,
            (traversal.edge_collection.clone(), fields.into()),
        );
    }

    /// The same for its edges, under the address next to the clause's.
    pub(super) fn record_traversal_edge_projection(
        &self,
        traversal: &GraphTraversalClause,
        fields: Vec<String>,
    ) {
        self.caches.scan_projections.lock().insert(
            traversal as *const GraphTraversalClause as usize + 1,
            (format!("{}#edge", traversal.edge_collection), fields.into()),
        );
    }

    /// The fields recorded for `traversal`'s edges, if any.
    pub(super) fn traversal_edge_projection_for(
        &self,
        traversal: &GraphTraversalClause,
    ) -> Option<std::sync::Arc<[String]>> {
        self.caches
            .scan_projections
            .lock()
            .get(&(traversal as *const GraphTraversalClause as usize + 1))
            .filter(|(collection, _)| {
                collection.strip_suffix("#edge") == Some(traversal.edge_collection.as_str())
            })
            .map(|(_, projection)| projection.fields.clone())
    }

    /// The fields recorded for `traversal`'s vertices, if any.
    pub(super) fn traversal_projection_for(
        &self,
        traversal: &GraphTraversalClause,
    ) -> Option<std::sync::Arc<[String]>> {
        self.caches
            .scan_projections
            .lock()
            .get(&(traversal as *const GraphTraversalClause as usize))
            .filter(|(collection, _)| collection == &traversal.edge_collection)
            .map(|(_, projection)| projection.fields.clone())
    }

    /// The fields recorded for `for_clause`'s scan, if any; the hash probe
    /// reads its documents with the same projection.
    pub(super) fn scan_projection_for(
        &self,
        for_clause: &ForClause,
    ) -> Option<std::sync::Arc<[String]>> {
        self.caches
            .scan_projections
            .lock()
            .get(&(for_clause as *const ForClause as usize))
            .filter(|(collection, _)| collection == &for_clause.collection)
            .map(|(_, projection)| projection.fields.clone())
    }

    pub(super) fn get_for_source_docs(
        &self,
        for_clause: &ForClause,
        ctx: &Context,
        limit: Option<usize>,
    ) -> DbResult<Vec<Value>> {
        // Check if source is an expression (e.g., range 1..5)
        if let Some(expr) = &for_clause.source_expression {
            let value = self.evaluate_expr_with_context(expr, ctx)?;
            return match value {
                Value::Array(arr) => {
                    if let Some(n) = limit {
                        Ok(arr.into_iter().take(n).collect())
                    } else {
                        Ok(arr)
                    }
                }
                other => Ok(vec![other]),
            };
        }

        let source_name = for_clause
            .source_variable
            .as_ref()
            .unwrap_or(&for_clause.collection);

        tracing::debug!(
            "get_for_source_docs: source_name='{}', collection='{}'",
            source_name,
            for_clause.collection
        );

        // Check if source is a LET variable in current context
        if let Some(value) = ctx.get(source_name) {
            tracing::debug!("Found source '{}' in context: {:?}", source_name, value);
            return match value {
                Value::Array(arr) => {
                    tracing::debug!("Returning {} items from array", arr.len());
                    if let Some(n) = limit {
                        Ok(arr.iter().take(n).cloned().collect())
                    } else {
                        Ok(arr.clone())
                    }
                }
                other => Ok(vec![other.clone()]),
            };
        } else {
            tracing::debug!(
                "Source '{}' NOT found in context, checking if it's a collection",
                source_name
            );
        }

        // Columnar collections are a separate storage layout, not documents, so
        // the document scan below finds nothing under the `doc:` prefix and
        // `get_collection` reports CollectionNotFound. Before this, a columnar
        // collection was only reachable from SDBQL through one hard-coded
        // shape (`FOR x IN c COLLECT AGGREGATE ...`); adding a FILTER, SORT or
        // LIMIT made the same collection appear not to exist.
        // Neither layout below keeps version history (`docv:` lives in a
        // document collection's own keyspace), so a historical scan of one
        // must fail, not answer with today's rows (card #994).
        if for_clause.system_time.is_some()
            && self.columnar_source(&for_clause.collection)?.is_some()
        {
            return Err(Self::no_history_error(
                &for_clause.collection,
                "a columnar collection",
            ));
        }
        // VALID_TIME filters the rows, so the LIMIT waits for it.
        let columnar_limit = if for_clause.valid_time.is_some() {
            None
        } else {
            limit
        };
        if let Some(rows) = self.columnar_source_rows(&for_clause.collection, columnar_limit)? {
            let mut rows = self.apply_valid_time(for_clause, rows, ctx)?;
            if let Some(n) = limit {
                rows.truncate(n);
            }
            return Ok(rows);
        }

        // Search views (`CREATE_VIEW`) are aliases onto a backing collection.
        let source_coll =
            if let Some(backing) = self.resolve_search_view_collection(&for_clause.collection)? {
                backing
            } else {
                for_clause.collection.clone()
            };

        // Otherwise it's a collection - use scan with limit for optimization
        let collection = self.get_collection(&source_coll)?;

        // Use scatter-gather for sharded collections to get data from all nodes
        if let Some(shard_config) = collection.get_shard_config() {
            if shard_config.num_shards > 0 {
                if let Some(ref coordinator) = self.shard_coordinator {
                    tracing::debug!(
                        "[SDBQL] Using scatter-gather for sharded collection {} ({} shards)",
                        for_clause.collection,
                        shard_config.num_shards
                    );
                    // AS OF reads each shard's history (card #1002).
                    if let Some(ts_expr) = &for_clause.system_time {
                        let ts_val = self.evaluate_expr_with_context(ts_expr, ctx)?;
                        let micros = super::evaluate::as_of_micros(&ts_val)?;
                        let docs = self.collection_as_of(&source_coll, micros)?;
                        let docs = self.apply_valid_time(for_clause, docs, ctx)?;
                        let mut docs = self.apply_row_policy(&for_clause.collection, docs, ctx);
                        if let Some(n) = limit {
                            docs.truncate(n);
                        }
                        return Ok(docs);
                    }
                    // Audit H2: the gathered rows are filtered like a local
                    // scan. A LIMIT is applied after the filters, not pushed
                    // to the shards, or VALID_TIME and the row policy would
                    // under-fill it.
                    if !self.row_policy_applies(&for_clause.collection)
                        && for_clause.valid_time.is_none()
                    {
                        return self.scatter_gather_docs(&source_coll, coordinator, limit);
                    }
                    let docs = self.scatter_gather_docs(&source_coll, coordinator, None)?;
                    let docs = self.apply_valid_time(for_clause, docs, ctx)?;
                    let mut docs = self.apply_row_policy(&for_clause.collection, docs, ctx);
                    if let Some(n) = limit {
                        docs.truncate(n);
                    }
                    return Ok(docs);
                }
            }
        }

        // Every branch below scans the local collection (a pushed-down LIMIT
        // may stop it early).
        self.caches.count_collection_scan();
        let filtered =
            for_clause.valid_time.is_some() || self.row_policy_applies(&for_clause.collection);

        if let Some(ts_expr) = &for_clause.system_time {
            let ts_val = self.evaluate_expr_with_context(ts_expr, ctx)?;
            let micros = super::evaluate::as_of_micros(&ts_val)?;
            // Version history is stored under docv:, outside current rows.
            self.unmeasured_read();
            let mut docs = collection.scan_as_of(micros)?;
            if !filtered {
                if let Some(n) = limit {
                    docs.truncate(n);
                }
            }
            let docs = self.apply_valid_time(for_clause, docs, ctx)?;
            let mut docs = self.apply_row_policy(&for_clause.collection, docs, ctx);
            if let Some(n) = limit {
                docs.truncate(n);
            }
            return Ok(docs);
        }

        // Local scan - for non-sharded collections or when no coordinator.
        // Use `scan_values` to skip the intermediate `Document` allocation and
        // go straight from the stored bytes to a `serde_json::Value`. This
        // is materially faster on large collections (no extra struct
        // construction or re-merging of metadata).
        //
        // The row ceiling is checked once the FOR has built its rows, which
        // is too late for a scan that materialises the whole collection into
        // a Vec first: `FOR d IN huge COLLECT ...` reached the OOM killer
        // before it reached `check_budget`. Stop the scan one past the ceiling
        // instead — the check that follows fails exactly as it would have on
        // the full scan, just without holding it. Only the plain path can do
        // this: valid-time and row-policy filtering happen after the scan, and
        // a capped scan would under-fill them.
        // A transaction that wrote to the collection reads its own writes:
        // the whole scan with them laid over it, then the filters and the
        // LIMIT, which cannot be pushed under the overlay.
        if self.tx_wrote(&source_coll) {
            let cap = self.max_intermediate_rows.saturating_add(1);
            let docs = self.overlay_staged(&collection, collection.scan_values(Some(cap)));
            let docs = self.apply_valid_time(for_clause, docs, ctx)?;
            let mut docs = self.apply_row_policy(&for_clause.collection, docs, ctx);
            if let Some(n) = limit {
                docs.truncate(n);
            }
            return Ok(docs);
        }
        if !filtered {
            let cap = self.max_intermediate_rows.saturating_add(1);
            let limit = Some(limit.map_or(cap, |n| n.min(cap)));
            if let Some(fields) = self.scan_decode_projection_for(for_clause) {
                return Ok(collection.scan_decoded(limit, fields.decoder()));
            }
            return Ok(collection.scan_values(limit));
        }
        // Filtered: the LIMIT applies to what survives the filters, so it
        // cannot be pushed into the scan.
        let docs = collection.scan_values(None);
        let docs = self.apply_valid_time(for_clause, docs, ctx)?;
        let mut docs = self.apply_row_policy(&for_clause.collection, docs, ctx);
        if let Some(n) = limit {
            docs.truncate(n);
        }
        Ok(docs)
    }

    /// `SYSTEM_TIME AS OF` on a collection whose layout keeps no version
    /// history.
    fn no_history_error(collection: &str, layout: &str) -> DbError {
        DbError::OperationNotSupported(format!(
            "SYSTEM_TIME AS OF is not supported on '{collection}': {layout} keeps no version history"
        ))
    }

    fn apply_valid_time(
        &self,
        for_clause: &ForClause,
        docs: Vec<Value>,
        ctx: &Context,
    ) -> DbResult<Vec<Value>> {
        let Some(spec) = &for_clause.valid_time else {
            return Ok(docs);
        };
        let overlaps = |doc: &Value, from: i64, to: i64| -> bool {
            let vf = doc
                .get("valid_from")
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                .unwrap_or(i64::MIN);
            let vt = doc
                .get("valid_to")
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                .unwrap_or(i64::MAX);
            vf <= to && vt >= from
        };
        match spec {
            crate::sdbql::ast::ValidTimeSpec::AsOf(e) => {
                let ts = self.evaluate_expr_with_context(e, ctx)?;
                let t = ts
                    .as_i64()
                    .or_else(|| ts.as_f64().map(|f| f as i64))
                    .unwrap_or(0);
                Ok(docs.into_iter().filter(|d| overlaps(d, t, t)).collect())
            }
            crate::sdbql::ast::ValidTimeSpec::Range { from, to } => {
                let a = self.evaluate_expr_with_context(from, ctx)?;
                let b = self.evaluate_expr_with_context(to, ctx)?;
                let fa = a
                    .as_i64()
                    .or_else(|| a.as_f64().map(|f| f as i64))
                    .unwrap_or(0);
                let tb = b
                    .as_i64()
                    .or_else(|| b.as_f64().map(|f| f as i64))
                    .unwrap_or(0);
                Ok(docs.into_iter().filter(|d| overlaps(d, fa, tb)).collect())
            }
        }
    }

    /// The row policy that binds this principal's reads of `collection`, if
    /// any. A search-view alias resolves to its backing collection's policy:
    /// looking the policy up under the view name found nothing and let every
    /// row through.
    ///
    /// Audit H2: every collection read path goes through this — scans filter
    /// with [`Self::apply_row_policy`], point and function reads with
    /// [`Self::row_policy_permits`], and the fast / index paths that cannot
    /// filter check [`Self::row_policy_applies`] and step aside for the scan.
    pub(super) fn row_policy_gate(&self, collection: &str) -> Option<Arc<RowPolicyGate>> {
        let principal = self.principal.as_ref()?;
        if principal.can_admin {
            return None;
        }
        if let Some(cached) = self.caches.row_policy_gates.lock().get(collection) {
            return cached.clone();
        }
        let coll = match self.get_collection(collection) {
            Ok(c) => c,
            Err(_) => {
                // A columnar collection keeps its policy on the collection
                // that backs it.
                if let Some(database) = self.columnar_database(collection) {
                    let backing = database
                        .get_collection(&format!("_columnar_{}", collection))
                        .ok()?;
                    return self.row_policy_gate_for(&backing, collection);
                }
                let backing = self.resolve_search_view_collection(collection).ok()??;
                self.get_collection(&backing).ok()?
            }
        };
        self.row_policy_gate_for(&coll, collection)
    }

    /// [`Self::row_policy_gate`] for a collection already resolved (e.g. a
    /// qualified `DOCUMENT("db:c/k")` name). `binding` is the name the
    /// predicate may use for the row, alongside `doc`.
    ///
    /// Audit P10: the policy used to be read from RocksDB and re-parsed on
    /// every call — per DOCUMENT id, per search hit. It is now compiled once
    /// per executor and binding name; `ROW_POLICY(c, pred)` drops the entry.
    pub(super) fn row_policy_gate_for(
        &self,
        coll: &crate::storage::Collection,
        binding: &str,
    ) -> Option<Arc<RowPolicyGate>> {
        let principal = self.principal.as_ref()?;
        if principal.can_admin {
            return None;
        }
        if let Some(cached) = self.caches.row_policy_gates.lock().get(binding) {
            return cached.clone();
        }
        let gate = coll.get_row_policy().map(|text| {
            // An unparseable policy denies every row rather than none.
            let expr = crate::sdbql::parser::Parser::new(&text)
                .and_then(|mut p| p.parse_expression())
                .ok();
            Arc::new(RowPolicyGate {
                expr,
                binding: binding.to_string(),
                user: principal.user.clone(),
            })
        });
        self.caches
            .row_policy_gates
            .lock()
            .insert(binding.to_string(), gate.clone());
        gate
    }

    /// Forget the compiled policies (after `ROW_POLICY` set or cleared one
    /// within this query). All of them: view aliases share a policy under
    /// other binding names.
    pub(super) fn invalidate_row_policy_gates(&self) {
        self.caches.row_policy_gates.lock().clear();
    }

    /// Whether `apply_row_policy` would filter this principal's scan of
    /// `collection`.
    pub(super) fn row_policy_applies(&self, collection: &str) -> bool {
        self.row_policy_gate(collection).is_some()
    }

    /// Evaluate a compiled row policy against one document.
    ///
    /// The predicate sees the row (as `doc` and under the collection's
    /// name) and `CURRENT_USER` — not the caller's query variables. It used
    /// to run in a clone of the caller's row context, which cost a full copy
    /// per document and let a query's own `LET`s shadow names the policy
    /// reads. `_ctx` is kept for the call sites.
    pub(super) fn row_policy_allows(
        &self,
        gate: &RowPolicyGate,
        doc: &Value,
        _ctx: &Context,
    ) -> bool {
        let Some(expr) = &gate.expr else {
            return false;
        };
        let mut row = Context::with_capacity_and_hasher(3, Default::default());
        if gate.binding != "doc" {
            row.insert(gate.binding.clone(), doc.clone());
        }
        row.insert("doc".into(), doc.clone());
        row.insert("CURRENT_USER".into(), Value::String(gate.user.clone()));
        self.evaluate_expr_with_context(expr, &row)
            .map(|v| to_bool(&v))
            .unwrap_or(false)
    }

    /// Whether this principal may see `doc` from `collection`: the check for
    /// point reads (`DOCUMENT`, `DOC_AS_OF`, ...) and search functions.
    pub(super) fn row_policy_permits(&self, collection: &str, doc: &Value, ctx: &Context) -> bool {
        match self.row_policy_gate(collection) {
            Some(gate) => self.row_policy_allows(&gate, doc, ctx),
            None => true,
        }
    }

    /// A whole-collection read (JOIN sides): bounded by the row ceiling and
    /// filtered by the row policy, which the JOIN used to skip (audit H2).
    pub(super) fn scan_bounded_with_policy(
        &self,
        name: &str,
        collection: &crate::storage::Collection,
    ) -> DbResult<Vec<Value>> {
        let docs = self.scan_bounded(collection)?;
        Ok(self.apply_row_policy(name, docs, &Context::default()))
    }

    /// Point read through the row policy: `None` when the document is absent
    /// or hidden from this principal — the two are indistinguishable, so a
    /// hidden key cannot be probed for.
    pub(super) fn get_visible(
        &self,
        coll: &crate::storage::Collection,
        binding: &str,
        key: &str,
        ctx: &Context,
    ) -> Option<Value> {
        // Decoded straight to the API value, as a scan's rows are: no
        // `Document`, and no timestamp parsed only to be formatted again.
        // In a transaction, a document it has written reads as staged.
        let doc = match self.staged_in_transaction(coll, key) {
            Some(staged) => staged?.into_value(),
            None => coll.get_value(key).ok()?,
        };
        match self.row_policy_gate_for(coll, binding) {
            Some(gate) if !self.row_policy_allows(&gate, &doc, ctx) => None,
            _ => Some(doc),
        }
    }

    pub(super) fn apply_row_policy(
        &self,
        collection: &str,
        docs: Vec<Value>,
        ctx: &Context,
    ) -> Vec<Value> {
        let Some(gate) = self.row_policy_gate(collection) else {
            return docs;
        };
        docs.into_iter()
            .filter(|doc| self.row_policy_allows(&gate, doc, ctx))
            .collect()
    }

    pub(super) fn scatter_gather_docs(
        &self,
        collection_name: &str,
        coordinator: &crate::sharding::ShardCoordinator,
        limit: Option<usize>,
    ) -> DbResult<Vec<Value>> {
        self.refuse_untracked_read("a sharded collection")?;
        let db_name = self.database.as_ref().ok_or_else(|| {
            DbError::ExecutionError("No database context for scatter-gather".to_string())
        })?;

        let Some(table) = coordinator.get_shard_table(db_name, collection_name) else {
            tracing::debug!(
                "[SCATTER-GATHER] No shard table found for {}, falling back to local scan",
                collection_name
            );
            let collection = self.get_collection(collection_name)?;
            return Ok(collection.scan_values(limit));
        };

        let my_node_id = coordinator.my_node_id();
        let cluster_secret = coordinator.cluster_secret();
        let scheme = crate::cluster::http::cluster_scheme().to_string();

        // Process local shards first (sequential, but fast)
        let mut local_docs: Vec<(String, Value)> = Vec::new();
        for shard_id in 0..table.num_shards {
            let physical_coll = format!("{}_s{}", collection_name, shard_id);

            if let Some(assignment) = table.assignments.get(&shard_id) {
                let is_primary =
                    assignment.primary_node == my_node_id || assignment.primary_node == "local";
                let is_replica = assignment.replica_nodes.contains(&my_node_id);

                if is_primary || is_replica {
                    if let Ok(coll) = self
                        .storage
                        .get_database(db_name)
                        .and_then(|db| db.get_collection(&physical_coll))
                    {
                        for value in coll.scan_values(limit) {
                            if let Some(key) = value.get("_key").and_then(|k| k.as_str()) {
                                local_docs.push((key.to_string(), value));
                            }
                        }
                    }
                }
            }
        }

        // Prepare remote shard queries for parallel execution
        let remote_queries: Vec<_> = {
            let mut queries = Vec::new();
            for shard_id in 0..table.num_shards {
                let physical_coll = format!("{}_s{}", collection_name, shard_id);

                if let Some(assignment) = table.assignments.get(&shard_id) {
                    let is_primary =
                        assignment.primary_node == my_node_id || assignment.primary_node == "local";
                    let is_replica = assignment.replica_nodes.contains(&my_node_id);

                    if !is_primary && !is_replica {
                        let mut nodes_to_try = vec![assignment.primary_node.clone()];
                        nodes_to_try.extend(assignment.replica_nodes.clone());

                        let query = if let Some(n) = limit {
                            format!("FOR doc IN `{}` LIMIT {} RETURN doc", physical_coll, n)
                        } else {
                            format!("FOR doc IN `{}` RETURN doc", physical_coll)
                        };

                        queries.push((
                            shard_id,
                            nodes_to_try,
                            query,
                            scheme.clone(),
                            db_name.clone(),
                            cluster_secret.clone(),
                        ));
                    }
                }
            }
            queries
        };

        // Execute remote queries in parallel using rayon
        // Clone client for each parallel task since reqwest::blocking::Client is not Sync
        #[cfg(target_arch = "wasm32")]
        let remote_results: Vec<Vec<Value>> = {
            let _ = &remote_queries;
            Vec::new()
        };
        #[cfg(not(target_arch = "wasm32"))]
        let remote_results: Vec<Vec<Value>> = if remote_queries.is_empty() {
            Vec::new()
        } else {
            use rayon::prelude::*;
            let stop = self.remote_stop();
            remote_queries
                .into_par_iter()
                .map(|(shard_id, nodes_to_try, query, scheme, db_name, cluster_secret)| {
                    let mut all_values = Vec::new();
                    let mut found = false;

                    for node_id in nodes_to_try {
                        if let Some(addr) = coordinator.get_node_api_address(&node_id) {
                            match fetch_all_rows_or_stop(
                                stop.as_ref(),
                                &scheme,
                                &addr,
                                &db_name,
                                &cluster_secret,
                                &query,
                            ) {
                                Ok(rows) => {
                                    all_values.extend(rows);
                                    found = true;
                                    break;
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "[SCATTER-GATHER] Failed to query shard {} from {}: {}",
                                        shard_id,
                                        node_id,
                                        e
                                    );
                                }
                            }
                        }
                    }

                    if !found {
                        tracing::error!(
                            "[SCATTER-GATHER] CRITICAL: Could not get data for shard {} from any node",
                            shard_id
                        );
                    }
                    all_values
                })
                .collect()
        };

        // Combine local and remote results with deduplication
        let mut seen_keys: HashSet<String> = HashSet::new();
        let mut all_docs: Vec<Value> = Vec::new();

        for (key, value) in local_docs {
            if seen_keys.insert(key) {
                all_docs.push(value);
            }
        }

        for remote_batch in remote_results {
            for doc in remote_batch {
                if let Some(key) = doc.get("_key").and_then(|k| k.as_str()) {
                    if seen_keys.insert(key.to_string()) {
                        all_docs.push(doc);
                    }
                }
            }
        }

        if let Some(n) = limit {
            if all_docs.len() > n {
                all_docs.truncate(n);
            }
        }

        Self::logical_ids(collection_name, db_name, &mut all_docs);

        tracing::info!(
            "[SCATTER-GATHER] Collection {}: gathered {} unique docs from {} shards",
            collection_name,
            all_docs.len(),
            table.num_shards
        );

        Ok(all_docs)
    }

    /// A shard stores its documents under the physical name (`c_s1/key`);
    /// callers know the collection as `c`.
    pub(super) fn logical_ids(collection_name: &str, db_name: &str, all_docs: &mut [Value]) {
        let physical_prefix = format!("{}_s", collection_name);
        for doc in all_docs.iter_mut() {
            let Some(id) = doc.get("_id").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some((coll_part, key)) = id.split_once('/') else {
                continue;
            };
            // The stored name may carry the database (`db:c_s1`).
            let coll_part = coll_part
                .strip_prefix(db_name)
                .and_then(|r| r.strip_prefix(':'))
                .unwrap_or(coll_part);
            let is_shard_of_this = coll_part
                .strip_prefix(physical_prefix.as_str())
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if is_shard_of_this {
                let logical = format!("{}/{}", collection_name, key);
                doc["_id"] = Value::String(logical);
            }
        }
    }

    /// Every shard of the sharded `collection_name` (card #1002): `local` on
    /// a shard this node holds, else the SDBQL `remote(physical)` on the
    /// first node holding it that answers. Their results, shard by shard.
    pub(super) fn on_every_shard(
        &self,
        collection_name: &str,
        coordinator: &crate::sharding::ShardCoordinator,
        local: &dyn Fn(&crate::storage::Collection) -> DbResult<Vec<Value>>,
        remote: &dyn Fn(&str) -> String,
    ) -> DbResult<Vec<Value>> {
        self.refuse_untracked_read("a sharded collection")?;
        let db_name = self.database.as_ref().ok_or_else(|| {
            DbError::ExecutionError("No database context for scatter-gather".to_string())
        })?;
        let table = coordinator
            .get_shard_table(db_name, collection_name)
            .ok_or_else(|| {
                DbError::ExecutionError(format!("no shard table for '{collection_name}'"))
            })?;
        let me = coordinator.my_node_id();
        let secret = coordinator.cluster_secret();
        let scheme = crate::cluster::http::cluster_scheme().to_string();
        let mut out = Vec::new();
        for shard_id in 0..table.num_shards {
            let physical = format!("{}_s{}", collection_name, shard_id);
            let Some(assignment) = table.assignments.get(&shard_id) else {
                continue;
            };
            let held = assignment.primary_node == me
                || assignment.primary_node == "local"
                || assignment.replica_nodes.contains(&me);
            if held {
                if let Ok(coll) = self
                    .storage
                    .get_database(db_name)
                    .and_then(|db| db.get_collection(&physical))
                {
                    out.extend(local(&coll)?);
                }
                continue;
            }
            let query = remote(&physical);
            let stop = self.remote_stop();
            let mut reached = false;
            for node in std::iter::once(&assignment.primary_node).chain(&assignment.replica_nodes) {
                let Some(addr) = coordinator.get_node_api_address(node) else {
                    continue;
                };
                if let Ok(rows) =
                    fetch_all_rows_or_stop(stop.as_ref(), &scheme, &addr, db_name, &secret, &query)
                {
                    out.extend(rows);
                    reached = true;
                    break;
                }
            }
            if !reached {
                return Err(DbError::ExecutionError(format!(
                    "shard {shard_id} of '{collection_name}' answered from no node"
                )));
            }
        }
        Ok(out)
    }

    /// The documents of `collection_name` as of `micros`, sharded or not
    /// (card #1002): a sharded one gathers each shard's history. A key two
    /// shards answer for (a document caught moving between them, the same
    /// content on both) is kept once. Fails when the collection keeps no
    /// history.
    pub(super) fn collection_as_of(
        &self,
        collection_name: &str,
        micros: u64,
    ) -> DbResult<Vec<Value>> {
        self.unmeasured_read();
        let collection = self.get_collection(collection_name)?;
        let sharded = collection
            .get_shard_config()
            .is_some_and(|c| c.num_shards > 0);
        let Some(coordinator) = self.shard_coordinator.as_ref().filter(|_| sharded) else {
            if sharded {
                return Err(Self::no_history_error(
                    collection_name,
                    "a sharded collection read without its coordinator",
                ));
            }
            return collection.scan_as_of(micros);
        };
        if !collection.is_versioned() {
            return Err(Self::no_history_error(
                collection_name,
                "a sharded collection that is not versioned",
            ));
        }
        let rows = self.on_every_shard(
            collection_name,
            coordinator,
            &|shard| shard.scan_as_of(micros),
            &|physical| {
                format!("FOR doc IN `{physical}` SYSTEM_TIME AS OF {{micros: {micros}}} RETURN doc")
            },
        )?;
        let mut seen = HashSet::new();
        let mut docs: Vec<Value> = rows
            .into_iter()
            .filter(|d| {
                d.get("_key")
                    .and_then(Value::as_str)
                    .is_some_and(|k| seen.insert(k.to_string()))
            })
            .collect();
        let db_name = self.database.clone().unwrap_or_default();
        Self::logical_ids(collection_name, &db_name, &mut docs);
        Ok(docs)
    }

    /// The sharded collection's coordinator, when `collection` is sharded
    /// and this executor has one.
    fn sharded_via(
        &self,
        collection: &crate::storage::Collection,
    ) -> Option<&crate::sharding::ShardCoordinator> {
        let sharded = collection
            .get_shard_config()
            .is_some_and(|c| c.num_shards > 0);
        self.shard_coordinator.as_deref().filter(|_| sharded)
    }

    /// `DOC_AS_OF` on any collection (card #1002): a sharded one asks every
    /// shard, since a shard key other than `_key` does not say which one
    /// holds the document, and one that moved left history on two.
    pub(super) fn doc_as_of_any(
        &self,
        collection_name: &str,
        key: &str,
        micros: u64,
    ) -> DbResult<Option<Value>> {
        self.unmeasured_read();
        let collection = self.get_collection(collection_name)?;
        let Some(coordinator) = self.sharded_via(&collection) else {
            return collection.get_as_of(key, micros);
        };
        let quoted = serde_json::to_string(key).unwrap_or_default();
        let found = self.on_every_shard(
            collection_name,
            coordinator,
            &|shard| Ok(shard.get_as_of(key, micros)?.into_iter().collect()),
            &|physical| format!("RETURN DOC_AS_OF(\"{physical}\", {quoted}, {{micros: {micros}}})"),
        )?;
        let mut docs: Vec<Value> = found.into_iter().filter(|d| !d.is_null()).take(1).collect();
        let db_name = self.database.clone().unwrap_or_default();
        Self::logical_ids(collection_name, &db_name, &mut docs);
        Ok(docs.pop())
    }

    /// `DOC_HISTORY` on any collection (card #1002): a sharded one merges
    /// what every shard holds of the key, newest first.
    pub(super) fn doc_history_any(&self, collection_name: &str, key: &str) -> DbResult<Vec<Value>> {
        self.unmeasured_read();
        let collection = self.get_collection(collection_name)?;
        let Some(coordinator) = self.sharded_via(&collection) else {
            return Ok(collection.doc_history(key));
        };
        let quoted = serde_json::to_string(key).unwrap_or_default();
        let found = self.on_every_shard(
            collection_name,
            coordinator,
            &|shard| Ok(shard.doc_history(key)),
            &|physical| format!("FOR v IN DOC_HISTORY(\"{physical}\", {quoted}) RETURN v"),
        )?;
        let db_name = self.database.clone().unwrap_or_default();
        let mut history: Vec<Value> = found;
        for entry in history.iter_mut() {
            if let Some(value) = entry.get_mut("value").filter(|v| v.is_object()) {
                Self::logical_ids(collection_name, &db_name, std::slice::from_mut(value));
            }
        }
        let micros = |e: &Value| e.get("ts_micros").and_then(Value::as_u64).unwrap_or(0);
        history.sort_by_key(|e| std::cmp::Reverse(micros(e)));
        Ok(history)
    }
}

/// What stops a shard's sub-query sent to another node: the executor's
/// cancel flag and deadline, watched on the runtime the request runs on
/// (card #1228).
#[derive(Clone)]
pub(super) struct RemoteStop {
    runtime: tokio::runtime::Handle,
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    deadline: Option<std::time::Instant>,
}

impl QueryExecutor<'_> {
    /// How a sub-query sent to another node is stopped with this query:
    /// `None` when nothing can stop it (no cancel flag: a write, or a
    /// caller that set none) or no runtime is at hand. A query given a
    /// cancel flag runs off the runtime's workers (the blocking pool, as
    /// `/cursor` and the driver run it): the request is driven with
    /// `Handle::block_on`, which an async task may not call.
    pub(super) fn remote_stop(&self) -> Option<RemoteStop> {
        Some(RemoteStop {
            flag: self.cancelled.clone()?,
            runtime: tokio::runtime::Handle::try_current().ok()?,
            deadline: self.deadline,
        })
    }
}

/// [`fetch_all_rows`], stopped with its query when `stop` says so.
///
/// Through 3.3 a sub-query ran on the other node to its end whatever
/// became of the query that sent it: the coordinator's blocking request
/// cannot be interrupted. With a stop, the request runs on the runtime,
/// raced against the flag and the deadline; dropped, it closes its
/// connection, and the node answering it stops the sub-query as one whose
/// client went away (card #1228).
#[cfg(target_arch = "wasm32")]
fn fetch_all_rows_or_stop(
    _stop: Option<&RemoteStop>,
    _scheme: &str,
    _addr: &str,
    _db_name: &str,
    _secret: &str,
    _query: &str,
) -> Result<Vec<Value>, String> {
    Err("remote shard queries are disabled on wasm32".to_string())
}

#[cfg(not(target_arch = "wasm32"))]
fn fetch_all_rows_or_stop(
    stop: Option<&RemoteStop>,
    scheme: &str,
    addr: &str,
    db_name: &str,
    secret: &str,
    query: &str,
) -> Result<Vec<Value>, String> {
    let Some(stop) = stop else {
        let client = get_blocking_http_client();
        return fetch_all_rows(&client, scheme, addr, db_name, secret, query);
    };
    let fetch = async {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        let url = format!("{scheme}://{addr}/_api/database/{db_name}/cursor");
        let mut body: Value = client
            .post(&url)
            .header("X-Scatter-Gather", "true")
            .header("X-Cluster-Secret", secret)
            .json(&serde_json::json!({ "query": query, "batchSize": 10_000 }))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        loop {
            let page = body
                .get("result")
                .and_then(Value::as_array)
                .ok_or_else(|| format!("no result in the answer: {body}"))?;
            rows.extend(page.iter().cloned());
            let more = body.get("has_more").and_then(Value::as_bool) == Some(true)
                || body.get("hasMore").and_then(Value::as_bool) == Some(true);
            let Some(id) = body.get("id").and_then(Value::as_str).filter(|_| more) else {
                return Ok(rows);
            };
            body = client
                .put(format!("{scheme}://{addr}/_api/cursor/{id}"))
                .header("X-Scatter-Gather", "true")
                .header("X-Cluster-Secret", secret)
                .send()
                .await
                .map_err(|e| e.to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;
        }
    };
    let stopped = async {
        loop {
            if stop.flag.load(std::sync::atomic::Ordering::Relaxed)
                || stop
                    .deadline
                    .is_some_and(|d| std::time::Instant::now() >= d)
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    stop.runtime.block_on(async {
        tokio::select! {
            rows = fetch => rows,
            () = stopped => Err("the query was stopped".to_string()),
        }
    })
}

/// Every row of `query` on the node at `addr`, batch after batch (card
/// #1096). A shard's sub-query read only the first batch (1,000 rows by
/// default) and ignored `has_more`: a shard held elsewhere lost every row
/// past it, and a full scan of 30,000 documents returned 22,000.
#[cfg(not(target_arch = "wasm32"))]
fn fetch_all_rows(
    client: &reqwest::blocking::Client,
    scheme: &str,
    addr: &str,
    db_name: &str,
    secret: &str,
    query: &str,
) -> Result<Vec<Value>, String> {
    let url = format!("{scheme}://{addr}/_api/database/{db_name}/cursor");
    let mut body: Value = client
        .post(&url)
        .header("X-Scatter-Gather", "true")
        .header("X-Cluster-Secret", secret)
        .json(&serde_json::json!({ "query": query, "batchSize": 10_000 }))
        .send()
        .map_err(|e| e.to_string())?
        .json()
        .map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    loop {
        let page = body
            .get("result")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("no result in the answer: {body}"))?;
        rows.extend(page.iter().cloned());
        let more = body.get("has_more").and_then(Value::as_bool) == Some(true)
            || body.get("hasMore").and_then(Value::as_bool) == Some(true);
        let Some(id) = body.get("id").and_then(Value::as_str).filter(|_| more) else {
            return Ok(rows);
        };
        let next = format!("{scheme}://{addr}/_api/cursor/{id}");
        body = client
            .put(&next)
            .header("X-Scatter-Gather", "true")
            .header("X-Cluster-Secret", secret)
            .send()
            .map_err(|e| e.to_string())?
            .json()
            .map_err(|e| e.to_string())?;
    }
}

/// A sub-query sent to another node stops with its query: the request is
/// dropped and its connection closed, which is what stops the sub-query
/// on the node answering it (card #1228).
#[cfg(test)]
mod remote_stop_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::io::AsyncReadExt;

    /// A node that reads the request and never answers: what it sees when
    /// its client closes the connection.
    async fn silent_node() -> (String, tokio::sync::oneshot::Receiver<Instant>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (closed, seen) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            while stream.read(&mut buf).await.is_ok_and(|n| n > 0) {}
            let _ = closed.send(Instant::now());
        });
        (addr, seen)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_raised_flag_drops_the_request_and_closes_its_connection() {
        let (addr, seen) = silent_node().await;
        let flag = Arc::new(AtomicBool::new(false));
        let stop = RemoteStop {
            runtime: tokio::runtime::Handle::current(),
            flag: flag.clone(),
            deadline: None,
        };
        let asked = tokio::task::spawn_blocking(move || {
            let result = fetch_all_rows_or_stop(Some(&stop), "http", &addr, "d", "s", "RETURN 1");
            (result, Instant::now())
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let raised = Instant::now();
        flag.store(true, Ordering::Relaxed);
        let (result, returned) = asked.await.unwrap();
        assert_eq!(result, Err("the query was stopped".to_string()));
        assert!(
            returned - raised < Duration::from_millis(500),
            "{:?}",
            returned - raised
        );
        let closed = tokio::time::timeout(Duration::from_secs(2), seen)
            .await
            .expect("the node sees its connection closed")
            .unwrap();
        assert!(
            closed - raised < Duration::from_secs(1),
            "{:?}",
            closed - raised
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_deadline_stops_it_too() {
        let (addr, seen) = silent_node().await;
        let stop = RemoteStop {
            runtime: tokio::runtime::Handle::current(),
            flag: Arc::new(AtomicBool::new(false)),
            deadline: Some(Instant::now() + Duration::from_millis(300)),
        };
        let started = Instant::now();
        let result = tokio::task::spawn_blocking(move || {
            fetch_all_rows_or_stop(Some(&stop), "http", &addr, "d", "s", "RETURN 1")
        })
        .await
        .unwrap();
        assert!(result.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        tokio::time::timeout(Duration::from_secs(2), seen)
            .await
            .expect("the node sees its connection closed")
            .unwrap();
    }
}
