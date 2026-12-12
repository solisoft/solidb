//! Body clause execution for SDBQL executor.
//!
//! This module contains execute_body_clauses which handles:
//! - FOR clauses with index optimization
//! - LET clauses
//! - FILTER clauses
//! - JOIN clauses (INNER, LEFT, RIGHT, FULL OUTER)
//! - Mutation clauses (INSERT, UPDATE, REMOVE, UPSERT)
//! - COLLECT (GROUP BY) clauses
//! - Graph traversal and shortest path
//! - Stream clauses

/// Rows a stage evaluates between two checks of the deadline and of
/// cancellation (card #1189).
pub(in crate::sdbql::executor) const ROWS_BETWEEN_CHECKS: usize = 4096;

use super::super::to_bool;
use serde_json::{json, Value};

use super::super::index_opt::{conjunction, leading_filters};
use super::super::types::{Context, MutationStats};
use super::super::{contains_window_functions, QueryExecutor};
use super::mutations::{
    is_document_error, is_key_conflict, is_unique_violation, reads_stored_data, selector_key,
    RowWrite, ShardedTarget, BATCH_ALWAYS, UPSERT_ATTEMPTS,
};
use crate::error::{DbError, DbResult};
use crate::sdbql::ast::*;
use crate::sync::protocol::Operation;

/// One frontier entry during graph traversal: the vertex id, its depth from
/// the start, the edge that reached it, the vertex and edge paths walked to
/// get there, and the ids of the vertices on that path (the vertex itself
/// included), for `uniqueVertices: "path"`.
type TraversalFrame = (
    String,
    usize,
    Option<Value>,
    Vec<Value>,
    Vec<Value>,
    Vec<String>,
);

/// Block on the result of a sharded mutation that was spawned onto the tokio
/// runtime, bounding the wait. The executor thread is synchronous and uses a
/// `sync_channel` to hand the async coordinator call its result; an unbounded
/// `recv()` there parks this thread forever if the spawned future stalls
/// (unreachable shard, lock, fsync) — surfacing to callers as an idle, never
/// answered request. `recv_timeout` turns that into a 504 instead.
pub(super) fn recv_sharded<T>(rx: std::sync::mpsc::Receiver<DbResult<T>>, op: &str) -> DbResult<T> {
    recv_sharded_with(rx, op, std::time::Duration::from_secs(10))
}

fn recv_sharded_with<T>(
    rx: std::sync::mpsc::Receiver<DbResult<T>>,
    op: &str,
    wait: std::time::Duration,
) -> DbResult<T> {
    use std::sync::mpsc::RecvTimeoutError;
    match rx.recv_timeout(wait) {
        Ok(inner) => inner,
        Err(RecvTimeoutError::Timeout) => {
            tracing::warn!(
                layer = "solidb",
                op = op,
                timeout_secs = wait.as_secs(),
                "sharded operation timed out"
            );
            Err(DbError::Timeout(format!(
                "sharded {op} exceeded {}s",
                wait.as_secs()
            )))
        }
        Err(RecvTimeoutError::Disconnected) => {
            Err(DbError::InternalError(format!("sharded {op} task failed")))
        }
    }
}

/// How often the row-building loops consult the execution budget.
///
/// Every row would put an `Instant::now()` on the hot path; every stage is too
/// coarse to stop a runaway cartesian product before it exhausts memory.
pub(in crate::sdbql::executor) const BUDGET_CHECK_INTERVAL: usize = 4096;

impl<'a> QueryExecutor<'a> {
    /// For each row, the indices (in scan order) of `docs` matching the join
    /// condition with `var_name` bound to the doc.
    ///
    /// When the condition contains an equi-join term (`var.field == expr`),
    /// this builds a hash table over the docs' field values and probes it
    /// once per row — O(L+R) instead of the O(L×R) nested loop. Matching
    /// semantics are unchanged: `codec::encode_key` equality coincides with
    /// `values_equal` (numbers compare as f64, everything else structurally,
    /// serde_json maps serialize in canonical key order), and when the equi
    /// term was pulled out of an AND the full condition is re-checked per
    /// candidate. Non-equi conditions fall back to the nested loop.
    fn join_match_indices(
        &self,
        rows: &[Context],
        docs: &[Value],
        condition: &Expression,
        var_name: &str,
        limit: usize,
    ) -> Vec<Vec<usize>> {
        use super::super::get_field_value;
        use crate::storage::codec::encode_key;

        // An existence test often joins on (tenant, campaign, perimeter).
        // Hashing only the tenant makes every probe walk the whole tenant.
        // Keep only simple field pairs and recheck all predicates on a hit.
        if limit == 1 {
            let mut conjuncts = Vec::new();
            super::super::index_opt::push_conjuncts(condition, &mut conjuncts);
            let terms:Vec<_>=conjuncts.into_iter().filter_map(|e|{
                let (field,expr,_)=self.extract_equi_join_term(e,var_name)?;
                if field.contains('.') || !matches!(expr,Expression::FieldAccess(base,_) if matches!(base.as_ref(),Expression::Variable(_))){return None}
                Some((field,expr))
            }).collect();
            if terms.len() > 1 {
                let mut table = std::collections::HashMap::<Vec<u8>, Vec<usize>>::new();
                for (i, doc) in docs.iter().enumerate() {
                    let mut key = Vec::new();
                    for (field, _) in &terms {
                        key.extend(encode_key(&get_field_value(doc, field)));
                    }
                    table.entry(key).or_default().push(i);
                }
                return rows
                    .iter()
                    .map(|ctx| {
                        let mut key = Vec::new();
                        for (_, expr) in &terms {
                            let Some(value) = self.resolve_ref(expr, ctx) else {
                                return Vec::new();
                            };
                            key.extend(encode_key(value));
                        }
                        table
                            .get(&key)
                            .into_iter()
                            .flatten()
                            .copied()
                            .find(|&j| {
                                self.join_condition_matches(ctx, &docs[j], condition, var_name)
                            })
                            .into_iter()
                            .collect()
                    })
                    .collect();
            }
        }
        if let Some((field_path, key_expr, is_whole_condition)) =
            self.extract_equi_join_term(condition, var_name)
        {
            let mut table: std::collections::HashMap<Vec<u8>, Vec<usize>> =
                std::collections::HashMap::new();
            for (idx, doc) in docs.iter().enumerate() {
                let key = encode_key(&get_field_value(doc, &field_path));
                table.entry(key).or_default().push(idx);
            }

            return rows
                .iter()
                .map(|ctx| {
                    // An evaluation error reads as "no match", exactly like
                    // the nested loop's `if let Ok(..)`.
                    let Ok(key_val) = self.evaluate_expr_with_context(key_expr, ctx) else {
                        return Vec::new();
                    };
                    let Some(candidates) = table.get(&encode_key(&key_val)) else {
                        return Vec::new();
                    };
                    if is_whole_condition {
                        return candidates.iter().take(limit).copied().collect();
                    }
                    candidates
                        .iter()
                        .copied()
                        .filter(|&idx| {
                            self.join_condition_matches(ctx, &docs[idx], condition, var_name)
                        })
                        .take(limit)
                        .collect()
                })
                .collect();
        }

        // Fallback: nested loop for non-equi conditions
        rows.iter()
            .map(|ctx| {
                (0..docs.len())
                    .filter(|&idx| {
                        self.join_condition_matches(ctx, &docs[idx], condition, var_name)
                    })
                    .take(limit)
                    .collect()
            })
            .collect()
    }

    fn join_condition_matches(
        &self,
        ctx: &Context,
        doc: &Value,
        condition: &Expression,
        var_name: &str,
    ) -> bool {
        let mut temp_ctx = ctx.clone();
        temp_ctx.insert(var_name.to_string(), doc.clone());
        self.evaluate_expr_with_context(condition, &temp_ctx)
            .map(|v| v.as_bool().unwrap_or(false))
            .unwrap_or(false)
    }

    fn value_as_ts(v: &Value) -> Option<i64> {
        match v {
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Value::String(s) => chrono::DateTime::parse_from_rfc3339(s)
                .ok()
                .map(|d| d.timestamp_millis()),
            _ => None,
        }
    }

    fn execute_asof_join(
        &self,
        rows: Vec<Context>,
        collection: &crate::storage::collection::Collection,
        join_clause: &JoinClause,
    ) -> DbResult<Vec<Context>> {
        let spec = join_clause.asof.as_ref().ok_or_else(|| {
            DbError::ExecutionError("ASOF JOIN requires ASOF left, right".to_string())
        })?;
        let all_docs = self.scan_bounded_with_policy(&join_clause.collection, collection)?;
        let match_indices = self.join_match_indices(
            &rows,
            &all_docs,
            &join_clause.condition,
            &join_clause.variable,
            usize::MAX,
        );
        let mut new_rows = Vec::new();
        for (ctx, indices) in rows.iter().zip(match_indices) {
            let left_ts =
                Self::value_as_ts(&self.evaluate_expr_with_context(&spec.left_time, ctx)?);
            let tol = match &spec.tolerance {
                Some(e) => {
                    let v = self.evaluate_expr_with_context(e, ctx)?;
                    if let Some(n) = v.as_i64() {
                        Some(n)
                    } else if let Some(s) = v.as_str() {
                        crate::sdbql::executor::builtins::timeseries::parse_interval_ms(s).ok()
                    } else {
                        None
                    }
                }
                None => None,
            };
            let mut best: Option<(i64, Value)> = None;
            for idx in indices {
                let doc = &all_docs[idx];
                let mut tctx = ctx.clone();
                tctx.insert(join_clause.variable.clone(), doc.clone());
                let rts =
                    Self::value_as_ts(&self.evaluate_expr_with_context(&spec.right_time, &tctx)?);
                let (Some(lt), Some(rt)) = (left_ts, rts) else {
                    continue;
                };
                let delta = rt - lt;
                let ok = match spec.strategy {
                    AsofStrategy::Backward => delta <= 0,
                    AsofStrategy::Forward => delta >= 0,
                    AsofStrategy::Nearest => true,
                };
                if !ok {
                    continue;
                }
                if let Some(t) = tol {
                    if delta.abs() > t {
                        continue;
                    }
                }
                let score = delta.abs();
                if best.as_ref().is_none_or(|(s, _)| score < *s) {
                    best = Some((score, doc.clone()));
                }
            }
            let mut new_ctx = ctx.clone();
            new_ctx.insert(
                join_clause.variable.clone(),
                best.map(|(_, d)| d).unwrap_or(Value::Null),
            );
            new_rows.push(new_ctx);
        }
        Ok(new_rows)
    }

    /// Execute body clauses and return row contexts with mutation stats
    pub(super) fn execute_body_clauses(
        &self,
        clauses: &[BodyClause],
        initial_ctx: &Context,
        scan_limit: Option<usize>,
        indexed_filter_limit: Option<usize>,
    ) -> DbResult<(Vec<Context>, MutationStats)> {
        let mut rows: Vec<Context> = vec![initial_ctx.clone()];
        let mut stats = MutationStats::new();

        // Optimization: Check if we can use index for FOR + FILTER pattern
        // Pattern: FOR var IN collection, followed by FILTER on var.field == value
        let mut i = 0;
        while i < clauses.len() {
            match &clauses[i] {
                BodyClause::For(for_clause) => {
                    // SAMPLE is of the source, before FILTER and before any
                    // index or scan shortcut. Those shortcuts would return
                    // the rows the sample was supposed to choose from.
                    if for_clause.sample.is_some() {
                        rows = self.for_then_sample(for_clause, &rows)?;
                        i += 1;
                        continue;
                    }

                    // Check if next clause is a FILTER that can use an index.
                    // Note: the indexable check is performed per-row inside the
                    // loop below — `extract_indexable_condition` now evaluates the
                    // non-field side against the row context, so a correlated
                    // FILTER (e.g. `rel._key == doc.organisation_id`) can still
                    // hit the index even though it isn't a literal.
                    //
                    // Every FILTER directly after the FOR takes part: `FILTER a
                    // FILTER b` is `FILTER a AND b`, so an index that serves
                    // only `b` is found even when `a` has nothing indexable.
                    let filters = leading_filters(clauses, i + 1);
                    let index_filter = conjunction(&filters);
                    let is_collection = if let Some(src) = &for_clause.source_variable {
                        src == &for_clause.collection
                    } else {
                        true
                    };

                    // A columnar collection: the COLLECT is folded from the
                    // arrays of its blocks.
                    if is_collection && scan_limit.is_none() {
                        if let Some(run) = self.try_columnar_collect(clauses, i, &rows)? {
                            rows = run.rows;
                            i += run.consumed;
                            continue;
                        }
                    }

                    // A columnar collection whose rows are numbered within
                    // partitions and cut to the first of each: found in
                    // the arrays.
                    if is_collection && scan_limit.is_none() {
                        if let Some(run) = self.try_columnar_top(clauses, i, &rows)? {
                            rows = run.rows;
                            i += run.consumed;
                            continue;
                        }
                    }

                    // A time series collection that keeps column blocks:
                    // the COLLECT is folded from their rows.
                    if is_collection && scan_limit.is_none() {
                        if let Some(run) = self.try_block_collect(clauses, i, &rows)? {
                            rows = run.rows;
                            i += run.consumed;
                            continue;
                        }
                    }

                    // A columnar collection read as rows: only the columns
                    // the query reads, and only the rows its FILTERs can
                    // keep, are built. The FILTERs that follow still run.
                    if is_collection {
                        if let Some(first) = rows.first() {
                            if let Some(docs) =
                                self.columnar_for_rows(for_clause, &filters, first, scan_limit)?
                            {
                                let mut new_rows =
                                    Vec::with_capacity(rows.len().saturating_mul(docs.len()));
                                // The rows are moved into the last outer
                                // row (the only one, most of the time) and
                                // copied for the others.
                                let (last, others) = rows.split_last().unwrap_or((first, &[]));
                                for ctx in others {
                                    for doc in &docs {
                                        let mut new_ctx = ctx.clone();
                                        new_ctx.insert(for_clause.variable.clone(), doc.clone());
                                        new_rows.push(new_ctx);
                                        if new_rows.len() % 65_536 == 0 {
                                            self.check_budget(new_rows.len())?;
                                        }
                                    }
                                }
                                for doc in docs {
                                    let mut new_ctx = last.clone();
                                    new_ctx.insert(for_clause.variable.clone(), doc);
                                    new_rows.push(new_ctx);
                                    if new_rows.len() % 65_536 == 0 {
                                        self.check_budget(new_rows.len())?;
                                    }
                                }
                                rows = new_rows;
                                self.check_budget(rows.len())?;
                                i += 1;
                                continue;
                            }
                        }
                    }

                    // A transaction that wrote the collection reads it by
                    // the scan below, which lays its staged documents over
                    // the stored ones. A FILTER that names documents by key
                    // is the exception: the read by key returns what the
                    // transaction staged, and a scan of the collection for
                    // one document is what a transfer's second UPDATE paid
                    // (card #861).
                    if is_collection
                        && !self.row_policy_applies(&for_clause.collection)
                        && self.tx_wrote(&for_clause.collection)
                    {
                        if let Some(index_filter) = index_filter.as_deref() {
                            if let Some(mut new_rows) =
                                self.rows_by_key(for_clause, index_filter, &rows, scan_limit)?
                            {
                                new_rows
                                    .retain(|ctx| filters.iter().all(|f| self.filter_row(f, ctx)));
                                rows = new_rows;
                                self.check_budget(rows.len())?;
                                i += 1 + filters.len();
                                continue;
                            }
                        }
                    }

                    // The index read returns unfiltered rows; a collection
                    // under a row policy takes the scan below (audit H2).
                    if is_collection
                        && !self.row_policy_applies(&for_clause.collection)
                        && !self.tx_wrote(&for_clause.collection)
                    {
                        if let Some(index_filter) = index_filter.as_deref() {
                            // A compound-index read that only feeds a
                            // COLLECT: folded from the stored bytes.
                            if scan_limit.is_none() {
                                if let Some(run) =
                                    self.try_index_collect(clauses, i, &rows, index_filter)?
                                {
                                    rows = run.rows;
                                    i += run.consumed;
                                    continue;
                                }
                                // The same behind a range on a single-field
                                // index, or the scan when the range is wide.
                                if let Some(run) =
                                    self.try_range_collect(clauses, i, &rows, index_filter)?
                                {
                                    rows = run.rows;
                                    i += run.consumed;
                                    continue;
                                }
                            }
                            // Index path only if *every* row's filter is
                            // indexable — mixing index and scan per-row would
                            // silently drop rows whose condition couldn't be
                            // extracted. If any row fails, abandon and fall
                            // through to the normal FOR + FILTER scan path.
                            let mut new_rows = Vec::new();
                            let mut all_rows_indexable = true;

                            if let Ok(collection) = self.get_collection(&for_clause.collection) {
                                // Auto-index: only when the collection opted in
                                // and no index covers this FILTER yet. The
                                // existence probe is capped at one document and
                                // runs *after* `would_auto_index`, so a query on
                                // a collection that never opted in pays nothing
                                // beyond reading the flag, and one that did pays
                                // a single-row lookup rather than materialising
                                // every match twice.
                                if let Some(ctx0) = rows.first() {
                                    if let Some(cond) = self.extract_indexable_condition(
                                        index_filter,
                                        &for_clause.variable,
                                        ctx0,
                                    ) {
                                        if self.would_auto_index(
                                            &collection,
                                            &cond.field,
                                            Some(&cond.value),
                                        ) && self
                                            .lookup_index_for_filter_limited(
                                                &collection,
                                                index_filter,
                                                &for_clause.variable,
                                                ctx0,
                                                Some(1),
                                            )
                                            .is_none()
                                        {
                                            let _ = self.maybe_auto_index(
                                                &collection,
                                                &cond.field,
                                                Some(&cond.value),
                                            );
                                        }
                                    }
                                }
                                for ctx in &rows {
                                    // Cap the lookup at LIMIT only when the
                                    // whole FILTER is the index condition — a
                                    // residual conjunct could reject fetched
                                    // rows and under-fill the LIMIT.
                                    let lookup_limit = indexed_filter_limit.filter(|_| {
                                        self.filter_fully_covered_by_index(
                                            index_filter,
                                            &for_clause.variable,
                                            ctx,
                                        )
                                    });
                                    let hint = crate::sdbql::executor::index_opt::IndexHint::of(
                                        for_clause,
                                    );
                                    let Some((docs, _name, _ty)) = self
                                        .lookup_index_for_filter_hinted(
                                            &collection,
                                            index_filter,
                                            &for_clause.variable,
                                            ctx,
                                            lookup_limit,
                                            hint.as_ref(),
                                        )?
                                    else {
                                        all_rows_indexable = false;
                                        break;
                                    };
                                    let docs: Vec<_> = if let Some(n) = scan_limit {
                                        docs.into_iter().take(n).collect()
                                    } else {
                                        docs
                                    };
                                    for doc in docs {
                                        let mut new_ctx = ctx.clone();
                                        new_ctx
                                            .insert(for_clause.variable.clone(), doc.into_value());
                                        new_rows.push(new_ctx);
                                        if new_rows.len() % BUDGET_CHECK_INTERVAL == 0 {
                                            self.check_budget(new_rows.len())?;
                                        }
                                    }
                                }
                            } else {
                                all_rows_indexable = false;
                            }

                            if all_rows_indexable {
                                // `extract_indexable_condition` only pulls ONE conjunct
                                // out of `FILTER a AND b ...` for the index lookup; the
                                // remaining conjuncts (e.g. `doc._key != @key`) are not
                                // applied by the index path. Re-evaluate every FILTER,
                                // in order, against the index-loaded rows so multi-term
                                // filters return correct results.
                                new_rows
                                    .retain(|ctx| filters.iter().all(|f| self.filter_row(f, ctx)));
                                rows = new_rows;
                                self.check_budget(rows.len())?;
                                i += 1 + filters.len(); // Skip the FOR and its FILTERs
                                continue;
                            }
                            // Otherwise fall through to normal FOR processing
                        }
                    }

                    // A subquery-valued `==` / `IN` the planner above does
                    // not consider, served only where it returns exactly
                    // what the scan below would.
                    if let Some(stage) =
                        self.try_subquery_index_stage(for_clause, &filters, &rows, scan_limit)?
                    {
                        rows = stage.rows;
                        self.check_budget(rows.len())?;
                        i += 1 + filters.len();
                        continue;
                    }

                    // No index at all: a FOR that would scan again reads its
                    // collection once per query and probes a hash of it.
                    if let Some(new_rows) =
                        self.try_hash_probe(for_clause, &filters, &rows, scan_limit)?
                    {
                        rows = new_rows;
                        self.check_budget(rows.len())?;
                        i += 1 + filters.len();
                        continue;
                    }

                    // A scan that only feeds a COLLECT: each document is
                    // folded into its group as it is read, never held as a row.
                    if let Some(run) = self.try_scan_collect(clauses, i, &rows)? {
                        rows = run.rows;
                        i += run.consumed;
                        continue;
                    }

                    // Normal FOR processing (no index). `FOR … FILTER …
                    // LIMIT n` (`indexed_filter_limit`, the FOR first in the
                    // body, so one row in) stops the scan at the n-th row the
                    // FILTERs keep.
                    let kept_limit = indexed_filter_limit.filter(|_| i == 0 && rows.len() == 1);
                    let mut new_rows = Vec::new();
                    for ctx in &rows {
                        // A time series with column blocks: only the key
                        // ranges whose block may hold a row the FILTERs keep.
                        let docs = match self
                            .block_pruned_docs(for_clause, &filters, ctx, scan_limit, kept_limit)?
                        {
                            Some(scan) => scan.docs,
                            None => self.get_for_source_docs(for_clause, ctx, scan_limit)?,
                        };
                        for doc in docs {
                            let mut new_ctx = ctx.clone();
                            new_ctx.insert(for_clause.variable.clone(), doc);
                            new_rows.push(new_ctx);
                            // Checking at the stage boundary alone is not
                            // enough here: this is the loop that *builds* the
                            // cartesian product, so an outer `FOR x IN
                            // 1..10000000` crossed with an inner one would
                            // exhaust memory long before the stage ended.
                            // The modulo keeps the check off the per-row hot
                            // path while still bounding growth.
                            if new_rows.len() % BUDGET_CHECK_INTERVAL == 0 {
                                self.check_budget(new_rows.len())?;
                            }
                        }
                    }
                    rows = new_rows;
                    self.check_budget(rows.len())?;
                }
                BodyClause::Let(let_clause) => {
                    // A window function in a LET is computed over the rows
                    // present at this point of the pipeline, then read back
                    // per row like one in RETURN.
                    if contains_window_functions(&let_clause.expression) {
                        rows = self.apply_window_functions(rows, &let_clause.expression)?;
                    }
                    // Evaluate LET expression for EACH row (correlated subquery
                    // support), on several threads when there are many rows
                    // and each holds a subquery (`par_rows`).
                    self.bind_let_rows(let_clause, &mut rows)?;
                }
                BodyClause::Filter(filter_clause) => {
                    // Filter out rows that don't match. The deadline and
                    // cancellation are checked every few thousand rows: a
                    // filter over millions of rows checked only at its end
                    // ran seconds past both (card #1189).
                    let mut seen = 0usize;
                    let mut stopped = None;
                    rows.retain(|ctx| {
                        if stopped.is_some() {
                            return false;
                        }
                        seen += 1;
                        if seen.is_multiple_of(ROWS_BETWEEN_CHECKS) {
                            if let Err(e) = self.check_budget(0) {
                                stopped = Some(e);
                                return false;
                            }
                        }
                        self.filter_row(&filter_clause.expression, ctx)
                    });
                    if let Some(e) = stopped {
                        return Err(e);
                    }
                }
                BodyClause::Search(filter_clause) => {
                    let mut kept = Vec::new();
                    for ctx in rows {
                        let val =
                            self.evaluate_expr_with_context(&filter_clause.expression, &ctx)?;
                        let (keep, score) = match &val {
                            Value::Bool(b) => (*b, if *b { 1.0 } else { 0.0 }),
                            Value::Number(n) => {
                                let s = n.as_f64().unwrap_or(0.0);
                                (s > 0.0, s)
                            }
                            Value::Null => (false, 0.0),
                            other => (to_bool(other), if to_bool(other) { 1.0 } else { 0.0 }),
                        };
                        if keep {
                            let mut c = ctx;
                            c.insert("__search_score".into(), json!(score));
                            kept.push(c);
                        }
                    }
                    rows = kept;
                }
                BodyClause::Insert(insert_clause) => {
                    // Into a columnar collection: every row in one insert.
                    if let Some(inserted) = self.insert_into_columnar(insert_clause, &rows)? {
                        stats.documents_inserted += inserted;
                        i += 1;
                        continue;
                    }
                    // Get collection once, outside the loop
                    let collection = self.get_collection_for_write(&insert_clause.collection)?;
                    let per_row = insert_clause.options != MutationOptions::default()
                        || self.tx_writer.is_some();

                    // SHARDING SUPPORT - Use batch insert for performance
                    if let (Some(config), Some(coordinator)) =
                        (collection.get_shard_config(), &self.shard_coordinator)
                    {
                        if config.num_shards > 0 {
                            if per_row || insert_clause.binds_new || insert_clause.binds_old {
                                // OPTIONS / OLD / NEW need each row's outcome, which the
                                // batch call does not report: write row by row.
                                let target = ShardedTarget {
                                    coord: coordinator.clone(),
                                    config: config.clone(),
                                    database: self
                                        .database
                                        .as_deref()
                                        .unwrap_or("_system")
                                        .to_string(),
                                    collection: insert_clause.collection.clone(),
                                };
                                let input = std::mem::take(&mut rows);
                                let mut kept = Vec::with_capacity(input.len());
                                for mut ctx in input {
                                    let doc_value = self.evaluate_expr_with_context(
                                        &insert_clause.document,
                                        &ctx,
                                    )?;
                                    match self.write_insert_row_sharded(
                                        &target,
                                        doc_value,
                                        &insert_clause.options,
                                        insert_clause.binds_old,
                                    ) {
                                        Ok(write) => {
                                            count_write(&mut stats, &write);
                                            bind_old_new(
                                                &mut ctx,
                                                insert_clause.binds_old,
                                                insert_clause.binds_new,
                                                write,
                                            );
                                            kept.push(ctx);
                                        }
                                        Err(e)
                                            if insert_clause.options.ignore_errors
                                                && is_document_error(&e) => {}
                                        Err(e) => return Err(e),
                                    }
                                }
                                rows = kept;
                                i += 1;
                                continue;
                            }
                            tracing::info!(
                                "INSERT: Using ShardCoordinator BATCH for {} documents into {}",
                                rows.len(),
                                insert_clause.collection
                            );

                            // Evaluate all documents first
                            let mut documents = Vec::with_capacity(rows.len());
                            for ctx in &rows {
                                let doc_value =
                                    self.evaluate_expr_with_context(&insert_clause.document, ctx)?;
                                documents.push(doc_value);
                            }

                            // The batch call upserts, so a duplicate `_key` would
                            // silently overwrite. Documents that name their key go
                            // through the conflict-checking insert, as on a
                            // single node.
                            if documents.iter().any(|d| d.get("_key").is_some()) {
                                let target = ShardedTarget {
                                    coord: coordinator.clone(),
                                    config: config.clone(),
                                    database: self
                                        .database
                                        .as_deref()
                                        .unwrap_or("_system")
                                        .to_string(),
                                    collection: insert_clause.collection.clone(),
                                };
                                for document in documents {
                                    self.write_insert_row_sharded(
                                        &target,
                                        document,
                                        &MutationOptions::default(),
                                        false,
                                    )?;
                                    stats.documents_inserted += 1;
                                }
                                i += 1;
                                continue;
                            }

                            // Use batch insert via coordinator (groups by shard internally)
                            let handle = tokio::runtime::Handle::current();
                            let db_name = self.database.as_deref().unwrap_or("_system").to_string();
                            let coll_name = insert_clause.collection.clone();
                            let config = config.clone();
                            let coord = coordinator.clone();

                            let (tx, rx) = std::sync::mpsc::sync_channel(1);

                            handle.spawn(async move {
                                let res = coord
                                    .insert_batch(&db_name, &coll_name, &config, documents)
                                    .await;
                                let _ = tx.send(res);
                            });

                            // Wait for batch result
                            let result = recv_sharded(rx, "insert")?;
                            tracing::debug!(
                                "INSERT: Sharded batch completed - {} success, {} failed",
                                result.0,
                                result.1
                            );
                            if result.1 != 0 {
                                return Err(DbError::ExecutionError(format!(
                                    "Sharded insert into {} partially failed ({} inserted, {} failed)",
                                    insert_clause.collection, result.0, result.1
                                )));
                            }
                            stats.documents_inserted += result.0;

                            i += 1; // CRITICAL: Advance to next clause before continuing
                            continue; // Skip standard insert logic
                        }
                    }

                    // `overwrite: true` with nothing else to decide per row:
                    // one insert and one replacement, not a write per row.
                    if !insert_clause.binds_new && !insert_clause.binds_old {
                        if let Some((inserted, replaced)) = self.insert_replacing_in_batches(
                            &collection,
                            &insert_clause.collection,
                            &insert_clause.document,
                            &insert_clause.options,
                            &rows,
                        )? {
                            stats.documents_inserted += inserted;
                            stats.documents_updated += replaced;
                            i += 1;
                            continue;
                        }
                    }

                    if per_row {
                        // OPTIONS (overwriteMode, ignoreErrors) decide per row.
                        let input = std::mem::take(&mut rows);
                        let mut kept = Vec::with_capacity(input.len());
                        for mut ctx in input {
                            let doc_value =
                                self.evaluate_expr_with_context(&insert_clause.document, &ctx)?;
                            match self.write_insert_row(
                                &collection,
                                &insert_clause.collection,
                                doc_value,
                                &insert_clause.options,
                                insert_clause.binds_old,
                            ) {
                                Ok(write) => {
                                    count_write(&mut stats, &write);
                                    bind_old_new(
                                        &mut ctx,
                                        insert_clause.binds_old,
                                        insert_clause.binds_new,
                                        write,
                                    );
                                    kept.push(ctx);
                                }
                                Err(e)
                                    if insert_clause.options.ignore_errors
                                        && is_document_error(&e) => {}
                                Err(e) => return Err(e),
                            }
                        }
                        rows = kept;
                        i += 1;
                        continue;
                    }

                    // A statement that inserts several documents writes them
                    // as one storage batch: all of them or none (card #846).
                    // Row by row, an error on the third left the first two.
                    // Unless its rows may read each other's writes.
                    let bulk_mode = rows.len() > BATCH_ALWAYS
                        || (rows.len() > 1 && !reads_stored_data(&insert_clause.document));

                    tracing::debug!("INSERT: {} documents, bulk_mode={}", rows.len(), bulk_mode);

                    if bulk_mode {
                        // Evaluate all documents first
                        let eval_start = std::time::Instant::now();
                        let mut documents = Vec::with_capacity(rows.len());
                        for ctx in &rows {
                            let doc_value =
                                self.evaluate_expr_with_context(&insert_clause.document, ctx)?;
                            documents.push(doc_value);
                        }
                        let eval_time = eval_start.elapsed();
                        tracing::debug!("INSERT: Document evaluation took {:?}", eval_time);

                        // Batch insert all documents at once (one storage batch)
                        let insert_start = std::time::Instant::now();
                        let inserted_docs = collection.insert_batch(documents)?;
                        let insert_time = insert_start.elapsed();
                        stats.documents_inserted += inserted_docs.len();
                        tracing::debug!(
                            "INSERT: Batch insert of {} docs took {:?}",
                            inserted_docs.len(),
                            insert_time
                        );

                        // Log to replication asynchronously for bulk inserts
                        self.log_mutations_async(
                            &insert_clause.collection,
                            Operation::Insert,
                            &inserted_docs,
                        );

                        // `insert_batch` returns the documents in input order
                        // (any failure aborts the whole batch), so NEW lines
                        // up with the rows positionally.
                        if insert_clause.binds_new || insert_clause.binds_old {
                            for (ctx, doc) in rows.iter_mut().zip(inserted_docs) {
                                if insert_clause.binds_new {
                                    ctx.insert("NEW".to_string(), doc.into_value());
                                }
                                if insert_clause.binds_old {
                                    ctx.insert("OLD".to_string(), Value::Null);
                                }
                            }
                        }

                        // Audit D5: no post-insert indexing pass. `insert_batch`
                        // writes idx/geo/fulltext entries in the same batch
                        // as the documents; a second, detached pass re-wrote them
                        // from insert-time values and resurrected entries for rows
                        // updated or removed in between.
                    } else {
                        // Small inserts - use normal path with indexes
                        let insert_start = std::time::Instant::now();
                        let insert_count = rows.len();
                        for ctx in &mut rows {
                            let doc_value =
                                self.evaluate_expr_with_context(&insert_clause.document, ctx)?;
                            let doc = collection.insert(doc_value)?;
                            let key = doc.key.clone();
                            let new_value = doc.into_value();
                            // Log to replication
                            self.log_mutation(
                                &insert_clause.collection,
                                Operation::Insert,
                                &key,
                                Some(&new_value),
                            );
                            if insert_clause.binds_old {
                                ctx.insert("OLD".to_string(), Value::Null);
                            }
                            if insert_clause.binds_new {
                                ctx.insert("NEW".to_string(), new_value);
                            }
                        }
                        stats.documents_inserted += insert_count;
                        let insert_time = insert_start.elapsed();
                        tracing::debug!(
                            "INSERT: {} docs with indexes took {:?}",
                            rows.len(),
                            insert_time
                        );
                    }
                }
                BodyClause::Update(update_clause) => {
                    // Get collection once, outside the loop
                    let collection = self.get_collection_for_write(&update_clause.collection)?;
                    let custom = update_clause.replace
                        || update_clause.options != MutationOptions::default()
                        || update_clause.binds_old
                        || self.tx_writer.is_some();

                    // SHARDING SUPPORT
                    if let (Some(config), Some(coordinator)) =
                        (collection.get_shard_config(), &self.shard_coordinator)
                    {
                        if config.num_shards > 0 {
                            if custom {
                                let statement = if update_clause.replace {
                                    "REPLACE"
                                } else {
                                    "UPDATE"
                                };
                                let target = ShardedTarget {
                                    coord: coordinator.clone(),
                                    config: config.clone(),
                                    database: self
                                        .database
                                        .as_deref()
                                        .unwrap_or("_system")
                                        .to_string(),
                                    collection: update_clause.collection.clone(),
                                };
                                let changes_is_selector =
                                    update_clause.changes == update_clause.selector;
                                let input = std::mem::take(&mut rows);
                                let mut kept = Vec::with_capacity(input.len());
                                for mut ctx in input {
                                    let selector_value = self.evaluate_expr_with_context(
                                        &update_clause.selector,
                                        &ctx,
                                    )?;
                                    let changes_value = if changes_is_selector {
                                        selector_value.clone()
                                    } else {
                                        self.evaluate_expr_with_context(
                                            &update_clause.changes,
                                            &ctx,
                                        )?
                                    };
                                    let result =
                                        selector_key(&selector_value, statement).and_then(|key| {
                                            self.write_update_row_sharded(
                                                &target,
                                                &key,
                                                changes_value,
                                                update_clause.replace,
                                                &update_clause.options,
                                                update_clause.binds_old,
                                            )
                                        });
                                    match result {
                                        Ok(write) => {
                                            count_write(&mut stats, &write);
                                            bind_old_new(
                                                &mut ctx,
                                                update_clause.binds_old,
                                                true,
                                                write,
                                            );
                                            kept.push(ctx);
                                        }
                                        Err(e)
                                            if update_clause.options.ignore_errors
                                                && is_document_error(&e) => {}
                                        Err(e) => return Err(e),
                                    }
                                }
                                rows = kept;
                                i += 1;
                                continue;
                            }
                            tracing::debug!(
                                "UPDATE: Delegating to ShardCoordinator for {}",
                                update_clause.collection
                            );
                            let target = ShardedTarget {
                                coord: coordinator.clone(),
                                config: config.clone(),
                                database: self.database.as_deref().unwrap_or("_system").to_string(),
                                collection: update_clause.collection.clone(),
                            };
                            let input = std::mem::take(&mut rows);
                            let mut kept = Vec::with_capacity(input.len());
                            for ctx in input {
                                if let Some(ctx) = self.update_row_sharded(
                                    clauses,
                                    i,
                                    update_clause,
                                    &target,
                                    ctx,
                                )? {
                                    stats.documents_updated += 1;
                                    kept.push(ctx);
                                }
                            }
                            rows = kept;
                            i += 1; // CRITICAL: Advance to next clause
                            continue;
                        }
                    }

                    // Non-sharded UPDATE.
                    // `update_batch` neither reports per-row results nor keeps
                    // row order, so anything that needs them (NEW, OLD,
                    // REPLACE, OPTIONS) goes row by row.
                    // From two rows up it is one storage batch: all of the
                    // statement's updates or none (card #846).
                    let bulk_mode = !custom
                        && !update_clause.binds_new
                        && (rows.len() > BATCH_ALWAYS
                            || (rows.len() > 1
                                && !reads_stored_data(&update_clause.selector)
                                && !reads_stored_data(&update_clause.changes)));

                    if bulk_mode {
                        // AUTOMATIC BATCH MODE - use update_batch() like INSERT uses insert_batch()
                        tracing::debug!("UPDATE: batch of {} rows", rows.len());

                        // Evaluate all updates first
                        let eval_start = std::time::Instant::now();
                        let mut updates: Vec<(String, Value)> = Vec::with_capacity(rows.len());
                        // The revision each update was computed from, when
                        // it names a document the query read.
                        let mut guards: Vec<Option<String>> = Vec::with_capacity(rows.len());

                        for ctx in &rows {
                            // Evaluate selector expression to get the document key
                            let selector_value =
                                self.evaluate_expr_with_context(&update_clause.selector, ctx)?;

                            // Extract _key from selector
                            let key = match &selector_value {
                                Value::String(s) => s.clone(),
                                Value::Object(obj) => {
                                    obj.get("_key")
                                        .and_then(|v| v.as_str())
                                        .map(|s| s.to_string())
                                        .ok_or_else(|| DbError::ExecutionError(
                                            "UPDATE: selector object must have a _key field".to_string()
                                        ))?
                                }
                                _ => return Err(DbError::ExecutionError(
                                    "UPDATE: selector must be a string key or an object with _key field".to_string()
                                )),
                            };

                            // Evaluate changes expression
                            let changes_value =
                                self.evaluate_expr_with_context(&update_clause.changes, ctx)?;

                            // Ensure changes is an object
                            if !changes_value.is_object() {
                                return Err(DbError::ExecutionError(
                                    "UPDATE: changes must be an object".to_string(),
                                ));
                            }

                            guards.push(
                                super::update_guard::update_guard(
                                    &update_clause.selector,
                                    ctx,
                                    &key,
                                    &collection,
                                )
                                .map(|(_, rev)| rev),
                            );
                            updates.push((key, changes_value));
                        }
                        let eval_time = eval_start.elapsed();
                        tracing::debug!("UPDATE: Evaluation took {:?}", eval_time);

                        // Batch update all documents at once (one storage batch)
                        let update_start = std::time::Instant::now();
                        let guarded: Vec<(&str, &Value, Option<&str>)> = updates
                            .iter()
                            .zip(&guards)
                            .map(|((k, v), rev)| (k.as_str(), v, rev.as_deref()))
                            .collect();
                        let (updated_docs, moved) = collection.update_batch_guarded(&guarded)?;
                        let update_time = update_start.elapsed();
                        stats.documents_updated += updated_docs.len();
                        // A row whose document moved on since the query read
                        // it was left out: evaluate it again on the current
                        // version, alone (update_guard.rs).
                        let mut gone = std::collections::HashSet::new();
                        for position in moved {
                            match self.update_row_guarded(
                                clauses,
                                i,
                                update_clause,
                                &collection,
                                rows[position].clone(),
                                "UPDATE",
                                true,
                            )? {
                                Some((write, fresh)) => {
                                    count_write(&mut stats, &write);
                                    rows[position] = fresh;
                                }
                                None => {
                                    gone.insert(position);
                                }
                            }
                        }
                        if !gone.is_empty() {
                            let mut position = 0;
                            rows.retain(|_| {
                                position += 1;
                                !gone.contains(&(position - 1))
                            });
                        }
                        tracing::debug!(
                            "UPDATE: Batch update of {} docs took {:?}",
                            updated_docs.len(),
                            update_time
                        );

                        // Log to replication asynchronously for bulk updates
                        self.log_mutations_async(
                            &update_clause.collection,
                            Operation::Update,
                            &updated_docs,
                        );
                    } else {
                        // STANDARD MODE - update (or replace) row by row
                        let statement = if update_clause.replace {
                            "REPLACE"
                        } else {
                            "UPDATE"
                        };
                        // Each row is written guarded by the revision it read,
                        // and evaluated again if that document moved on
                        // (update_guard.rs).
                        let input = std::mem::take(&mut rows);
                        let mut kept = Vec::with_capacity(input.len());
                        for ctx in input {
                            let result = self.update_row_guarded(
                                clauses,
                                i,
                                update_clause,
                                &collection,
                                ctx,
                                statement,
                                false,
                            );
                            match result {
                                // The document is gone, or the row no longer
                                // passes its filters: nothing to write.
                                Ok(None) => {}
                                Ok(Some((write, mut ctx))) => {
                                    count_write(&mut stats, &write);
                                    // NEW has always been bound by UPDATE.
                                    bind_old_new(&mut ctx, update_clause.binds_old, true, write);
                                    kept.push(ctx);
                                }
                                Err(e)
                                    if update_clause.options.ignore_errors
                                        && is_document_error(&e) => {}
                                Err(e) => return Err(e),
                            }
                        }
                        rows = kept;
                    }
                }
                BodyClause::Remove(remove_clause) => {
                    // Get collection once, outside the loop
                    let collection = self.get_collection_for_write(&remove_clause.collection)?;
                    let custom = remove_clause.options != MutationOptions::default()
                        || remove_clause.binds_old
                        || self.tx_writer.is_some();

                    // SHARDING SUPPORT
                    if let (Some(config), Some(coordinator)) =
                        (collection.get_shard_config(), &self.shard_coordinator)
                    {
                        if config.num_shards > 0 {
                            if custom {
                                let target = ShardedTarget {
                                    coord: coordinator.clone(),
                                    config: config.clone(),
                                    database: self
                                        .database
                                        .as_deref()
                                        .unwrap_or("_system")
                                        .to_string(),
                                    collection: remove_clause.collection.clone(),
                                };
                                let input = std::mem::take(&mut rows);
                                let mut kept = Vec::with_capacity(input.len());
                                for mut ctx in input {
                                    let selector_value = self.evaluate_expr_with_context(
                                        &remove_clause.selector,
                                        &ctx,
                                    )?;
                                    let result =
                                        selector_key(&selector_value, "REMOVE").and_then(|key| {
                                            self.write_remove_row_sharded(
                                                &target,
                                                &key,
                                                remove_clause.binds_old,
                                            )
                                        });
                                    match result {
                                        Ok(write) => {
                                            stats.documents_removed += 1;
                                            bind_old_new(
                                                &mut ctx,
                                                remove_clause.binds_old,
                                                false,
                                                write,
                                            );
                                            kept.push(ctx);
                                        }
                                        Err(e)
                                            if remove_clause.options.ignore_errors
                                                && is_document_error(&e) => {}
                                        Err(e) => return Err(e),
                                    }
                                }
                                rows = kept;
                                i += 1;
                                continue;
                            }
                            tracing::debug!(
                                "REMOVE: Delegating to ShardCoordinator for {}",
                                remove_clause.collection
                            );
                            let handle = tokio::runtime::Handle::current();
                            let db_name = self.database.as_deref().unwrap_or("_system").to_string();
                            let coll_name = remove_clause.collection.clone();
                            let config = config.clone();

                            for ctx in &rows {
                                // Evaluate selector (Duplicated logic)
                                let selector_value =
                                    self.evaluate_expr_with_context(&remove_clause.selector, ctx)?;
                                let key = match &selector_value {
                                    Value::String(s) => s.clone(),
                                    Value::Object(obj) => obj
                                        .get("_key")
                                        .and_then(|v| v.as_str())
                                        .map(|s| s.to_string())
                                        .ok_or_else(|| {
                                            DbError::ExecutionError(
                                                "REMOVE: missing _key".to_string(),
                                            )
                                        })?,
                                    _ => {
                                        return Err(DbError::ExecutionError(
                                            "REMOVE: invalid selector".to_string(),
                                        ))
                                    }
                                };

                                let coord = coordinator.clone();
                                let db = db_name.clone();
                                let coll = coll_name.clone();
                                let conf = config.clone();
                                let k = key;

                                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                                handle.spawn(async move {
                                    let res = coord.delete(&db, &coll, &conf, &k).await;
                                    let _ = tx.send(res);
                                });
                                recv_sharded(rx, "remove")?;
                                stats.documents_removed += 1;
                            }
                            i += 1; // CRITICAL: Advance to next clause
                            continue;
                        }
                    }

                    // Non-sharded REMOVE: Use automatic batching for large removes (>100 rows)
                    // One storage batch from two rows up (card #846).
                    let bulk_mode = !custom
                        && (rows.len() > BATCH_ALWAYS
                            || (rows.len() > 1 && !reads_stored_data(&remove_clause.selector)));

                    if bulk_mode {
                        // AUTOMATIC BATCH MODE - use delete_batch() like INSERT uses insert_batch()
                        tracing::debug!("REMOVE: batch of {} rows", rows.len());

                        // Evaluate all keys first
                        let eval_start = std::time::Instant::now();
                        let mut keys: Vec<String> = Vec::with_capacity(rows.len());

                        for ctx in &rows {
                            // Evaluate selector expression to get the document key
                            let selector_value =
                                self.evaluate_expr_with_context(&remove_clause.selector, ctx)?;

                            // Extract _key from selector
                            let key = match &selector_value {
                                Value::String(s) => s.clone(),
                                Value::Object(obj) => {
                                    obj.get("_key")
                                        .and_then(|v| v.as_str())
                                        .map(|s| s.to_string())
                                        .ok_or_else(|| DbError::ExecutionError(
                                            "REMOVE: selector object must have a _key field".to_string()
                                        ))?
                                }
                                _ => return Err(DbError::ExecutionError(
                                    "REMOVE: selector must be a string key or an object with _key field".to_string()
                                )),
                            };

                            keys.push(key);
                        }
                        let eval_time = eval_start.elapsed();
                        tracing::debug!("REMOVE: Evaluation took {:?}", eval_time);

                        // Batch delete all documents at once (one storage batch)
                        let delete_start = std::time::Instant::now();
                        let deleted_count = collection.delete_batch_strict(keys.clone())?;
                        let delete_time = delete_start.elapsed();
                        stats.documents_removed += deleted_count;
                        tracing::debug!(
                            "REMOVE: Batch delete of {} docs took {:?}",
                            deleted_count,
                            delete_time
                        );

                        // Log to replication (keys only for deletes)
                        for key in &keys {
                            self.log_mutation(
                                &remove_clause.collection,
                                Operation::Delete,
                                key,
                                None,
                            );
                        }
                    } else {
                        // STANDARD MODE - delete row by row
                        let input = std::mem::take(&mut rows);
                        let mut kept = Vec::with_capacity(input.len());
                        for mut ctx in input {
                            let selector_value =
                                self.evaluate_expr_with_context(&remove_clause.selector, &ctx)?;
                            let result = selector_key(&selector_value, "REMOVE").and_then(|key| {
                                self.write_remove_row(
                                    &collection,
                                    &remove_clause.collection,
                                    &key,
                                    remove_clause.binds_old,
                                )
                            });
                            match result {
                                Ok(write) => {
                                    stats.documents_removed += 1;
                                    bind_old_new(&mut ctx, remove_clause.binds_old, false, write);
                                    kept.push(ctx);
                                }
                                Err(e)
                                    if remove_clause.options.ignore_errors
                                        && is_document_error(&e) => {}
                                Err(e) => return Err(e),
                            }
                        }
                        rows = kept;
                    }
                }
                BodyClause::Upsert(upsert_clause) => {
                    let collection = self.get_collection_for_write(&upsert_clause.collection)?;
                    // The insert branch is a plain insert: overwriteMode is an
                    // INSERT option and ignoreErrors is applied below.
                    let insert_options = MutationOptions {
                        overwrite_mode: None,
                        ..upsert_clause.options
                    };

                    // A sharded collection's rows are written by the
                    // coordinator: no revision to guard there (card #799).
                    let sharded = collection.is_sharded();

                    let input = std::mem::take(&mut rows);
                    let mut kept = Vec::with_capacity(input.len());
                    for mut ctx in input {
                        let search_value =
                            self.evaluate_expr_with_context(&upsert_clause.search, &ctx)?;

                        // `_id` is "collection/key"; the lookup wants the key.
                        let candidate = match &search_value {
                            Value::String(s) => Some(s.as_str()),
                            Value::Object(obj) => {
                                obj.get("_key").and_then(|k| k.as_str()).or_else(|| {
                                    obj.get("_id")
                                        .and_then(|k| k.as_str())
                                        .map(|id| id.rsplit_once('/').map_or(id, |(_, k)| k))
                                })
                            }
                            _ => None,
                        };
                        // A search that names the fields of a unique index
                        // finds its document through that index.
                        let by_value = match (&search_value, candidate, sharded) {
                            (Value::Object(search), None, false) => {
                                collection.unique_index_for(search)
                            }
                            _ => None,
                        };

                        // Read, compute, write over the revision read: when
                        // another writer got in between (the document moved,
                        // or someone else just created it), look again. The
                        // unique index, or the key, lets one document exist;
                        // this makes the UPSERT land on it instead of failing
                        // or losing an update computed from `OLD`.
                        let mut attempts = 0;
                        let result = loop {
                            attempts += 1;
                            let found = match &by_value {
                                Some((index, values)) => {
                                    collection.unique_value_holder(index, values)?
                                }
                                None => candidate.map(str::to_string),
                            };
                            let existing = match found {
                                Some(key) if sharded => {
                                    collection.get(&key).is_ok().then_some((key, None))
                                }
                                Some(key) => match collection.get(&key) {
                                    Ok(doc) => Some((key, Some(doc))),
                                    Err(DbError::DocumentNotFound(_)) => None,
                                    Err(e) => break Err(e),
                                },
                                None => None,
                            };

                            // The key to lock if the guarded write below
                            // finds the document moved.
                            let locked_key = match &existing {
                                Some((key, Some(_))) => Some(key.clone()),
                                _ => None,
                            };
                            let attempt = if let Some((key, doc)) = existing {
                                // `OLD` in the UPDATE expression is the
                                // document found.
                                let rev = doc.as_ref().map(|d| d.revision().to_string());
                                if let Some(doc) = doc {
                                    ctx.insert("OLD".to_string(), doc.to_value());
                                }
                                let update_value =
                                    self.evaluate_expr_with_context(&upsert_clause.update, &ctx)?;
                                let guard = match &rev {
                                    Some(rev) => super::mutations::RowGuard::IfUnchanged(rev),
                                    None => super::mutations::RowGuard::None,
                                };
                                self.write_update_row(
                                    &collection,
                                    &upsert_clause.collection,
                                    &key,
                                    update_value,
                                    upsert_clause.replace,
                                    &upsert_clause.options,
                                    upsert_clause.binds_old,
                                    guard,
                                )
                            } else {
                                let insert_value =
                                    self.evaluate_expr_with_context(&upsert_clause.insert, &ctx)?;
                                self.write_insert_row(
                                    &collection,
                                    &upsert_clause.collection,
                                    insert_value,
                                    &insert_options,
                                    false,
                                )
                                .map(Some)
                            };

                            // The document moved between the read and the
                            // write. Looking again would lose to the same
                            // writers as often as not: take the key's lock,
                            // read, compute and write under it.
                            let attempt = match (attempt, &locked_key) {
                                (Ok(None), Some(key)) if self.tx_writer.is_none() => collection
                                    .with_write_lock(key, || {
                                        let doc = collection.get(key)?;
                                        ctx.insert("OLD".to_string(), doc.to_value());
                                        let update_value = self.evaluate_expr_with_context(
                                            &upsert_clause.update,
                                            &ctx,
                                        )?;
                                        self.write_update_row(
                                            &collection,
                                            &upsert_clause.collection,
                                            key,
                                            update_value,
                                            upsert_clause.replace,
                                            &upsert_clause.options,
                                            upsert_clause.binds_old,
                                            super::mutations::RowGuard::Locked,
                                        )
                                    }),
                                (attempt, _) => attempt,
                            };

                            // Lost to another writer of the same document?
                            let raced = match &attempt {
                                Ok(None) => true,
                                Err(DbError::DocumentNotFound(_)) => true,
                                Err(e) => {
                                    (by_value.is_some() && is_unique_violation(e))
                                        || (candidate.is_some() && is_key_conflict(e))
                                }
                                Ok(Some(_)) => false,
                            };
                            if raced && self.tx_writer.is_none() && attempts < UPSERT_ATTEMPTS {
                                continue;
                            }
                            break match attempt {
                                Ok(Some(write)) => Ok(write),
                                Ok(None) => Err(DbError::ConflictError(format!(
                                    "UPSERT in {}: the document kept changing under it",
                                    upsert_clause.collection
                                ))),
                                Err(e) => Err(e),
                            };
                        };

                        match result {
                            Ok(write) => {
                                count_write(&mut stats, &write);
                                bind_old_new(&mut ctx, upsert_clause.binds_old, true, write);
                                kept.push(ctx);
                            }
                            Err(e)
                                if upsert_clause.options.ignore_errors && is_document_error(&e) => {
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    rows = kept;
                }
                BodyClause::GraphTraversal(gt) => {
                    // Execute graph traversal using BFS
                    let mut new_rows = Vec::new();

                    // Get edge collection (shared by every start vertex)
                    let edge_name = self.resolve_edge_collection_name(&gt.edge_collection)?;
                    let edge_collection = self.get_collection(&edge_name)?;

                    // Neighbor expansion — index probe, single-scan adjacency
                    // fallback, and lazy auto-indexing of _from/_to — is
                    // encapsulated in EdgeExpander so GRAPH_RAG reuses the exact
                    // same logic (see graph.rs).
                    let expander = super::graph::EdgeExpander::new(
                        &edge_collection,
                        gt.direction.clone(),
                        true,
                        self.max_intermediate_rows(),
                    )?;

                    // What a frame has to carry. The walk so far (documents
                    // of every vertex and edge on it) was copied into each
                    // child whether or not the query bound `p`, and every
                    // edge was converted to JSON before its far end was
                    // known to be new.
                    let opts = gt.options;
                    let keeps_path = gt.path_var.is_some();
                    let keeps_edges = keeps_path
                        || (opts.unique_edges == UniqueEdges::Path
                            && opts.unique_vertices != UniqueVertices::Global);
                    let keeps_ids = opts.unique_vertices == UniqueVertices::Path;
                    let wants_edge = gt.edge_var.is_some() || keeps_edges;
                    // The fields of a vertex the query reads, when it reads
                    // nothing else of it: the rest is not decoded.
                    let vertex_fields = self.traversal_projection_for(gt);
                    let edge_fields = self.traversal_edge_projection_for(gt);
                    // A level-by-level walk whose rows go straight into a
                    // COLLECT folds each one as it is found, on one row it
                    // reuses, instead of building them all first.
                    let level_wise = opts.order != TraversalOrder::Dfs
                        && matches!(
                            opts.unique_vertices,
                            UniqueVertices::Global | UniqueVertices::Path
                        )
                        && gt.prune.is_none()
                        && !keeps_path;
                    // The FILTERs right after it are checked on that row as
                    // each one is found: a row they drop is never built.
                    let gate: Vec<&Expression> = if level_wise {
                        leading_filters(clauses, i + 1)
                    } else {
                        Vec::new()
                    };
                    let mut folded = match clauses.get(i + 1 + gate.len()) {
                        Some(BodyClause::Collect(collect))
                            if level_wise && collect.into_var.is_none() =>
                        {
                            Some(super::collect::CollectFold::new(collect))
                        }
                        _ => None,
                    };
                    // Each vertex's neighbours with their documents, kept
                    // between queries: for a caller no row policy applies to
                    // (the documents are kept as the projection reads them)
                    // and outside a transaction that checks its reads.
                    let keeps_around = level_wise
                        && self.principal.as_ref().is_none_or(|p| p.can_admin)
                        && self
                            .tx_writer
                            .as_ref()
                            .and_then(|tw| tw.reads.as_ref())
                            .is_none();
                    let around_of = |edges: Option<Option<&[String]>>| {
                        if !keeps_around {
                            return None;
                        }
                        super::graph::neighbourhoods::around(
                            expander.edges().ks.state(),
                            expander.direction_code(),
                            vertex_fields.as_deref(),
                            edges,
                        )
                    };
                    let around = around_of(None);
                    // The same with each neighbour's edge, for a query that
                    // reads the edges.
                    let around_edges = match gt.edge_var {
                        Some(_) => around_of(Some(edge_fields.as_deref())),
                        None => None,
                    };
                    // One handle per vertex collection, not one lookup per vertex.
                    let mut vertex_colls: std::collections::HashMap<
                        String,
                        Option<crate::storage::Collection>,
                    > = std::collections::HashMap::new();

                    for ctx in &rows {
                        // Evaluate start vertex
                        let start_value = self.evaluate_expr_with_context(&gt.start_vertex, ctx)?;
                        let start_id = expander
                            .local(vertex_id(&start_value, "Start")?)
                            .to_string();

                        // BFS (queue) or DFS (stack) per OPTIONS { order }.
                        let dfs = opts.order == TraversalOrder::Dfs;
                        let mut visited: std::collections::HashSet<String> =
                            std::collections::HashSet::new();
                        let mut queue: std::collections::VecDeque<TraversalFrame> =
                            std::collections::VecDeque::new();
                        visited.insert(start_id.clone());

                        // A breadth-first walk that binds no path goes level
                        // by level: the edges of a whole level, then its
                        // vertices in one read per collection, where the
                        // loop below reads a vertex, then its edges, one at
                        // a time. Each vertex once (the default), or once
                        // per path: a frame then carries the vertices of its
                        // path, which also keeps an edge from being walked
                        // twice on it.
                        let by_path = opts.unique_vertices == UniqueVertices::Path;
                        if level_wise {
                            let reads_edge = gt.edge_var.is_some();
                            let mut row = ctx.clone();
                            // The vertex collection last emitted from, and
                            // whether a row policy applies to it.
                            let mut policed: Option<(String, bool)> = None;
                            // (vertex, the edge that led to it, its path)
                            type Id = std::sync::Arc<str>;
                            type Frame = (Id, Option<std::sync::Arc<Value>>, Vec<Id>);
                            // Ids are shared with what the expander keeps: no
                            // copy per vertex.
                            let start: Id = start_id.as_str().into();
                            let mut seen: std::collections::HashSet<
                                Id,
                                foldhash::fast::RandomState,
                            > = std::collections::HashSet::default();
                            seen.insert(start.clone());
                            let mut level: Vec<Frame> = vec![(
                                start.clone(),
                                None,
                                if by_path {
                                    vec![start.clone()]
                                } else {
                                    Vec::new()
                                },
                            )];
                            // The document of each frame of the level, when
                            // it came with the neighbourhood that led there.
                            type Known = Option<Option<std::sync::Arc<Value>>>;
                            let mut known: Vec<Known> = vec![None];
                            let mut depth = 0;
                            loop {
                                if depth >= gt.min_depth && depth <= gt.max_depth {
                                    let unknown: Vec<usize> = (0..level.len())
                                        .filter(|at| known[*at].is_none())
                                        .collect();
                                    if !unknown.is_empty() {
                                        let ids: Vec<&str> = unknown
                                            .iter()
                                            .map(|at| level[*at].0.as_ref())
                                            .collect();
                                        let docs = self.level_vertices(
                                            &ids,
                                            &mut vertex_colls,
                                            vertex_fields.as_deref(),
                                        );
                                        for (at, doc) in unknown.into_iter().zip(docs) {
                                            known[at] = Some(doc);
                                        }
                                    }
                                    for ((id, edge, _), doc) in level
                                        .iter()
                                        .zip(known.iter().map(|doc| doc.clone().flatten()))
                                    {
                                        let (Some(v), Some((coll_name, _))) =
                                            (doc, id.split_once('/'))
                                        else {
                                            continue;
                                        };
                                        // A vertex hidden by its row policy
                                        // is not emitted (audit H2). Whether
                                        // its collection has one is looked
                                        // up once per collection, not per
                                        // vertex.
                                        if policed
                                            .as_ref()
                                            .is_none_or(|(name, _)| name != coll_name)
                                        {
                                            policed = Some((
                                                coll_name.to_string(),
                                                self.row_policy_applies(coll_name),
                                            ));
                                        }
                                        if policed.as_ref().is_some_and(|(_, applies)| *applies)
                                            && !self.row_policy_permits(coll_name, &v, ctx)
                                        {
                                            continue;
                                        }
                                        // The row shares the documents
                                        // with whatever else holds them.
                                        row.set_shared(&gt.vertex_var, v);
                                        if let Some(ref edge_var) = gt.edge_var {
                                            row.set_shared(
                                                edge_var,
                                                edge.clone().unwrap_or_else(|| {
                                                    std::sync::Arc::new(Value::Null)
                                                }),
                                            );
                                        }
                                        if !gate.iter().all(|filter| self.filter_row(filter, &row))
                                        {
                                            continue;
                                        }
                                        match folded.as_mut() {
                                            Some(fold) => fold.push_ref(self, &row)?,
                                            None => {
                                                new_rows.push(row.clone());
                                                if new_rows.len() % BUDGET_CHECK_INTERVAL == 0 {
                                                    self.check_budget(new_rows.len())?;
                                                }
                                            }
                                        }
                                    }
                                }
                                if depth >= gt.max_depth {
                                    break;
                                }
                                // The next level's edges are read as
                                // documents only if its rows are returned
                                // and the query reads them; otherwise only
                                // where they lead.
                                let edge_docs = reads_edge && depth + 1 >= gt.min_depth;
                                let mut next: Vec<Frame> = Vec::with_capacity(level.len() * 4);
                                let mut next_known: Vec<Known> =
                                    Vec::with_capacity(level.len() * 4);
                                if !by_path {
                                    seen.reserve(level.len() * 4);
                                }
                                // Frames of `next` whose edge is still to
                                // be read, with its key: one batch for the
                                // level.
                                let mut edges_to_read: Vec<(usize, Box<str>)> = Vec::new();
                                for (at, (id, _, trail)) in level.iter().enumerate() {
                                    if (at + 1).is_multiple_of(BUDGET_CHECK_INTERVAL) {
                                        self.check_budget(
                                            new_rows.len().saturating_add(next.len()),
                                        )?;
                                    }
                                    // Where in `next` the frame for `to`
                                    // went, when `to` is walked.
                                    let mut admit =
                                        |to: &Id,
                                         edge: Option<std::sync::Arc<Value>>,
                                         doc: Known| {
                                            if by_path {
                                                if trail.contains(to) {
                                                    return None;
                                                }
                                                let mut longer = trail.clone();
                                                longer.push(to.clone());
                                                next.push((to.clone(), edge, longer));
                                                next_known.push(doc);
                                            } else {
                                                // Looked up before it is
                                                // cloned: most ends of a
                                                // deep level are known,
                                                // and a clone writes to
                                                // memory every thread
                                                // walking here shares.
                                                if seen.contains(to) {
                                                    return None;
                                                }
                                                seen.insert(to.clone());
                                                next.push((to.clone(), edge, Vec::new()));
                                                next_known.push(doc);
                                            }
                                            Some(next.len() - 1)
                                        };
                                    if edge_docs {
                                        if let Some(entry) =
                                            around_edges.as_ref().and_then(|around| {
                                                self.ends_with_vertices(
                                                    &expander,
                                                    around,
                                                    id,
                                                    &mut vertex_colls,
                                                    vertex_fields.as_deref(),
                                                    Some(edge_fields.as_deref()),
                                                )
                                            })
                                        {
                                            for (to, doc, edge) in entry.ends.iter() {
                                                admit(to, edge.clone(), Some(doc.clone()));
                                            }
                                            continue;
                                        }
                                        if let Some(steps) = expander.far_steps(id) {
                                            for (to, key) in steps.iter() {
                                                if let Some(at) = admit(to, None, None) {
                                                    edges_to_read.push((at, key.clone()));
                                                }
                                            }
                                            continue;
                                        }
                                    }
                                    if !edge_docs && depth + 1 >= gt.min_depth {
                                        if let Some(entry) = around.as_ref().and_then(|around| {
                                            self.ends_with_vertices(
                                                &expander,
                                                around,
                                                id,
                                                &mut vertex_colls,
                                                vertex_fields.as_deref(),
                                                None,
                                            )
                                        }) {
                                            for (to, doc, _) in entry.ends.iter() {
                                                admit(to, None, Some(doc.clone()));
                                            }
                                            continue;
                                        }
                                    }
                                    if !edge_docs {
                                        if let Some(ends) = expander.far_ends(id) {
                                            for to in ends.iter() {
                                                admit(to, None, None);
                                            }
                                            continue;
                                        }
                                    }
                                    for edge_doc in expander.edges_for(id) {
                                        let Some(to) = expander.next_id_from_doc(&edge_doc, id)
                                        else {
                                            continue;
                                        };
                                        admit(
                                            &Id::from(to.as_str()),
                                            edge_docs
                                                .then(|| std::sync::Arc::new(edge_doc.to_value())),
                                            None,
                                        );
                                    }
                                }
                                if !edges_to_read.is_empty() {
                                    let keys: Vec<(usize, &str)> = edges_to_read
                                        .iter()
                                        .map(|(at, key)| (*at, key.as_ref()))
                                        .collect();
                                    let mut edges: Vec<Option<std::sync::Arc<Value>>> =
                                        vec![None; next.len()];
                                    self.read_kept(
                                        expander.edges(),
                                        keys,
                                        edge_fields.as_deref(),
                                        &mut edges,
                                    );
                                    for ((_, edge, _), read) in next.iter_mut().zip(edges) {
                                        if read.is_some() {
                                            *edge = read;
                                        }
                                    }
                                }
                                if next.is_empty() {
                                    break;
                                }
                                level = next;
                                known = next_known;
                                depth += 1;
                            }
                            continue;
                        }

                        queue.push_back((
                            start_id.clone(),
                            0,
                            None,
                            vec![],
                            vec![],
                            vec![start_id.clone()],
                        ));
                        let mut expanded = 0usize;

                        loop {
                            let next_frame = if dfs {
                                queue.pop_back()
                            } else {
                                queue.pop_front()
                            };
                            let Some((current_id, depth, edge, verts, edges_path, path_ids)) =
                                next_frame
                            else {
                                break;
                            };
                            // Without global uniqueness the frontier itself
                            // can grow combinatorially; bound it too.
                            expanded += 1;
                            if expanded.is_multiple_of(BUDGET_CHECK_INTERVAL) {
                                self.check_budget(new_rows.len().saturating_add(queue.len()))?;
                            }
                            let mut vertex_val: Option<Value> = None;
                            if let Some((coll_name, key)) = current_id.split_once('/') {
                                if !vertex_colls.contains_key(coll_name) {
                                    vertex_colls.insert(
                                        coll_name.to_string(),
                                        self.get_collection(coll_name).ok(),
                                    );
                                }
                                if let Some(Some(vertex_coll)) = vertex_colls.get(coll_name) {
                                    // Straight to the API value, as a scan's rows are.
                                    if let Ok(v) = vertex_coll.get_value(key) {
                                        // A vertex hidden by its row policy
                                        // is not emitted (audit H2).
                                        if self.row_policy_permits(coll_name, &v, ctx) {
                                            vertex_val = Some(v);
                                        }
                                    }
                                }
                            }

                            let prune_here = if let (Some(ref vdoc), Some(ref prune)) =
                                (&vertex_val, &gt.prune)
                            {
                                let mut pctx = ctx.clone();
                                pctx.insert(gt.vertex_var.clone(), vdoc.clone());
                                to_bool(&self.evaluate_expr_with_context(prune, &pctx)?)
                            } else {
                                false
                            };

                            // Include this vertex, then stop expanding if PRUNE is true
                            // (Arango-style: visit, then do not walk children).
                            if depth >= gt.min_depth && depth <= gt.max_depth {
                                if let Some(vdoc) = vertex_val.clone() {
                                    let mut new_ctx = ctx.clone();
                                    new_ctx.insert(gt.vertex_var.clone(), vdoc.clone());
                                    if let Some(ref edge_var) = gt.edge_var {
                                        new_ctx.insert(
                                            edge_var.clone(),
                                            edge.clone().unwrap_or(Value::Null),
                                        );
                                    }
                                    if let Some(ref path_var) = gt.path_var {
                                        let mut pverts = verts.clone();
                                        pverts.push(vdoc);
                                        new_ctx.insert(
                                            path_var.clone(),
                                            json!({
                                                "vertices": pverts,
                                                "edges": edges_path,
                                            }),
                                        );
                                    }
                                    new_rows.push(new_ctx);
                                    // The traversal is where rows are built,
                                    // so the deadline and the ceiling must be
                                    // seen here, not once it has finished.
                                    if new_rows.len() % BUDGET_CHECK_INTERVAL == 0 {
                                        self.check_budget(new_rows.len())?;
                                    }
                                }
                            }

                            if prune_here || depth >= gt.max_depth {
                                continue;
                            }

                            let current_id_str = current_id.clone();
                            let mut children: Vec<TraversalFrame> = Vec::new();
                            for edge_doc in expander.edges_for(&current_id_str) {
                                let Some(next) =
                                    expander.next_id_from_doc(&edge_doc, &current_id_str)
                                else {
                                    continue;
                                };
                                let admissible = match opts.unique_vertices {
                                    UniqueVertices::Global => visited.insert(next.clone()),
                                    UniqueVertices::Path => !path_ids.contains(&next),
                                    UniqueVertices::None => true,
                                };
                                if !admissible {
                                    continue;
                                }
                                // Only an edge that is walked is converted.
                                let edge_val = wants_edge.then(|| edge_doc.to_value());
                                if opts.unique_edges == UniqueEdges::Path
                                    && opts.unique_vertices != UniqueVertices::Global
                                {
                                    let edge_id = edge_val.as_ref().and_then(|e| e.get("_id"));
                                    if edge_id.is_some()
                                        && edges_path.iter().any(|e| e.get("_id") == edge_id)
                                    {
                                        continue;
                                    }
                                }
                                let mut nv = Vec::new();
                                if keeps_path {
                                    nv = verts.clone();
                                    if let Some(v) = vertex_val.clone() {
                                        nv.push(v);
                                    }
                                }
                                let mut ne = Vec::new();
                                if keeps_edges {
                                    ne = edges_path.clone();
                                    ne.extend(edge_val.clone());
                                }
                                let mut np = Vec::new();
                                if keeps_ids {
                                    np = path_ids.clone();
                                    np.push(next.clone());
                                }
                                children.push((next, depth + 1, edge_val, nv, ne, np));
                            }
                            if dfs {
                                // Reverse so the first edge is walked first.
                                queue.extend(children.into_iter().rev());
                            } else {
                                queue.extend(children);
                            }
                        }
                    }
                    if let Some(fold) = folded {
                        // The COLLECT that follows is done.
                        rows = fold.finish(self)?;
                        self.check_budget(rows.len())?;
                        i += 2 + gate.len();
                        continue;
                    }
                    rows = new_rows;
                    self.check_budget(rows.len())?;
                    // The FILTERs checked above are done.
                    i += 1 + gate.len();
                    continue;
                }
                BodyClause::ShortestPath(sp) => {
                    let mut new_rows = Vec::new();

                    // The search reads each vertex's edges from the
                    // `_from` / `_to` index, as a traversal does. It used to
                    // read the whole edge collection for every start vertex.
                    // In a transaction that wrote to the collection, the
                    // staged edges are in no index: the scan, overlaid.
                    let edge_name = self.resolve_edge_collection_name(&sp.edge_collection)?;
                    let edge_collection = self.get_collection(&edge_name)?;
                    let scanned = if self.tx_wrote(&edge_name) {
                        Some(self.scan_bounded(&edge_collection)?)
                    } else {
                        None
                    };
                    let expander = match scanned {
                        Some(_) => None,
                        None => Some(super::graph::EdgeExpander::new(
                            &edge_collection,
                            sp.direction.clone(),
                            true,
                            self.max_intermediate_rows(),
                        )?),
                    };
                    // The same edges walked the other way, for the search
                    // from the end vertex.
                    let backward = match (&expander, &sp.mode, &sp.weight) {
                        (Some(_), crate::sdbql::ast::PathFindMode::Shortest, None) => {
                            let reverse = match sp.direction {
                                EdgeDirection::Outbound => EdgeDirection::Inbound,
                                EdgeDirection::Inbound => EdgeDirection::Outbound,
                                EdgeDirection::Any => EdgeDirection::Any,
                            };
                            Some(super::graph::EdgeExpander::new(
                                &edge_collection,
                                reverse,
                                true,
                                self.max_intermediate_rows(),
                            )?)
                        }
                        _ => None,
                    };
                    let in_memory = scanned
                        .as_deref()
                        .map(|edges| super::paths::Scanned::new(edges, &sp.direction));
                    let graph: &dyn super::paths::Neighbours = match (&in_memory, &expander) {
                        (Some(scanned), _) => scanned,
                        (None, Some(expander)) => expander,
                        (None, None) => unreachable!("one of the two sources is built above"),
                    };

                    for ctx in &rows {
                        let start_value = self.evaluate_expr_with_context(&sp.start_vertex, ctx)?;
                        let start_id = self.local_vertex_id(vertex_id(&start_value, "Start")?);

                        let end_value = self.evaluate_expr_with_context(&sp.end_vertex, ctx)?;
                        let end_id = self.local_vertex_id(vertex_id(&end_value, "End")?);

                        // One shortest path by hops is searched from both
                        // ends, reading only where the edges lead.
                        let both_ends = match (&expander, &backward) {
                            (Some(forward), Some(backward)) => {
                                super::graph::EdgeExpander::shortest_unweighted(
                                    forward, backward, &start_id, &end_id,
                                )
                            }
                            _ => None,
                        };
                        let found = match both_ends {
                            Some(path) => path.into_iter().collect(),
                            None => super::paths::find_paths(sp, graph, &start_id, &end_id)
                                .map_err(DbError::ExecutionError)?,
                        };
                        for path in found {
                            let last_id = path.vertices.last().cloned().unwrap_or_default();
                            let last_edge = path.edges.last().cloned().unwrap_or(Value::Null);
                            if let Some((coll_name, key)) = last_id.split_once('/') {
                                if let Ok(vertex_coll) = self.get_collection(coll_name) {
                                    if let Some(vertex_doc) = vertex_coll
                                        .get(key)
                                        .ok()
                                        .map(|d| d.to_value())
                                        .filter(|v| self.row_policy_permits(coll_name, v, ctx))
                                    {
                                        let mut new_ctx = ctx.clone();
                                        new_ctx.insert(sp.vertex_var.clone(), vertex_doc);
                                        if let Some(ref edge_var) = sp.edge_var {
                                            new_ctx.insert(edge_var.clone(), last_edge);
                                        }
                                        if let Some(ref pv) = sp.path_var {
                                            new_ctx.insert(
                                                pv.clone(),
                                                super::paths::path_to_json(&path),
                                            );
                                        }
                                        new_rows.push(new_ctx);
                                    }
                                }
                            }
                        }
                    }
                    rows = new_rows;
                    self.check_budget(rows.len())?;
                }
                BodyClause::Window(_) => {
                    return Err(DbError::ExecutionError(
                        "Window operations are only supported in STREAM definitions".to_string(),
                    ));
                }

                BodyClause::Collect(collect) => {
                    rows = self.execute_collect(collect, rows)?;
                    self.check_budget(rows.len())?;
                }

                BodyClause::Join(join_clause) => {
                    // Execute JOIN using appropriate strategy based on join type
                    let collection = self.get_collection(&join_clause.collection)?;

                    match join_clause.join_type {
                        JoinType::Semi | JoinType::Anti => {
                            let docs = self
                                .scan_bounded_with_policy(&join_clause.collection, &collection)?;
                            let hits = self.join_match_indices(
                                &rows,
                                &docs,
                                &join_clause.condition,
                                &join_clause.variable,
                                1,
                            );
                            let anti = matches!(join_clause.join_type, JoinType::Anti);
                            rows = rows
                                .into_iter()
                                .zip(hits)
                                .filter_map(|(row, indices)| {
                                    (indices.is_empty() == anti).then_some(row)
                                })
                                .collect();
                        }
                        JoinType::Asof => {
                            rows = self.execute_asof_join(rows, &collection, join_clause)?;
                        }
                        JoinType::Inner | JoinType::Left => {
                            // Standard LEFT/INNER JOIN: iterate left side, find matches on right.
                            // Scan the joined collection ONCE: it doesn't depend on the
                            // left row, and rescanning it per row turned every join into
                            // O(left × right) disk reads. Matching goes through
                            // join_match_indices (hash join for equi-conditions).
                            let all_docs = self
                                .scan_bounded_with_policy(&join_clause.collection, &collection)?;

                            let match_indices = self.join_match_indices(
                                &rows,
                                &all_docs,
                                &join_clause.condition,
                                &join_clause.variable,
                                usize::MAX,
                            );

                            let mut new_rows = Vec::new();

                            for (ctx, indices) in rows.iter().zip(match_indices) {
                                let matches: Vec<Value> =
                                    indices.iter().map(|&i| all_docs[i].clone()).collect();

                                // Handle INNER vs LEFT
                                match join_clause.join_type {
                                    JoinType::Inner => {
                                        if !matches.is_empty() {
                                            let mut new_ctx = ctx.clone();
                                            new_ctx.insert(
                                                join_clause.variable.clone(),
                                                Value::Array(matches),
                                            );
                                            new_rows.push(new_ctx);
                                        }
                                    }
                                    JoinType::Left => {
                                        let mut new_ctx = ctx.clone();
                                        new_ctx.insert(
                                            join_clause.variable.clone(),
                                            Value::Array(matches),
                                        );
                                        new_rows.push(new_ctx);
                                    }
                                    _ => unreachable!(),
                                }
                            }
                            rows = new_rows;
                            self.check_budget(rows.len())?;
                        }

                        JoinType::Right => {
                            // RIGHT JOIN: iterate right side, find matching left rows
                            // Keep all right rows, group left matches into array
                            let mut new_rows = Vec::new();
                            let all_right_docs = self
                                .scan_bounded_with_policy(&join_clause.collection, &collection)?;

                            // Transpose row→docs matches into doc→rows so the
                            // hash-join path serves RIGHT JOIN too (row order
                            // within each doc is preserved by ascending
                            // iteration).
                            let match_indices = self.join_match_indices(
                                &rows,
                                &all_right_docs,
                                &join_clause.condition,
                                &join_clause.variable,
                                usize::MAX,
                            );
                            let mut rows_per_doc: Vec<Vec<usize>> =
                                vec![Vec::new(); all_right_docs.len()];
                            for (row_idx, indices) in match_indices.iter().enumerate() {
                                for &doc_idx in indices {
                                    rows_per_doc[doc_idx].push(row_idx);
                                }
                            }

                            for (doc_idx, right_doc) in all_right_docs.into_iter().enumerate() {
                                // Convert matching left contexts to Values for grouping
                                let left_matches: Vec<Value> = rows_per_doc[doc_idx]
                                    .iter()
                                    .map(|&row_idx| {
                                        serde_json::to_value(&rows[row_idx])
                                            .unwrap_or(Value::Object(serde_json::Map::new()))
                                    })
                                    .collect();

                                // Create result: right doc + array of matching left rows
                                //  This mirrors LEFT JOIN behavior but from right perspective
                                let mut new_ctx = Context::default();
                                new_ctx.insert(join_clause.variable.clone(), right_doc);

                                // For RIGHT JOIN, we need a way to access left-side data
                                // Since we don't have a specific variable for it, we'll flatten the first match
                                // and put the rest in an array if there are multiple matches
                                if !left_matches.is_empty() {
                                    // Merge fields from first left match
                                    if let Value::Object(map) = &left_matches[0] {
                                        for (key, value) in map.iter() {
                                            new_ctx.insert(key.clone(), value.clone());
                                        }
                                    }
                                }
                                new_rows.push(new_ctx);
                            }
                            rows = new_rows;
                            self.check_budget(rows.len())?;
                        }

                        JoinType::FullOuter => {
                            // FULL OUTER JOIN: combination of LEFT and RIGHT
                            let mut new_rows = Vec::new();
                            let mut matched_right_indices = std::collections::HashSet::new();

                            // Find the left variable name from the first FOR clause
                            // This is needed for orphan right rows to include the left variable as null
                            let left_variable_name = clauses
                                .iter()
                                .find_map(|c| {
                                    if let BodyClause::For(for_clause) = c {
                                        Some(for_clause.variable.clone())
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or_else(|| "left".to_string());

                            let all_right_docs = self
                                .scan_bounded_with_policy(&join_clause.collection, &collection)?;

                            // Phase 1: LEFT JOIN part - iterate left, find right matches
                            let match_indices = self.join_match_indices(
                                &rows,
                                &all_right_docs,
                                &join_clause.condition,
                                &join_clause.variable,
                                usize::MAX,
                            );
                            for (ctx, indices) in rows.iter().zip(match_indices) {
                                let matches: Vec<Value> = indices
                                    .iter()
                                    .map(|&idx| {
                                        matched_right_indices.insert(idx);
                                        all_right_docs[idx].clone()
                                    })
                                    .collect();

                                // Always include left row (LEFT JOIN semantics)
                                let mut new_ctx = ctx.clone();
                                new_ctx.insert(join_clause.variable.clone(), Value::Array(matches));
                                new_rows.push(new_ctx);
                            }

                            // Phase 2: Add unmatched right rows (RIGHT JOIN part)
                            for (idx, right_doc) in all_right_docs.iter().enumerate() {
                                if !matched_right_indices.contains(&idx) {
                                    let mut new_ctx = Context::default();
                                    // Include left-side variable with null (no match)
                                    new_ctx.insert(left_variable_name.clone(), Value::Null);
                                    // Wrap right doc in array for consistency with Phase 1
                                    new_ctx.insert(
                                        join_clause.variable.clone(),
                                        Value::Array(vec![right_doc.clone()]),
                                    );
                                    new_rows.push(new_ctx);
                                }
                            }

                            rows = new_rows;
                            self.check_budget(rows.len())?;
                        }
                    }
                }
            }
            i += 1;
        }

        Ok((rows, stats))
    }
}

/// Bind `OLD` / `NEW` on a row from one write, as asked.
fn bind_old_new(ctx: &mut Context, bind_old: bool, bind_new: bool, write: RowWrite) {
    if bind_old {
        ctx.insert("OLD".to_string(), write.old.unwrap_or(Value::Null));
    }
    if bind_new {
        ctx.insert("NEW".to_string(), write.new.unwrap_or(Value::Null));
    }
}

fn count_write(stats: &mut MutationStats, write: &RowWrite) {
    if write.skipped {
        return;
    }
    if write.updated {
        stats.documents_updated += 1;
    } else {
        stats.documents_inserted += 1;
    }
}

/// The id a traversal's start or end vertex names: a string
/// (`"users/alice"`, or a document's `_id`) or the document itself.
fn vertex_id<'v>(value: &'v Value, which: &str) -> DbResult<&'v str> {
    match value {
        Value::String(id) => Ok(id),
        Value::Object(doc) => doc.get("_id").and_then(Value::as_str).ok_or_else(|| {
            DbError::ExecutionError(format!("{which} vertex: the document has no _id"))
        }),
        _ => Err(DbError::ExecutionError(format!(
            "{which} vertex must be a string (e.g., 'users/alice') or a document"
        ))),
    }
}

impl QueryExecutor<'_> {
    /// The documents of a traversal level's vertices, in the level's order:
    /// one batched read per vertex collection. `None` where the id names no
    /// collection the executor may read, or no stored document. With
    /// `fields`, only those are decoded.
    fn level_vertices(
        &self,
        level: &[&str],
        colls: &mut std::collections::HashMap<String, Option<crate::storage::Collection>>,
        fields: Option<&[String]>,
    ) -> Vec<Option<std::sync::Arc<Value>>> {
        let mut docs: Vec<Option<std::sync::Arc<Value>>> = vec![None; level.len()];
        // Grouped by collection. A level is nearly always of one, or of a
        // few in runs: the last group is tried first, then the others, with
        // no hashing per vertex.
        let mut by_coll: Vec<(&str, Vec<(usize, &str)>)> = Vec::new();
        for (at, id) in level.iter().enumerate() {
            let Some((coll, key)) = id.split_once('/') else {
                continue;
            };
            match by_coll.last_mut() {
                Some((name, wanted)) if *name == coll => wanted.push((at, key)),
                _ => match by_coll.iter_mut().find(|(name, _)| *name == coll) {
                    Some((_, wanted)) => wanted.push((at, key)),
                    None => {
                        let mut wanted = Vec::with_capacity(level.len() - at);
                        wanted.push((at, key));
                        by_coll.push((coll, wanted));
                    }
                },
            }
        }
        for (name, wanted) in by_coll {
            if !colls.contains_key(name) {
                colls.insert(name.to_string(), self.get_collection(name).ok());
            }
            let Some(Some(coll)) = colls.get(name) else {
                continue;
            };
            // A row policy reads the whole document.
            let fields = fields.filter(|_| !self.row_policy_applies(name));
            self.read_kept(coll, wanted, fields, &mut docs);
        }
        docs
    }

    /// `id`'s neighbours with their documents as `fields` reads them, from
    /// what is kept of them while neither the edges nor those documents'
    /// collections have been written, else read and kept. `None` when the
    /// edges are not read from an index.
    fn ends_with_vertices(
        &self,
        expander: &super::graph::EdgeExpander<'_>,
        around: &super::graph::neighbourhoods::Kept<
            std::sync::Arc<super::graph::neighbourhoods::Around>,
        >,
        id: &str,
        colls: &mut std::collections::HashMap<String, Option<crate::storage::Collection>>,
        fields: Option<&[String]>,
        edges: Option<Option<&[String]>>,
    ) -> Option<std::sync::Arc<super::graph::neighbourhoods::Around>> {
        let current = expander.local(id);
        if let Some(found) = around.get(current).filter(|found| found.current()) {
            return Some(found);
        }
        // Noted before anything is read: see `storage::kept`.
        let seen = around.epoch();
        // With the edges: each neighbour's edge, read by the key the index
        // names, in one batch.
        let (ends, edge_docs): (Vec<std::sync::Arc<str>>, Vec<Option<std::sync::Arc<Value>>>) =
            match edges {
                Some(edge_fields) => {
                    let steps = expander.far_steps(id)?;
                    let keys: Vec<(usize, &str)> = steps
                        .iter()
                        .enumerate()
                        .map(|(at, (_, key))| (at, key.as_ref()))
                        .collect();
                    let mut docs = vec![None; steps.len()];
                    self.read_kept(expander.edges(), keys, edge_fields, &mut docs);
                    (steps.iter().map(|(to, _)| to.clone()).collect(), docs)
                }
                None => {
                    let ends = expander.far_ends(id)?;
                    (ends.iter().cloned().collect(), vec![None; ends.len()])
                }
            };
        // The generations are read before the documents: a write in between
        // leaves an entry that is never used, not one that is stale.
        let mut stamps: Vec<(std::sync::Arc<crate::storage::keyspace::KsState>, u64)> = Vec::new();
        for end in ends.iter() {
            let Some((name, _)) = end.split_once('/') else {
                continue;
            };
            if !colls.contains_key(name) {
                colls.insert(name.to_string(), self.get_collection(name).ok());
            }
            if let Some(Some(coll)) = colls.get(name) {
                let state = coll.ks.state();
                if !stamps
                    .iter()
                    .any(|(known, _)| std::sync::Arc::ptr_eq(known, state))
                {
                    stamps.push((state.clone(), state.write_generation()));
                }
            }
        }
        let ids: Vec<&str> = ends.iter().map(|end| end.as_ref()).collect();
        let docs = self.level_vertices(&ids, colls, fields);
        let size = ends.iter().map(|end| end.len() + 32).sum();
        let entry = std::sync::Arc::new(super::graph::neighbourhoods::Around::new(
            stamps,
            ends.iter()
                .cloned()
                .zip(docs)
                .zip(edge_docs)
                .map(|((end, doc), edge)| (end, doc, edge))
                .collect(),
        ));
        around.put(current, &entry, size, seen);
        Some(entry)
    }

    /// Read the documents `wanted` (position in `docs`, key) of `coll` into
    /// `docs`, with `fields` only when given: from what earlier queries
    /// read of them while the collection has not been written since, else
    /// from storage in one batch.
    fn read_kept(
        &self,
        coll: &crate::storage::Collection,
        wanted: Vec<(usize, &str)>,
        fields: Option<&[String]>,
        docs: &mut [Option<std::sync::Arc<Value>>],
    ) {
        let kept = super::graph::neighbourhoods::vertices(coll.ks.state(), fields);
        let mut missing: Vec<(usize, &str)> = Vec::new();
        match &kept {
            Some(kept) => {
                // Not a read of stored keys: the range rule, for a
                // transaction that checks its reads.
                coll.note_range_read();
                for (at, key) in &wanted {
                    match kept.get(key) {
                        Some(doc) => docs[*at] = Some(doc),
                        None => missing.push((*at, key)),
                    }
                }
            }
            None => missing = wanted,
        }
        if missing.is_empty() {
            return;
        }
        let seen = kept.as_ref().map(|kept| kept.epoch());
        let keys: Vec<&str> = missing.iter().map(|(_, key)| *key).collect();
        let found = match fields {
            Some(fields) => coll.get_values_projected(&keys, fields),
            None => coll.get_values(&keys),
        };
        let Ok(found) = found else {
            return;
        };
        for ((at, key), doc) in missing.iter().zip(found) {
            let Some(doc) = doc.map(std::sync::Arc::new) else {
                continue;
            };
            if let Some(kept) = &kept {
                // About what its JSON text would take.
                let size = 48 * doc.as_object().map_or(1, |o| o.len().max(1));
                kept.put(key, &doc, size, seen.unwrap_or_default());
            }
            docs[*at] = Some(doc);
        }
    }

    /// `id` without this executor's database, as edges name their vertices
    /// (see `graph::local_id`).
    fn local_vertex_id(&self, id: &str) -> String {
        let prefix = self
            .database
            .as_deref()
            .map(|db| format!("{db}:"))
            .unwrap_or_default();
        super::graph::local_id(id, &prefix).to_string()
    }
}

#[cfg(test)]
mod recv_sharded_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn timeout_when_sender_never_sends() {
        // Hold the sender open but never send → recv_timeout elapses →
        // a bounded 504-mapped Timeout, not an indefinite park.
        let (_tx, rx) = std::sync::mpsc::sync_channel::<DbResult<u32>>(1);
        let err = recv_sharded_with(rx, "insert", Duration::from_millis(50)).unwrap_err();
        assert!(matches!(err, DbError::Timeout(_)), "got {err:?}");
    }

    #[test]
    fn disconnected_when_sender_dropped() {
        // Sender dropped without sending (e.g. spawned task panicked) →
        // InternalError, distinct from the timeout case.
        let (tx, rx) = std::sync::mpsc::sync_channel::<DbResult<u32>>(1);
        drop(tx);
        let err = recv_sharded_with(rx, "update", Duration::from_secs(10)).unwrap_err();
        assert!(matches!(err, DbError::InternalError(_)), "got {err:?}");
    }

    #[test]
    fn passes_through_inner_result() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<DbResult<u32>>(1);
        tx.send(Ok(7)).unwrap();
        assert_eq!(
            recv_sharded_with(rx, "remove", Duration::from_secs(10)).unwrap(),
            7
        );
    }
}
