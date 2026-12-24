//! Main execution entry points for SDBQL executor.
//!
//! This module contains:
//! - execute: Main query execution
//! - execute_with_stats: Query execution with mutation statistics

use std::collections::HashSet;

use serde_json::Value;

use super::super::types::{Context, MutationStats, QueryExecutionResult};
use super::super::window::{contains_window_functions, extract_window_functions};
use super::super::{CollectTop, QueryExecutor, ValueSet};
use crate::error::{DbError, DbResult};
use crate::sdbql::ast::*;

fn page_result(results: Vec<Value>, start: usize, size: usize, total: usize) -> Vec<Value> {
    let number = start / size + 1;
    let pages = total.div_ceil(size);
    let mut out =
        serde_json::json!({"page":number,"pages":pages,"total":total,"has_more":number<pages});
    out["items"] = Value::Array(results);
    vec![out]
}

struct OrderedPage {
    collection: crate::storage::Collection,
    index: String,
    prefix: Option<Value>,
    total_key: Option<String>,
}

fn first_row_spec(expr: &Expression) -> Option<&WindowSpec> {
    fn simple(expr: &Expression) -> bool {
        match expr {
            Expression::Variable(_) | Expression::Literal(_) | Expression::BindVariable(_) => true,
            Expression::FieldAccess(base, _) => simple(base),
            _ => false,
        }
    }
    let Expression::BinaryOp {
        left,
        op: BinaryOperator::Equal,
        right,
    } = expr
    else {
        return None;
    };
    let Expression::WindowFunctionCall {
        function,
        arguments,
        over_clause,
    } = left.as_ref()
    else {
        return None;
    };
    (function.eq_ignore_ascii_case("ROW_NUMBER")
        && arguments.is_empty()
        && matches!(right.as_ref(), Expression::Literal(v) if v.as_i64() == Some(1))
        && over_clause.frame.is_none()
        && over_clause.partition_by.iter().all(simple)
        && over_clause.order_by.iter().all(|(e, _)| simple(e)))
    .then_some(over_clause)
}

impl<'a> QueryExecutor<'a> {
    /// Fold a plain scan into stable QUALIFY winners. Policy checks precede
    /// user expressions. The usual pipeline owns joins, samples and hints.
    fn stream_first_rows(&self, query: &Query, outer: &Context) -> DbResult<Option<Vec<Context>>> {
        use super::super::{compare_values, hash_value, values_equal};
        use std::{
            collections::HashMap,
            hash::{Hash, Hasher},
        };
        let Some(spec) = query.qualify.as_ref().and_then(first_row_spec) else {
            return Ok(None);
        };
        let [BodyClause::For(source), stages @ ..] = query.body_clauses.as_slice() else {
            return Ok(None);
        };
        if !self.stream_collect
            || !super::guards::is_plain_collection_loop(source, super::guards::ForLoopAllow::PLAIN)
            || stages.iter().any(|c| match c {
                BodyClause::Filter(f) => {
                    expression_mutates(&f.expression) || contains_window_functions(&f.expression)
                }
                BodyClause::Let(l) => expression_mutates(&l.expression),
                _ => true,
            })
        {
            return Ok(None);
        }
        let Some(collection) = self.scan_collect_source(source, std::slice::from_ref(outer)) else {
            return Ok(None);
        };
        let gate = self.row_policy_gate(&source.collection);
        let mut buckets: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut winners: Vec<(usize, Context)> = Vec::new();
        let mut ordinal = 0usize;
        let mut passes = vec![(0, 0); stages.len()];
        let mut visit = |doc: Value| -> DbResult<()> {
            ordinal += 1;
            if ordinal.is_multiple_of(4096) {
                self.check_budget(winners.len())?;
            }
            if gate
                .as_ref()
                .is_some_and(|g| !self.row_policy_allows(g, &doc, outer))
            {
                return Ok(());
            }
            let mut ctx = outer.clone();
            ctx.insert(source.variable.clone(), doc);
            if !self.run_stages(stages, &mut ctx, &mut passes)? {
                return Ok(());
            }
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            for expr in spec
                .partition_by
                .iter()
                .chain(spec.order_by.iter().map(|(e, _)| e))
            {
                if self.resolve_ref(expr, &ctx).is_none() {
                    self.evaluate_expr_with_context(expr, &ctx)?;
                    return Err(DbError::InternalError("Expected simple window key".into()));
                }
            }
            for e in &spec.partition_by {
                hash_value(self.resolve_ref(e, &ctx).unwrap()).hash(&mut hash);
            }
            let bucket = buckets.entry(hash.finish()).or_default();
            for &i in bucket.iter() {
                let prev = &winners[i].1;
                if !spec.partition_by.iter().all(|e| {
                    values_equal(
                        self.resolve_ref(e, &ctx).unwrap(),
                        self.resolve_ref(e, prev).unwrap(),
                    )
                }) {
                    continue;
                }
                for (e, asc) in &spec.order_by {
                    let cmp = compare_values(
                        self.resolve_ref(e, &ctx).unwrap(),
                        self.resolve_ref(e, prev).unwrap(),
                    );
                    if !cmp.is_eq() {
                        if cmp.is_lt() == *asc {
                            winners[i] = (ordinal, ctx);
                        }
                        break;
                    }
                }
                return Ok(());
            }
            bucket.push(winners.len());
            winners.push((ordinal, ctx));
            Ok(())
        };
        let keys = match stages {
            [BodyClause::Filter(f)] if gate.is_none() => {
                self.latest_index_keys(&collection, &source.variable, &f.expression, spec, outer)?
            }
            _ => None,
        };
        let indexed = match stages.first() {
            Some(BodyClause::Filter(f)) if keys.is_none() => self.lookup_index_for_filter_limited(
                &collection,
                &f.expression,
                &source.variable,
                outer,
                None,
            ),
            _ => None,
        };
        if let Some((keys, snapshot)) = keys {
            for chunk in keys.chunks(512) {
                for doc in collection.get_many_at(&snapshot, chunk)? {
                    visit(doc.into_value())?;
                }
            }
        } else if let Some((docs, _, _)) = indexed {
            self.check_budget(docs.len())?;
            for doc in docs {
                visit(doc.into_value())?;
            }
        } else {
            collection.for_each_value(None, &mut visit)?;
        }
        self.check_budget(winners.len())?;
        winners.sort_unstable_by_key(|r| r.0);
        Ok(Some(winners.into_iter().map(|(_, ctx)| ctx).collect()))
    }

    fn flatten_identity_source(&self, q: &Query, bindings: &Context) -> Option<Query> {
        let [BodyClause::For(source), BodyClause::Filter(_), ..] = q.body_clauses.as_slice() else {
            return None;
        };
        let Expression::Subquery(inner) = source.source_expression.as_ref()? else {
            return None;
        };
        if source.options.is_some()
            || source.sample.is_some()
            || source.system_time.is_some()
            || source.valid_time.is_some()
            || q.has_mutations()
            || q.needs_full_pipeline()
            || !super::guards::query_allows_fast_path(inner, super::guards::QueryAllow::BARE)
        {
            return None;
        }
        let [BodyClause::For(scan)] = inner.body_clauses.as_slice() else {
            return None;
        };
        let ret = inner.return_clause.as_ref()?;
        if ret.distinct
            || !matches!(&ret.expression,Expression::Variable(name) if name==&scan.variable)
            || !super::guards::is_plain_collection_loop(scan, super::guards::ForLoopAllow::PLAIN)
            || !self.collection_allows_fast_path(&scan.collection, Some(bindings))
            || self
                .scan_collect_source(scan, std::slice::from_ref(bindings))
                .is_none()
        {
            return None;
        }
        let mut flat = q.clone();
        let mut plain = scan.clone();
        plain.variable = source.variable.clone();
        flat.body_clauses[0] = BodyClause::For(plain.clone());
        if let Some(first) = flat.for_clauses.first_mut() {
            *first = plain;
        }
        Some(flat)
    }

    /// Execute query and return results
    pub fn execute(&self, query: &Query) -> DbResult<Vec<Value>> {
        let result = self.execute_with_stats(query)?;
        Ok(result.results)
    }

    /// Execute query and return full results with mutation statistics
    pub fn execute_with_stats(&self, query: &Query) -> DbResult<QueryExecutionResult> {
        let _reads = crate::storage::collection::index_drops::IndexReads::begin();
        let _unlogged = match self.replication {
            Some(log) if self.database.is_some() && query.has_mutations() => log.watch(),
            _ => None,
        };
        // Writes may inspect stored rows through uninstrumented writer handles.
        if self.document_reads.is_some() && query.has_mutations() {
            self.unmeasured_read();
        }
        // Memo tables and the Argon2 budget are per query: an executor reused
        // for a second query must not see the first one's row-policy gates.
        self.reset_query_caches();
        // A read-only query may reuse a subquery's rows while the bindings it
        // reads are unchanged; a writing one re-reads per row, since its own
        // writes can change what the subquery sees.
        self.caches
            .enable_reuse(self.reuse_within_query && !query.has_mutations());
        crate::sdbql::executor::builtins::crypto::reset_query_budget();
        // A plan that depends on bind values (`SORT x @dir`, `@show OR …`)
        // is chosen from a copy with them resolved; the shared tree stays as
        // parsed.
        let bound = self.bound_plan_copy(query)?;
        let query = bound.as_ref().unwrap_or(query);
        self.note_columnar_tags(query)?;
        // Handle CREATE MATERIALIZED VIEW
        if let Some(ref clause) = query.create_materialized_view_clause {
            return self.execute_create_materialized_view(clause);
        }

        // Handle REFRESH MATERIALIZED VIEW
        if let Some(ref clause) = query.refresh_materialized_view_clause {
            return self.execute_refresh_materialized_view(clause);
        }

        // A top-level query starts with no bindings; CTEs and pre-FOR LETs are
        // part of its prelude. Bind variables are read from `self.bind_vars` by
        // the evaluator and never copied into the context, which is cloned per
        // row: a 3 MB `@rows` iterated 20k times was 60 GB, and the server was
        // OOM-killed.
        let outcome = self.execute_query_with_bindings(query, Context::default())?;
        // A FILTER that named a function that does not exist, or a bind
        // variable that was not sent, dropped its rows: the query is wrong,
        // not empty.
        if let Some(mistake) = self.filter_mistake() {
            return Err(mistake);
        }
        // A transaction that tracks its reads and has just read a document
        // at a second revision cannot commit: say so now rather than then.
        if let Some(conflict) = self
            .tx_writer
            .as_ref()
            .and_then(|tw| tw.reads.as_ref())
            .and_then(|reads| reads.conflict())
        {
            return Err(DbError::TransactionConflict(conflict));
        }
        Ok(outcome)
    }

    /// Execute a query block against a set of outer bindings.
    ///
    /// This is the single entry point that understands a *whole* query: set
    /// operations, the `WITH` prelude, pre-FOR `LET`s, and then the execution
    /// pipeline. Anything that runs a nested query block (CTE bodies, set
    /// operation operands, recursive steps, correlated subqueries) goes through
    /// here, so none of them can silently lose a clause.
    pub(in crate::sdbql::executor) fn execute_query_with_bindings(
        &self,
        query: &Query,
        bindings: Context,
    ) -> DbResult<QueryExecutionResult> {
        // `EXPLAIN` is the whole result: the plan, not the rows. The flag is
        // taken off the clone before the plan is built, or explaining would
        // explain an explain and never stop.
        if query.explain.is_some() {
            return self.execute_explain(query);
        }

        // Set operations: this query block is combined with further blocks
        // (`q1 UNION q2`, `q1 INTERSECT q2`, `q1 EXCEPT q2`, ...). Each operand
        // is executed independently, then combined in list order.
        if !query.set_operations.is_empty() {
            return self.execute_set_operations(query, bindings);
        }

        let mut bindings = bindings;
        self.bind_ctes(query, &mut bindings)?;
        self.bind_pre_for_lets(query, &mut bindings)?;
        self.execute_with_initial_bindings(query, bindings)
    }

    /// The plan of `query` as its one result row.
    ///
    /// Plan-only explains do not run the query. `EXPLAIN ANALYZE` of a read
    /// is the profiled plan (`explain`). A writing query is run once, so the
    /// writes happen, and the plan is then the shape: profiling it as well
    /// would run the writes a second time.
    fn execute_explain(&self, query: &Query) -> DbResult<QueryExecutionResult> {
        let mode = query.explain.unwrap_or(ExplainMode::Plan);
        let mut inner = query.clone();
        inner.explain = None;
        let (plan, mutations) = match mode {
            ExplainMode::Plan | ExplainMode::Advisor => {
                (self.explain_plan(&inner)?, MutationStats::new())
            }
            ExplainMode::Analyze if inner.has_mutations() || inner.has_unstageable_writes() => {
                let ran = self.execute_with_stats(&inner)?;
                let mut plan = self.explain_plan(&inner)?;
                plan.plan_only = false;
                plan.warnings.insert(
                    0,
                    "ANALYZE ran this writing query. Timings are not measured, because measuring \
                     them would run the writes a second time. This result is the plan, not the rows."
                        .to_string(),
                );
                (plan, ran.mutations)
            }
            ExplainMode::Analyze => (self.explain(&inner)?, MutationStats::new()),
        };
        let mut result = serde_json::to_value(&plan)?;
        if mode == ExplainMode::Advisor {
            let mut advice = Vec::new();
            for c in &plan.collections {
                if c.access_type != "full_scan" {
                    continue;
                }
                let hint = if c.subquery.is_none() && !plan.filters.is_empty() {
                    format!(
                        "Check a selective index for {} against FILTER {}.",
                        c.variable,
                        plan.filters
                            .iter()
                            .map(|f| f.expression.as_str())
                            .collect::<Vec<_>>()
                            .join(" AND ")
                    )
                } else {
                    "If only a subset is needed, add a selective FILTER before processing rows."
                        .into()
                };
                advice.push(serde_json::json!({"kind":"full_scan","collection":c.name,"documents":c.documents_count,"suggestion":hint}));
            }
            if let Some(sort) = &plan.sort {
                if sort.index.is_none() {
                    advice.push(serde_json::json!({"kind":"sort","suggestion":format!("Check whether an ordered index can supply SORT {} {}.",sort.field,sort.direction)}));
                }
            }
            if plan.limit.as_ref().is_some_and(|l| l.offset >= 1000) {
                advice.push(serde_json::json!({"kind":"offset","suggestion":"Use a stable sort and resume from the last key to avoid skipping earlier pages."}));
            }
            result["advice"] = Value::Array(advice);
        }
        Ok(QueryExecutionResult {
            results: vec![result],
            mutations,
        })
    }

    /// Evaluate this block's `WITH` clause into `bindings`.
    ///
    /// CTEs are evaluated sequentially so later ones can reference earlier ones.
    fn bind_ctes(&self, query: &Query, bindings: &mut Context) -> DbResult<()> {
        let Some(ref with_clause) = query.with_clause else {
            return Ok(());
        };

        for cte in &with_clause.ctes {
            let rows = if cte.recursive {
                self.execute_recursive_cte(cte, bindings)?
            } else {
                self.execute_query_with_bindings(&cte.query, bindings.clone())?
                    .results
            };
            tracing::debug!("CTE '{}' returned {} results", cte.name, rows.len());
            // Stored as an array so `FOR x IN cte_name` can iterate it
            bindings.insert(cte.name.clone(), Value::Array(rows));
        }

        Ok(())
    }

    /// Evaluate the `LET`s that precede the first `FOR` (evaluated once).
    fn bind_pre_for_lets(&self, query: &Query, bindings: &mut Context) -> DbResult<()> {
        let mut remaining = query.let_clauses.as_slice();
        while let Some((head, rest)) = remaining.split_first() {
            let n = self.share_collect(remaining, bindings, |_, _| {})?;
            if n == 0 {
                self.bind_let(head, bindings)?;
                remaining = rest;
            } else {
                remaining = &remaining[n..];
            }
        }
        Ok(())
    }

    /// Evaluate a LIMIT clause to `(offset, count)`. A `None` count means the
    /// query has no upper bound (`OFFSET n` without `LIMIT`) — callers must not
    /// stand in a maximum, because the count reaches storage as a scan size.
    ///
    /// Each must be a whole number at least 0. A double that is whole counts
    /// as its integer (`CEIL`, `FLOOR` and `/` return doubles: `LIMIT
    /// (CEIL(n / 20) - 1) * 20, 20`); anything else is an error. It used to
    /// read as 0, which turned an offset of `40.0` into the first page.
    /// A fast path that cannot use the clause declines (`.ok()?`) and leaves
    /// the error to the general path.
    pub(in crate::sdbql::executor) fn eval_limit(
        &self,
        limit: &LimitClause,
        ctx: &Context,
    ) -> DbResult<(usize, Option<usize>)> {
        let eval = |expr, what: &str| -> DbResult<usize> {
            let value = self.evaluate_expr_with_context(expr, ctx)?;
            limit_number(&value).ok_or_else(|| {
                DbError::ExecutionError(format!(
                    "LIMIT {what} must be a whole number of at least 0, not {}",
                    value.to_string().chars().take(60).collect::<String>()
                ))
            })
        };
        let offset = eval(&limit.offset, "offset")?;
        let count = match &limit.count {
            Some(expr) => Some(eval(expr, "count")?),
            None => None,
        };
        if limit.paginate {
            let size = count
                .filter(|n| *n > 0)
                .ok_or_else(|| DbError::ExecutionError("PAGINATE size must be positive".into()))?;
            let start = offset
                .checked_sub(1)
                .and_then(|i| i.checked_mul(size))
                .ok_or_else(|| {
                    DbError::ExecutionError("Invalid PAGINATE page or offset overflow".into())
                })?;
            return Ok((start, Some(size)));
        }
        Ok((offset, count))
    }

    /// Execute the optimization + body-clause + sort/limit/return pipeline against a
    /// fully-built initial binding set, then apply `RETURN DISTINCT`.
    ///
    /// Deduplication lives here rather than in the pipeline because the pipeline
    /// returns from a dozen fast paths, and every one of them must honour
    /// `DISTINCT` (a columnar collection used to ignore it).
    pub(super) fn execute_with_initial_bindings(
        &self,
        query: &Query,
        initial_bindings: Context,
    ) -> DbResult<QueryExecutionResult> {
        let mut result = self.execute_pipeline(query, initial_bindings)?;
        if query.return_clause.as_ref().is_some_and(|rc| rc.distinct) {
            result.results = dedupe_values(result.results);
        }
        Ok(result)
    }

    /// The execution pipeline itself. Shared by top-level queries and the
    /// subquery executor so subqueries get the same fast paths (e.g. the
    /// `_key` index-sorted shortcut for SORT+LIMIT).
    fn execute_pipeline(
        &self,
        query: &Query,
        initial_bindings: Context,
    ) -> DbResult<QueryExecutionResult> {
        // An identity subquery contributes no row transformation. Treat
        // its source as the outer loop so leading filters reach the planner.
        if let Some(flat) = self.flatten_identity_source(query, &initial_bindings) {
            return self.execute_pipeline(&flat, initial_bindings);
        }
        // Window functions need every row that reaches them, so they rule
        // out the fast paths that stop reading early or skip the pipeline.
        // They may sit in RETURN, in a body LET, or in a LET after SORT/LIMIT.
        let return_has_windows = query
            .return_clause
            .as_ref()
            .is_some_and(|rc| contains_window_functions(&rc.expression));
        let late_lets_have_windows = query
            .post_limit_lets
            .iter()
            .any(|l| contains_window_functions(&l.expression));
        let body_has_windows = query.body_clauses.iter().any(|c| match c {
            BodyClause::Let(l) => contains_window_functions(&l.expression),
            _ => false,
        });
        let qualify_has_windows = query
            .qualify
            .as_ref()
            .is_some_and(contains_window_functions);
        // Same test as `has_window_functions`, which EXPLAIN uses.
        let has_windows =
            return_has_windows || late_lets_have_windows || body_has_windows || qualify_has_windows;
        // QUALIFY and SAMPLE change the row set a fast path would return.
        let full_pipeline = query.needs_full_pipeline();
        let page = if let Some(limit) = query.limit_clause.as_ref().filter(|l| l.paginate) {
            let (start, size) = self.eval_limit(limit, &initial_bindings)?;
            Some((start, size.unwrap()))
        } else {
            None
        };

        if let Some((for_clause, fields)) =
            crate::sdbql::executor::projection::scan_projection(query)
        {
            self.record_scan_projection(for_clause, fields);
        }
        if let Some((for_clause, paths)) = crate::sdbql::executor::projection::scan_paths(query) {
            self.record_scan_paths(for_clause, paths);
        }
        if let Some((traversal, fields)) =
            crate::sdbql::executor::projection::traversal_projection(query)
        {
            self.record_traversal_projection(traversal, fields);
        }
        if let Some((traversal, fields)) =
            crate::sdbql::executor::projection::traversal_edge_projection(query)
        {
            self.record_traversal_edge_projection(traversal, fields);
        }

        // `SORT DISTANCE(…) LIMIT n` served from a geo index. Windows need
        // every row, so they rule it out like the other fast paths.
        if !has_windows && !full_pipeline {
            if let Some(result) = self.try_geo_sort_limit(query, &initial_bindings)? {
                return Ok(result);
            }
            // `FILTER v.f == x COLLECT WITH COUNT` counted from the index.
            if let Some(result) = self.try_index_count(query, &initial_bindings)? {
                return Ok(result);
            }
        }

        // Optimization: Streaming bulk INSERT for range-based FOR loops
        // Pattern: FOR i IN start..end INSERT {...} INTO collection [RETURN ...]
        // This avoids materializing millions of row contexts in memory
        if !full_pipeline {
            if let Some((results, insert_count)) =
                self.try_streaming_bulk_insert(query, &initial_bindings)?
            {
                return Ok(QueryExecutionResult {
                    results,
                    mutations: MutationStats {
                        documents_inserted: insert_count,
                        documents_updated: 0,
                        documents_removed: 0,
                    },
                });
            }

            // `FOR x IN c FILTER … REMOVE x IN c`: the FILTERs checked on the
            // stored bytes, only the keys held, one batch delete.
            if let Some(removed) = self.try_scan_remove(query, &initial_bindings)? {
                return Ok(QueryExecutionResult {
                    results: Vec::new(),
                    mutations: MutationStats {
                        documents_inserted: 0,
                        documents_updated: 0,
                        documents_removed: removed,
                    },
                });
            }

            // Optimization: Columnar aggregation queries
            // Pattern: FOR x IN columnar_collection COLLECT AGGREGATE ... RETURN ...
            if let Some(results) = self.try_columnar_aggregation(query, &initial_bindings)? {
                return Ok(QueryExecutionResult {
                    results,
                    mutations: MutationStats::new(),
                });
            }
        }

        if let Some(page) = self.try_ordered_page(query, &initial_bindings)? {
            return Ok(page);
        }

        // Optimization: Use index for SORT + LIMIT if available
        // Pattern: FOR var IN collection [LET v = ...]* SORT var.field LIMIT n RETURN ...
        // The body must be a single FOR (on a real collection) optionally followed by
        // LET clauses. LET clauses are evaluated *after* limiting so a per-row
        // correlated subquery (e.g. `LET org = (FOR ... FILTER ... RETURN ...)`)
        // runs at most `offset + count` times instead of once per document.
        if let (Some(sort), Some(limit)) = (&query.sort_clause, &query.limit_clause) {
            if sort.fields.len() == 1
                && !has_windows
                && !full_pipeline
                && query.post_limit_lets.is_empty()
            {
                let body = query.body_clauses.as_slice();
                let head_is_for = matches!(body.first(), Some(BodyClause::For(_)));
                let tail_is_lets = body.iter().skip(1).all(|c| matches!(c, BodyClause::Let(_)));
                if head_is_for && tail_is_lets {
                    if let Some(BodyClause::For(for_clause)) = body.first() {
                        // Only when the FOR iterates a collection (no source_expression)
                        // and matches against a real collection name (not a LET-bound array).
                        // A row policy is applied by the scan in
                        // `get_for_source_docs`; the index read here would
                        // return unfiltered rows (audit H2).
                        let iterates_collection = for_clause.source_expression.is_none()
                            && for_clause
                                .source_variable
                                .as_ref()
                                .is_none_or(|s| s == &for_clause.collection)
                            && !initial_bindings.contains_key(&for_clause.collection)
                            && !self.row_policy_applies(&for_clause.collection)
                            && !self.tx_wrote(&for_clause.collection);

                        let (sort_expr, sort_asc) = &sort.fields[0];
                        if iterates_collection {
                            // Evaluate limit expressions. An unbounded count
                            // (`OFFSET n` with no `LIMIT`) fetches everything.
                            let (limit_offset, limit_count) =
                                self.eval_limit(limit, &initial_bindings)?;

                            // Check for overflow in limit_offset + limit_count
                            let max_fetch = match limit_count {
                                Some(count) => match limit_offset.checked_add(count) {
                                    Some(sum) => Some(sum),
                                    None => {
                                        return Ok(QueryExecutionResult {
                                            results: vec![],
                                            mutations: MutationStats::new(),
                                        });
                                    }
                                },
                                None => None,
                            };

                            // Check if sort expression is a simple field access on the loop variable
                            if let Expression::FieldAccess(base, field) = sort_expr {
                                if let Expression::Variable(var) = base.as_ref() {
                                    if var == &for_clause.variable {
                                        if let Ok(collection) =
                                            self.get_collection(&for_clause.collection)
                                        {
                                            // `OFFSET n` alone leaves `max_fetch` unbounded;
                                            // the ceiling bounds it instead.
                                            let max_fetch =
                                                Some(max_fetch.map_or(
                                                    self.max_intermediate_rows() + 1,
                                                    |n| n.min(self.max_intermediate_rows() + 1),
                                                ));
                                            if let Some(docs) = self.sorted_values(
                                                for_clause,
                                                &collection,
                                                field,
                                                *sort_asc,
                                                max_fetch,
                                            ) {
                                                self.check_budget(docs.len())?;
                                                let start = limit_offset.min(docs.len());
                                                let end = match limit_count {
                                                    Some(count) => {
                                                        start.saturating_add(count).min(docs.len())
                                                    }
                                                    None => docs.len(),
                                                };
                                                let docs = docs.skip(start).take(end - start);

                                                // Collect trailing LET clauses (already
                                                // validated above as the only non-FOR body
                                                // entries).
                                                let lets: Vec<&LetClause> = body
                                                    .iter()
                                                    .skip(1)
                                                    .filter_map(|c| match c {
                                                        BodyClause::Let(l) => Some(l),
                                                        _ => None,
                                                    })
                                                    .collect();

                                                let results = if let Some(ref return_clause) =
                                                    query.return_clause
                                                {
                                                    let results: DbResult<Vec<Value>> = docs
                                                        .map(|doc| {
                                                            let mut ctx = initial_bindings.clone();
                                                            ctx.insert(
                                                                for_clause.variable.clone(),
                                                                doc,
                                                            );
                                                            for let_clause in &lets {
                                                                self.bind_let(
                                                                    let_clause, &mut ctx,
                                                                )?;
                                                            }
                                                            self.evaluate_expr_with_context(
                                                                &return_clause.expression,
                                                                &ctx,
                                                            )
                                                        })
                                                        .collect();
                                                    results?
                                                } else {
                                                    vec![]
                                                };
                                                return Ok(QueryExecutionResult {
                                                    results,
                                                    mutations: MutationStats::new(),
                                                });
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // `FILTER v.a == x SORT v.b LIMIT n` read in order from an index on
        // `[a, b]`, stopping at the n-th row (see `index_sort`).
        if !has_windows && !full_pipeline {
            if let Some(result) = self.try_index_sort_limit(query, &initial_bindings)? {
                return Ok(result);
            }
            // The same through a compound index whose order is not the
            // SORT's: streamed, holding only the rows the LIMIT can keep
            // (see `index_top_k`).
            if let Some(result) = self.try_index_top_k(query, &initial_bindings)? {
                return Ok(result);
            }
        }

        // Optimization: Use index for SORT (without LIMIT) if available
        // Check if query is: FOR var IN collection SORT var.field RETURN ...
        if let Some(sort) = &query.sort_clause {
            if query.limit_clause.is_none()
                && query.body_clauses.len() == 1
                && !has_windows
                && !full_pipeline
                && query.post_limit_lets.is_empty()
            {
                if let Some(BodyClause::For(for_clause)) = query.body_clauses.first() {
                    // Same row-policy exclusion as the SORT + LIMIT path; and
                    // like it, never for a time clause or a sharded collection,
                    // which this index read of the local collection answered
                    // with nothing (`FOR d IN sharded SORT d._key` was empty).
                    if sort.fields.len() == 1
                        && !self.row_policy_applies(&for_clause.collection)
                        && !self.tx_wrote(&for_clause.collection)
                        && for_clause.system_time.is_none()
                        && for_clause.valid_time.is_none()
                        && !self.is_sharded(&for_clause.collection)
                    {
                        let (sort_expr, sort_asc) = &sort.fields[0];

                        if let Expression::FieldAccess(base, field) = sort_expr {
                            if let Expression::Variable(var) = base.as_ref() {
                                if var == &for_clause.variable {
                                    if let Ok(collection) =
                                        self.get_collection(&for_clause.collection)
                                    {
                                        if let Some(docs) = self.sorted_values(
                                            for_clause,
                                            &collection,
                                            field,
                                            *sort_asc,
                                            self.scan_cap(),
                                        ) {
                                            self.check_budget(docs.len())?;
                                            let results = if let Some(ref return_clause) =
                                                query.return_clause
                                            {
                                                let results: DbResult<Vec<Value>> = docs
                                                    .map(|doc| {
                                                        let mut ctx = initial_bindings.clone();
                                                        ctx.insert(
                                                            for_clause.variable.clone(),
                                                            doc,
                                                        );
                                                        self.evaluate_expr_with_context(
                                                            &return_clause.expression,
                                                            &ctx,
                                                        )
                                                    })
                                                    .collect();
                                                results?
                                            } else {
                                                docs.collect()
                                            };
                                            return Ok(QueryExecutionResult {
                                                results,
                                                mutations: MutationStats::new(),
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Optimization: Direct scan for simple FOR + [LIMIT] + RETURN var
        // Pattern: FOR var IN collection [LIMIT n] RETURN var
        // Skips the entire Context/HashMap machinery
        if !full_pipeline
            && query.body_clauses.len() == 1
            && query.sort_clause.is_none()
            && query.let_clauses.is_empty()
            && query.post_limit_lets.is_empty()
        {
            if let Some(BodyClause::For(for_clause)) = query.body_clauses.first() {
                if for_clause.source_expression.is_none() {
                    if let Some(ref return_clause) = query.return_clause {
                        if let Expression::Variable(ref var) = return_clause.expression {
                            if var == &for_clause.variable {
                                let source_name = for_clause
                                    .source_variable
                                    .as_ref()
                                    .unwrap_or(&for_clause.collection);

                                // A row-policy scan must go through
                                // `get_for_source_docs`, which filters it;
                                // so must a SYSTEM_TIME / VALID_TIME scan,
                                // which this shortcut read as today's rows
                                // (card #994). A sharded collection is read
                                // from its shards: this scan of the local,
                                // logical collection answered `[]` to
                                // `FOR d IN sharded RETURN d` (card #1249).
                                if !initial_bindings.contains_key(source_name)
                                    && !self.row_policy_applies(&for_clause.collection)
                                    && !self.tx_wrote(&for_clause.collection)
                                    && for_clause.system_time.is_none()
                                    && for_clause.valid_time.is_none()
                                    && !self.is_sharded(&for_clause.collection)
                                {
                                    let scan_limit = query
                                        .limit_clause
                                        .as_ref()
                                        .map(|l| self.eval_limit(l, &initial_bindings))
                                        .transpose()?;

                                    // This fast path bypasses `get_for_source_docs`,
                                    // so it needs its own columnar check —
                                    // otherwise the simplest query of all,
                                    // `FOR x IN c RETURN x`, is the one shape
                                    // that still reports CollectionNotFound.
                                    let cap = self.max_intermediate_rows() + 1;
                                    let fetch = scan_limit
                                        .and_then(|(offset, count)| {
                                            count.map(|count| offset.saturating_add(count))
                                        })
                                        .map_or(cap, |n| n.min(cap));
                                    if let Some(rows) = self
                                        .columnar_source_rows(&for_clause.collection, Some(fetch))?
                                    {
                                        self.check_budget(rows.len())?;
                                        let results = match scan_limit {
                                            Some((offset, _)) => {
                                                rows.into_iter().skip(offset).collect()
                                            }
                                            None => rows,
                                        };
                                        return Ok(QueryExecutionResult {
                                            results,
                                            mutations: MutationStats::new(),
                                        });
                                    }

                                    // This fast path bypasses `get_for_source_docs`
                                    // and with it the capped scan, so it caps
                                    // its own: `FOR d IN huge RETURN d` was the
                                    // one shape that still read everything.
                                    let collection = self.get_collection(&for_clause.collection)?;
                                    self.caches.count_collection_scan();
                                    let results = match scan_limit {
                                        Some((offset, count)) => collection.scan_values_range(
                                            offset,
                                            Some(count.map_or(cap, |n| n.min(cap))),
                                        ),
                                        None => collection.scan_values(self.scan_cap()),
                                    };
                                    self.check_budget(results.len())?;

                                    return Ok(QueryExecutionResult {
                                        results,
                                        mutations: MutationStats::new(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        // Optimization: Check if we can push LIMIT down to storage scan
        let scan_limit = if query.sort_clause.is_none() {
            let for_count = query
                .body_clauses
                .iter()
                .filter(|c| matches!(c, BodyClause::For(_)))
                .count();
            let filter_count = query
                .body_clauses
                .iter()
                .filter(|c| matches!(c, BodyClause::Filter(_)))
                .count();

            // A LIMIT pushed past a COLLECT would cap the documents
            // grouped, not the groups returned.
            if for_count == 1
                && filter_count == 0
                && !has_windows
                && !full_pipeline
                && !super::has_collect(&query.body_clauses)
            {
                query.limit_clause.as_ref().and_then(|l| {
                    let (offset, count) = self.eval_limit(l, &initial_bindings).ok()?;
                    // No count means no upper bound: nothing to push down.
                    offset.checked_add(count?)
                })
            } else {
                None
            }
        } else {
            None
        };

        // Optimization: push LIMIT into the index lookup when the body is
        // exactly FOR + FILTER, nothing reorders or regroups rows afterwards,
        // and the FILTER is fully satisfied by the index condition (that last
        // part is checked per-row in the index branch, where the row context
        // needed for condition extraction is available).
        let indexed_filter_limit = if has_windows || full_pipeline {
            None
        } else {
            self.indexed_filter_limit(query, &initial_bindings)
        };

        // Process body_clauses in order (supports correlated subqueries)
        // If body_clauses is empty, fall back to legacy behavior
        // What a COLLECT that ends the body may keep of its groups: see
        // `ExecCaches::collect_top`.
        *self.caches.collect_top.lock() = match (&query.sort_clause, &query.limit_clause) {
            (Some(sort), Some(limit))
                if page.is_none() && !return_has_windows
                    && !late_lets_have_windows
                    && query.qualify.is_none()
                    // ROLLUP / CUBE builds its subtotals from every detail
                    // group: a fold cut to the top k would total those alone.
                    && matches!(
                        query.body_clauses.last(),
                        Some(BodyClause::Collect(c)) if c.grouping == Grouping::None
                    ) =>
            {
                let (offset, count) = self.eval_limit(limit, &initial_bindings)?;
                match (
                    sort.fields.first(),
                    count.and_then(|c| offset.checked_add(c)),
                ) {
                    (Some((Expression::Variable(var), ascending)), Some(k)) => {
                        let key_ascending = match &sort.fields[1..] {
                            [] => Some(true),
                            [(Expression::Variable(key), asc)]
                                if matches!(
                                    query.body_clauses.last(), Some(BodyClause::Collect(c))
                                        if matches!(&c.group_vars[..], [(name, _)] if name == key)
                                ) =>
                            {
                                Some(*asc)
                            }
                            _ => None,
                        };
                        Some(CollectTop {
                            body: query.body_clauses.as_ptr() as usize,
                            variable: var.clone(),
                            ascending: *ascending,
                            k,
                            key_ascending,
                        })
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let mut facets = super::pagination::Facets::new(query);
        let mut page_total = None;
        let page_rows =
            if let Some((start, size)) = page.filter(|_| !has_windows && query.qualify.is_none()) {
                self.stream_page(query, &initial_bindings, start, size, &mut facets)?
            } else {
                None
            };
        let streamed = if !return_has_windows && !late_lets_have_windows && !body_has_windows {
            self.stream_first_rows(query, &initial_bindings)?
        } else {
            None
        };
        let already_qualified = streamed.is_some();
        let (rows, mutation_stats) = if let Some((rows, total)) = page_rows {
            page_total = Some(total);
            (rows, MutationStats::new())
        } else if let Some(rows) = streamed {
            (rows, MutationStats::new())
        } else if !query.body_clauses.is_empty() {
            self.execute_body_clauses(
                &query.body_clauses,
                &initial_bindings,
                scan_limit,
                indexed_filter_limit,
            )?
        } else {
            // Legacy path: use for_clauses and filter_clauses separately
            let mut rows =
                self.build_row_combinations_with_context(&query.for_clauses, &initial_bindings)?;
            for filter in &query.filter_clauses {
                rows.retain(|ctx| self.filter_row(&filter.expression, ctx));
            }
            (rows, MutationStats::new())
        };

        let mut rows = rows;

        // QUALIFY sees the rows the body produced, before SORT and LIMIT.
        // Window calls in the predicate, and the same calls in RETURN, are
        // numbered on that full set. A query with no QUALIFY still numbers
        // RETURN windows after SORT, below.
        let mut qualified = HashSet::new();
        if let Some(qualify) = query.qualify.as_ref().filter(|_| !already_qualified) {
            let late: Vec<&str> = query
                .post_limit_lets
                .iter()
                .map(|l| l.variable.as_str())
                .collect();
            (rows, qualified) =
                self.apply_qualify(rows, qualify, query.return_clause.as_ref(), &late)?;
        }

        if let Some(f) = facets.as_mut().filter(|_| page_total.is_none()) {
            let mut kept = 0;
            for i in 0..rows.len() {
                if f.accept(self, &rows[i])? {
                    rows.swap(kept, i);
                    kept += 1;
                }
            }
            rows.truncate(kept);
        }
        let total = page_total.unwrap_or(rows.len());
        // Apply SORT
        if let Some(sort) = &query.sort_clause {
            // When a LIMIT follows and no window functions need the full
            // sorted set, only the first offset+count rows survive — use the
            // top-k path (identical output order) instead of a full sort.
            let top_k = query.limit_clause.as_ref().and_then(|limit| {
                if return_has_windows || late_lets_have_windows {
                    return None;
                }
                let (offset, count) = self.eval_limit(limit, &initial_bindings).ok()?;
                // Unbounded: every row survives, so top-k buys nothing.
                let k = offset.checked_add(count?)?;
                (k.saturating_mul(4) < rows.len()).then_some(k)
            });
            rows = match top_k {
                Some(k) => self.sort_rows_top_k(rows, &sort.fields, k)?,
                None => self.sort_rows(rows, &sort.fields)?,
            };
        }

        // `LET`s written after SORT / LIMIT that use window functions: the
        // windows see every sorted row, as RETURN's do, so these bindings are
        // evaluated here, before LIMIT, in declaration order (a later window
        // may order by an earlier binding). Without windows they keep their
        // cheap after-LIMIT evaluation below.
        let lets_before_limit = late_lets_have_windows;
        if lets_before_limit {
            for let_clause in &query.post_limit_lets {
                if contains_window_functions(&let_clause.expression) {
                    rows = self.apply_window_functions_keeping(
                        rows,
                        &let_clause.expression,
                        &qualified,
                    )?;
                }
                for ctx in &mut rows {
                    self.bind_let(let_clause, ctx)?;
                }
            }
        }

        // Apply window functions if RETURN clause contains any
        if let Some(ref return_clause) = query.return_clause {
            if return_has_windows {
                rows = self.apply_window_functions_keeping(
                    rows,
                    &return_clause.expression,
                    &qualified,
                )?;
            }
        }

        // Apply LIMIT (and/or a standalone OFFSET, which has no count)
        if let Some(limit) = &query.limit_clause {
            let (offset, count) = self.eval_limit(limit, &initial_bindings)?;

            let start = if page_total.is_some() && query.sort_clause.is_none() {
                0
            } else {
                offset.min(rows.len())
            };
            if start > 0 {
                rows.drain(0..start);
            }
            if let Some(count) = count {
                rows.truncate(count);
            }
        }

        // Bindings written after LIMIT, evaluated only on the rows that
        // survived it -- the reason they are parsed apart from the body.
        if !lets_before_limit {
            for let_clause in &query.post_limit_lets {
                for ctx in &mut rows {
                    self.bind_let(let_clause, ctx)?;
                }
            }
        }

        // Apply RETURN projection (if present). The rows are consumed here, so
        // a RETURN that only reads top-level fields takes them instead of
        // cloning them (see `return_moves`).
        let results = if let Some(ref return_clause) = query.return_clause {
            // Many rows whose RETURN holds a subquery: on several threads.
            match self.return_rows(&return_clause.expression, &rows) {
                Some(results) => results?,
                None => {
                    let moves = super::return_moves::FieldMoves::of(&return_clause.expression);
                    let mut results = Vec::with_capacity(rows.len());
                    // Checked as a FILTER is: a cancelled or overdue query
                    // stops in its projection too (card #1228).
                    for (at, mut ctx) in rows.into_iter().enumerate() {
                        if at % super::clauses::ROWS_BETWEEN_CHECKS
                            == super::clauses::ROWS_BETWEEN_CHECKS - 1
                        {
                            self.check_budget(0)?;
                        }
                        let moved = moves.as_ref().and_then(|m| m.take(&mut ctx));
                        results.push(match moved {
                            Some(value) => value,
                            None => {
                                self.evaluate_expr_with_context(&return_clause.expression, &ctx)?
                            }
                        });
                    }
                    results
                }
            }
        } else {
            // No RETURN clause - return empty array (mutations don't need to return anything)
            vec![]
        };

        let results = if let Some((start, size)) = page {
            let mut envelope = page_result(results, start, size, total);
            if let Some(f) = facets {
                envelope[0]["facets"] = f.finish();
            }
            envelope
        } else {
            results
        };
        Ok(QueryExecutionResult {
            results,
            mutations: mutation_stats,
        })
    }

    /// Combine this query block with its set-operation operands
    /// (`UNION [ALL]` / `INTERSECT` / `EXCEPT`).
    ///
    /// The operand list is applied left to right; SQL's tighter binding for
    /// `INTERSECT` is already expressed by the parser, which nests such an
    /// operand inside the one before it.
    fn execute_set_operations(
        &self,
        query: &Query,
        bindings: Context,
    ) -> DbResult<QueryExecutionResult> {
        let mut left = query.clone();
        let ops = std::mem::take(&mut left.set_operations);

        // The `WITH` clause sits on the left block syntactically but binds for
        // the whole combined query, so evaluate it once here and share it with
        // every operand (evaluating it per operand would re-run a CTE body,
        // and re-apply its mutations).
        let mut shared = bindings;
        self.bind_ctes(&left, &mut shared)?;

        let mut left_bindings = shared.clone();
        self.bind_pre_for_lets(&left, &mut left_bindings)?;
        let mut acc = self.execute_with_initial_bindings(&left, left_bindings)?;

        for op in &ops {
            let rhs = self.execute_query_with_bindings(&op.query, shared.clone())?;
            acc.mutations.documents_inserted += rhs.mutations.documents_inserted;
            acc.mutations.documents_updated += rhs.mutations.documents_updated;
            acc.mutations.documents_removed += rhs.mutations.documents_removed;

            // Each operand is bounded on its own; the accumulation was not,
            // so `q UNION ALL q UNION ALL ...` compounded past the ceiling.
            self.check_budget(acc.results.len().saturating_add(rhs.results.len()))?;

            match op.op {
                SetOperator::UnionAll => acc.results.extend(rhs.results),
                SetOperator::Union => {
                    // Duplicates go, wherever they came from: the left side is
                    // deduplicated too, not just the incoming rows.
                    let mut seen = ValueSet::with_capacity(acc.results.len() + rhs.results.len());
                    acc.results.retain(|value| seen.insert(value));
                    for value in rhs.results {
                        if seen.insert(&value) {
                            acc.results.push(value);
                        }
                    }
                }
                SetOperator::Intersect | SetOperator::Except => {
                    let keep_when_present = op.op == SetOperator::Intersect;
                    let right = super::super::membership::Positions::build(&rhs.results);
                    let mut seen = ValueSet::with_capacity(acc.results.len());
                    acc.results.retain(|value| {
                        right.contains(&rhs.results, value) == keep_when_present
                            && seen.insert(value)
                    });
                }
            }
        }

        Ok(acc)
    }

    /// Execute a recursive CTE: `WITH RECURSIVE t AS (<anchor> UNION ALL <step>)`.
    ///
    /// The anchor runs once. Then the step queries run repeatedly; inside them
    /// the CTE name is bound to the rows produced by the *previous* iteration
    /// (`FOR x IN t ...` sees the last batch). Iteration stops when a batch is
    /// empty or the safety limits are hit.
    pub(super) fn execute_recursive_cte(
        &self,
        cte: &CteClause,
        initial_bindings: &Context,
    ) -> DbResult<Vec<Value>> {
        const MAX_ITERATIONS: usize = 1000;
        const MAX_ROWS: usize = 1_000_000;

        if cte.query.set_operations.is_empty() {
            return Err(DbError::ExecutionError(format!(
                "Recursive CTE '{}' requires a body of the form \
                 `<anchor query> UNION ALL <recursive step>`",
                cte.name
            )));
        }

        // Split into the anchor (the CTE body without set operations) and the
        // iterative steps (every UNION ALL operand).
        let mut anchor = (*cte.query).clone();
        let steps = std::mem::take(&mut anchor.set_operations);
        for op in &steps {
            if op.op != SetOperator::UnionAll {
                return Err(DbError::ExecutionError(format!(
                    "Recursive CTE '{}' only supports UNION ALL between anchor and recursive steps",
                    cte.name
                )));
            }
        }

        // The anchor and the steps are full query blocks: they may carry their
        // own `WITH`, pre-FOR `LET`s and nested set operations.
        let mut accumulated = self
            .execute_query_with_bindings(&anchor, initial_bindings.clone())?
            .results;

        let mut batch = accumulated.clone();
        let mut iterations = 0usize;
        while !batch.is_empty() {
            iterations += 1;
            if iterations > MAX_ITERATIONS {
                return Err(DbError::ExecutionError(format!(
                    "Recursive CTE '{}' exceeded {} iterations (possible infinite recursion)",
                    cte.name, MAX_ITERATIONS
                )));
            }

            // Bind the CTE name to the previous batch for this iteration. The
            // batch is moved in, not cloned — it is not needed again.
            let mut ctx = initial_bindings.clone();
            ctx.insert(cte.name.clone(), Value::Array(std::mem::take(&mut batch)));

            let mut next = Vec::new();
            for step in &steps {
                let result = self.execute_query_with_bindings(&step.query, ctx.clone())?;
                next.extend(result.results);
                // Bound the batch as it grows, not after every step has run.
                self.check_budget(accumulated.len().saturating_add(next.len()))?;
            }

            if next.is_empty() {
                break;
            }
            if accumulated.len().saturating_add(next.len()) > MAX_ROWS {
                return Err(DbError::ExecutionError(format!(
                    "Recursive CTE '{}' produced more than {} rows",
                    cte.name, MAX_ROWS
                )));
            }

            // Continue iterating with the newly produced rows
            accumulated.extend(next.iter().cloned());
            batch = next;
        }

        Ok(accumulated)
    }
}

/// Window functions need every row that reaches them, so they rule out the
/// fast paths that stop reading early or skip the pipeline. They may sit in
/// RETURN, in a body LET, or in a LET after SORT/LIMIT.
impl<'a> QueryExecutor<'a> {
    /// The LIMIT pushed into the loop's index read of `FOR … FILTER …
    /// LIMIT` (no SORT, nothing else in the body): `offset + count`, the
    /// LIMIT itself still applying the offset. The caller rules out window
    /// functions and the full pipeline (QUALIFY, SAMPLE), and the read
    /// takes it only when the FILTER is wholly the index condition
    /// (`filter_fully_covered_by_index`). EXPLAIN asks the same.
    pub(in crate::sdbql::executor) fn indexed_filter_limit(
        &self,
        query: &Query,
        bindings: &Context,
    ) -> Option<usize> {
        if query.sort_clause.is_some()
            || query.body_clauses.len() != 2
            || !matches!(query.body_clauses[0], BodyClause::For(_))
            || !matches!(query.body_clauses[1], BodyClause::Filter(_))
        {
            return None;
        }
        query.limit_clause.as_ref().and_then(|l| {
            let (offset, count) = self.eval_limit(l, bindings).ok()?;
            offset.checked_add(count?)
        })
    }
}

pub(in crate::sdbql::executor) fn has_window_functions(query: &Query) -> bool {
    query
        .return_clause
        .as_ref()
        .is_some_and(|rc| contains_window_functions(&rc.expression))
        || query
            .post_limit_lets
            .iter()
            .any(|l| contains_window_functions(&l.expression))
        || query.body_clauses.iter().any(|c| match c {
            BodyClause::Let(l) => contains_window_functions(&l.expression),
            _ => false,
        })
        || query
            .qualify
            .as_ref()
            .is_some_and(contains_window_functions)
}

impl<'a> QueryExecutor<'a> {
    /// Keep the rows `QUALIFY` accepts.
    ///
    /// Windows named by the predicate, and windows in `RETURN`, are computed
    /// first, on every row the body produced. Their keys are returned: the
    /// later RETURN pass, and a LET after LIMIT, leave those values alone and
    /// do not number the survivors again.
    fn apply_qualify(
        &self,
        mut rows: Vec<Context>,
        qualify: &Expression,
        ret: Option<&ReturnClause>,
        late: &[&str],
    ) -> DbResult<(Vec<Context>, HashSet<String>)> {
        if !ret.is_some_and(|r| contains_window_functions(&r.expression)) {
            if let Some(spec) = first_row_spec(qualify) {
                return Ok((self.first_per_partition(rows, spec)?, HashSet::new()));
            }
        }
        let mut computed: HashSet<String> = extract_window_functions(qualify)
            .into_iter()
            .map(|(key, ..)| key)
            .collect();
        rows = self.apply_window_functions(rows, qualify)?;
        if let Some(ret) = ret {
            if contains_window_functions(&ret.expression) {
                // A RETURN window that reads a LET written after LIMIT cannot
                // be numbered here, where that LET is not bound yet: it is
                // left to the RETURN pass, after SORT, as without QUALIFY.
                let mut skip = computed.clone();
                let mut early = Vec::new();
                for (key, _, args, spec) in extract_window_functions(&ret.expression) {
                    let reads_late = late.iter().any(|name| {
                        args.iter()
                            .chain(&spec.partition_by)
                            .chain(spec.order_by.iter().map(|(e, _)| e))
                            .any(|e| expression_references_variable(e, name))
                    });
                    if reads_late {
                        skip.insert(key);
                    } else {
                        early.push(key);
                    }
                }
                rows = self.apply_window_functions_keeping(rows, &ret.expression, &skip)?;
                computed.extend(early);
            }
        }
        let mut kept = Vec::with_capacity(rows.len());
        for ctx in rows {
            if self.evaluate_filter_with_context(qualify, &ctx)? {
                kept.push(ctx);
            }
        }
        Ok((kept, computed))
    }
}

impl QueryExecutor<'_> {
    /// Whether `name` is a sharded collection: its documents are in its
    /// shards, not in the collection an index read would see.
    fn is_sharded(&self, name: &str) -> bool {
        self.get_collection(name)
            .ok()
            .and_then(|c| c.get_shard_config())
            .is_some_and(|c| c.num_shards > 0)
    }

    /// Each entry in the chosen index range must represent one matching row.
    /// The same walk selects the page and counts rows before LIMIT.
    fn ordered_page_plan(&self, query: &Query, bindings: &Context) -> Option<OrderedPage> {
        use super::guards::*;
        let (source, filter) = match query.body_clauses.as_slice() {
            [BodyClause::For(source)] => (source, None),
            [BodyClause::For(source), BodyClause::Filter(filter)] if query.paginated() => {
                (source, Some(&filter.expression))
            }
            _ => return None,
        };
        let [(Expression::FieldAccess(base, field), true)] =
            query.sort_clause.as_ref()?.fields.as_slice()
        else {
            return None;
        };
        let ret = query.return_clause.as_ref()?;
        let limit = query.limit_clause.as_ref()?;
        if !limit.facets.is_empty() {
            return None;
        }
        if !matches!(base.as_ref(),Expression::Variable(v) if v==&source.variable)
            || field.contains('.')
            || ret.distinct
            || query.has_mutations()
            || !allows_page_path(
                query,
                QueryAllow {
                    sort: true,
                    limit: true,
                    ..QueryAllow::BARE
                },
            )
            || !is_plain_collection_loop(source, ForLoopAllow::PLAIN)
            || !self.collection_allows_fast_path(&source.collection, Some(bindings))
        {
            return None;
        }
        let mut total_key = None;
        for (key, name, args, spec) in extract_window_functions(&ret.expression) {
            if name != "FULL_COUNT"
                || !args.is_empty()
                || !spec.partition_by.is_empty()
                || !spec.order_by.is_empty()
                || spec.frame.is_some()
            {
                return None;
            }
            total_key = Some(key);
        }
        // Do not evaluate a dynamic LIMIT twice if the index read declines.
        if !matches!(
            limit.count.as_ref(),
            Some(Expression::Literal(_) | Expression::BindVariable(_))
        ) || !matches!(
            limit.offset,
            Expression::Literal(_) | Expression::BindVariable(_)
        ) || (total_key.is_none()
            && (matches!(&limit.offset,Expression::Literal(v) if v.as_u64()==Some(0))
                || contains_window_functions(&ret.expression)))
        {
            return None;
        }
        let collection = self.scan_collect_source(source, std::slice::from_ref(bindings))?;
        let (index, prefix) = if let Some(filter) = filter {
            // The whole filter must fix the leading field. A partial match
            // would count rows rejected by a residual predicate. Never
            // evaluate a volatile expression while planning the range.
            let Expression::BinaryOp {
                left,
                op: BinaryOperator::Equal,
                right,
            } = filter
            else {
                return None;
            };
            let constant =
                |e: &Expression| matches!(e, Expression::Literal(_) | Expression::BindVariable(_));
            if !constant(left) && !constant(right) {
                return None;
            }
            let cond = self.extract_indexable_condition(filter, &source.variable, bindings)?;
            if matches!(cond.field.as_str(), "_key" | "_id") || cond.field.contains('.') {
                return None;
            }
            // Outside the exact integer range a float can compare equal to
            // more than one integer key. One encoded prefix would miss rows.
            match &cond.value {
                Value::String(_) | Value::Bool(_) => {}
                Value::Number(n) if n.as_f64()?.abs() < (1u64 << 53) as f64 => {}
                _ => return None,
            }
            let index = collection.readable_indexes().into_iter().find(|idx| {
                matches!(idx.fields.as_slice(), [first, last] if first == &cond.field && last == field)
            })?;
            (index, Some(cond.value))
        } else {
            (collection.get_single_field_index_for_field(field)?, None)
        };
        if !matches!(
            index.index_type,
            crate::storage::index::IndexType::Persistent | crate::storage::index::IndexType::Hash
        ) || index.codec != crate::storage::codec::CODEC_VERSION
            // Sparse indexes omit only all-null tuples. A non-null
            // equality prefix proves coverage without a full index count.
            || (prefix.is_none() && !collection.index_holds_every_document(&index))
        {
            return None;
        }
        Some(OrderedPage {
            collection,
            index: index.name,
            prefix,
            total_key,
        })
    }

    fn try_ordered_page(
        &self,
        query: &Query,
        bindings: &Context,
    ) -> DbResult<Option<QueryExecutionResult>> {
        use crate::storage::{keyspace::KsDbExt, Collection};
        let Some(OrderedPage {
            collection,
            index,
            prefix,
            total_key,
        }) = self.ordered_page_plan(query, bindings)
        else {
            return Ok(None);
        };
        let [BodyClause::For(source), ..] = query.body_clauses.as_slice() else {
            return Ok(None);
        };
        let (offset, Some(count)) =
            self.eval_limit(query.limit_clause.as_ref().unwrap(), bindings)?
        else {
            return Ok(None);
        };
        let Some(end) = offset.checked_add(count) else {
            return Ok(None);
        };
        let Some(cf) = collection.ks.handle(&collection.db) else {
            return Ok(None);
        };
        let (_, lo, hi) = Collection::index_key_range(
            &index,
            1 + prefix.as_slice().len(),
            prefix.as_slice(),
            None,
            None,
        );
        let mut keys = Vec::new();
        let mut seen: usize = 0;
        let mut budget = Ok(());
        let Some(snapshot) = collection.scan_snapshot() else {
            return Ok(None);
        };
        let walked = collection
            .db
            .for_each_ks(&cf, &lo, &hi, 0, Some(&snapshot), |_, v| {
                if seen.is_multiple_of(4096) {
                    budget = self.check_budget(keys.len());
                    if budget.is_err() {
                        return false;
                    }
                }
                if seen >= offset && seen < end {
                    keys.push(std::str::from_utf8(v).map(str::to_owned));
                }
                seen += 1;
                query.paginated() || total_key.is_some() || seen < end
            });
        budget?;
        self.check_budget(keys.len())?;
        walked?;
        let mut ctx = bindings.clone();
        if let Some(key) = total_key {
            ctx.insert(key, Value::from(seen));
        }
        let keys = keys
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| DbError::InternalError("Invalid document key in ordered index".into()))?;
        let mut docs = Vec::with_capacity(keys.len());
        for batch in keys.chunks(512) {
            self.check_budget(keys.len())?;
            docs.extend(collection.get_many_at(&snapshot, batch)?);
        }
        drop(snapshot);
        let mut results = Vec::with_capacity(docs.len());
        for doc in docs {
            ctx.insert(source.variable.clone(), doc.into_value());
            results.push(self.evaluate_expr_with_context(
                &query.return_clause.as_ref().unwrap().expression,
                &ctx,
            )?);
        }
        if query.paginated() {
            results = page_result(results, offset, count, seen);
        }
        Ok(Some(QueryExecutionResult {
            results,
            mutations: MutationStats::new(),
        }))
    }

    /// The index [`Self::execute_pipeline`] reads a bare `FOR v IN c [LET …]
    /// SORT v.f [LIMIT …]` from in sorted order (`"primary key"` for `_key`
    /// and `_id`), or `None` when that query takes another path. EXPLAIN
    /// reports it; the guards are those of the two index-sorted paths there
    /// and must change with them.
    pub(in crate::sdbql::executor) fn bare_sort_index(
        &self,
        query: &Query,
        bindings: &Context,
    ) -> Option<String> {
        if let Some(page) = self.ordered_page_plan(query, bindings) {
            return Some(page.index);
        }
        let sort = query.sort_clause.as_ref()?;
        if sort.fields.len() != 1
            || has_window_functions(query)
            || query.needs_full_pipeline()
            || !query.post_limit_lets.is_empty()
        {
            return None;
        }
        let (BodyClause::For(for_clause), rest) = query.body_clauses.split_first()? else {
            return None;
        };
        let lets_only = rest.iter().all(|c| matches!(c, BodyClause::Let(_)));
        let shape = match query.limit_clause {
            // SORT + LIMIT: LETs may follow, the loop must read a collection.
            Some(_) => {
                lets_only
                    && for_clause.source_expression.is_none()
                    && for_clause
                        .source_variable
                        .as_ref()
                        .is_none_or(|s| s == &for_clause.collection)
                    && !bindings.contains_key(&for_clause.collection)
            }
            // SORT alone: the FOR and nothing else.
            None => rest.is_empty(),
        };
        if !shape
            || self.row_policy_applies(&for_clause.collection)
            || self.tx_wrote(&for_clause.collection)
            || for_clause.system_time.is_some()
            || for_clause.valid_time.is_some()
            || self.is_sharded(&for_clause.collection)
        {
            return None;
        }
        let Expression::FieldAccess(base, field) = &sort.fields[0].0 else {
            return None;
        };
        if !matches!(base.as_ref(), Expression::Variable(v) if v == &for_clause.variable) {
            return None;
        }
        let collection = self.get_collection(&for_clause.collection).ok()?;
        if field == "_key" || field == "_id" {
            return Some("primary key".to_string());
        }
        let index = collection.get_index_for_field(field)?;
        if !collection.index_holds_every_document(&index) {
            // As `complete_index_sorted` decides it, from the entry count
            // instead of the rows read: descending, enough indexed rows.
            let wanted = query.limit_clause.as_ref().and_then(|l| {
                let (offset, count) = self.eval_limit(l, bindings).ok()?;
                offset.checked_add(count?)
            });
            let descending = !sort.fields[0].1;
            if !(descending && wanted.is_some_and(|k| collection.index_entry_count(&index) >= k)) {
                return None;
            }
        }
        Some(index.name)
    }

    /// The primary walk sees the stored bytes in order, so it can decode
    /// just the requested paths. Keep the existing completeness checks for
    /// secondary indexes and convert full documents only as rows are consumed.
    fn sorted_values(
        &self,
        source: &ForClause,
        collection: &crate::storage::Collection,
        field: &str,
        ascending: bool,
        limit: Option<usize>,
    ) -> Option<Box<dyn ExactSizeIterator<Item = Value>>> {
        if matches!(field, "_key" | "_id") {
            if let Some(fields) = self.scan_decode_projection_for(source) {
                let decode = fields.decoder();
                let rows = collection.primary_rows(ascending, limit, |bytes| decode(bytes).ok())?;
                return Some(Box::new(rows.into_iter()));
            }
        }
        let docs = self.complete_index_sorted(collection, field, ascending, limit)?;
        Some(Box::new(docs.into_iter().map(|doc| doc.to_value())))
    }

    /// [`Collection::index_sorted`] when the rows it returns are exactly the
    /// first `limit` rows the SORT would give; `None`, so that the scan and
    /// sort run instead, when a sparse index could be missing some.
    ///
    /// A sparse index has no entry for a document whose index fields are all
    /// null, and SORT ranks null below everything. Ascending, those rows come
    /// first, so the read is exact only when the index holds every document.
    /// Descending, they come last: the read is exact unless it falls short of
    /// `limit` without having read every document. A non-sparse index, and
    /// the primary key, hold every document. Whether a sparse one does is
    /// [`Collection::index_holds_every_document`], cached per write.
    pub(in crate::sdbql::executor) fn complete_index_sorted(
        &self,
        collection: &crate::storage::Collection,
        field: &str,
        ascending: bool,
        limit: Option<usize>,
    ) -> Option<Vec<crate::storage::Document>> {
        if field == "_key" || field == "_id" {
            return collection.index_sorted(field, ascending, limit);
        }
        let index = collection.get_index_for_field(field)?;
        // Cached until the collection's next write (one key count, then O(1)).
        if collection.index_holds_every_document(&index) {
            return collection.index_sorted(field, ascending, limit);
        }
        if ascending {
            return None;
        }
        let docs = collection.index_sorted(field, ascending, limit)?;
        limit.is_some_and(|k| docs.len() >= k).then_some(docs)
    }
}

/// Remove duplicate values preserving first-occurrence order.
///
/// Row identity is `ValueSet`'s — the same value equality the `UNION()` and
/// `INTERSECTION()` array builtins use, so `1` and `1.0` are one row here too.
pub(super) fn dedupe_values(values: Vec<Value>) -> Vec<Value> {
    let mut seen = ValueSet::with_capacity(values.len());
    values.into_iter().filter(|v| seen.insert(v)).collect()
}

/// A LIMIT offset or count: a whole number at least 0, as an integer or as a
/// double with no fraction.
fn limit_number(value: &serde_json::Value) -> Option<usize> {
    let n = value.as_number()?;
    if let Some(u) = n.as_u64() {
        return usize::try_from(u).ok();
    }
    let f = n.as_f64()?;
    (f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f < usize::MAX as f64).then_some(f as usize)
}
