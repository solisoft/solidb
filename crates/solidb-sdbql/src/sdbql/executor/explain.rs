//! Query explanation and profiling for SDBQL executor.
//!
//! This module contains the EXPLAIN functionality:
//! - explain: Generate query execution plan with timing information
//!
//! The plan is built from the constant-folded query (`const_fold.rs`), so the
//! FILTER text shows folded literals and the index choice matches execution.
//! Optimizer notes (folded expressions, the geo SORT rule) are reported as
//! `optimizer: …` entries in `warnings`.

use crate::Instant;

use serde_json::Value;

use super::format_expression;
use super::index_opt::{conjunction, leading_filters, IndexHint};
use super::types::{
    CollectionAccess, Context, ExecutionTiming, FilterInfo, LetBinding, LimitInfo, OperatorProfile,
    QueryExplain, SortInfo,
};
use super::QueryExecutor;
use crate::error::DbResult;
use crate::sdbql::ast::*;

// A shallow estimate of binding slots. It intentionally excludes heap
// payloads, shared values, spare capacity and storage. No JSON traversal.
fn profile(op: &str, input: usize, rows: &[Context], time_us: u64) -> OperatorProfile {
    let sample = rows.iter().take(32);
    let bytes = sample
        .map(|r| {
            std::mem::size_of::<Context>()
                + r.len() * std::mem::size_of::<(String, std::sync::Arc<Value>)>()
        })
        .sum::<usize>();
    let estimate = bytes.saturating_mul(rows.len()) / rows.len().clamp(1, 32);
    OperatorProfile {
        operator: op.into(),
        input_rows: input,
        output_rows: rows.len(),
        time_us,
        estimated_binding_bytes: Some(estimate),
        detail: None,
    }
}

/// Subqueries nested deeper than this are not explained.
const MAX_EXPLAIN_DEPTH: usize = 4;

/// What EXPLAIN says of a count a columnar collection answers.
fn counted_in_arrays(name: &str) -> String {
    format!("`{name}` is columnar: the rows are counted in the column arrays, none is built")
}

/// The subqueries under `expr` (not inside another subquery), each with
/// whether it is the argument of `LENGTH` / `COUNT`, which may count it from
/// an index without running it.
/// What EXPLAIN says about QUALIFY, SAMPLE and ROLLUP / CUBE. The plan's
/// other fields do not have a place for them.
fn clause_notes(query: &Query) -> Vec<String> {
    let mut notes = Vec::new();
    if query.qualify.is_some() {
        notes.push(
            "QUALIFY filters the rows the body produced, before SORT and LIMIT. Window functions \
             in QUALIFY, and the same calls in RETURN, are numbered on that full set, so a number \
             in RETURN is the number from before the filter. A query with no QUALIFY still \
             numbers RETURN windows after SORT. A window call that appears only in a LET after \
             LIMIT is numbered on the rows that survived QUALIFY and SORT."
                .to_string(),
        );
    }
    if query
        .body_clauses
        .iter()
        .any(|clause| matches!(clause, BodyClause::For(for_clause) if for_clause.sample.is_some()))
    {
        notes.push(
            "SAMPLE reads every row of the FOR source, then keeps a sample. SAMPLE n is a \
             uniform sample of at most n rows and does not keep scan order; when n is at least \
             the size of the source every row is returned in scan order. SAMPLE p PERCENT keeps \
             each row with probability p/100 and preserves scan order. FILTER, SORT and LIMIT \
             after the FOR see only the kept rows. The scan itself is not cut short."
                .to_string(),
        );
    }
    if query.body_clauses.iter().any(|clause| {
        matches!(clause, BodyClause::Collect(collect) if collect.grouping != Grouping::None)
    }) {
        notes.push(
            "ROLLUP adds a row for each prefix of the group variables and a grand total. CUBE \
             adds a row for every subset. GROUPING(var) is 1 on a row where that variable was \
             rolled up and 0 where it is a real key. Detail groups are merged from every shard \
             before the extra rows are built. INTO members of a subtotal are the member rows of \
             its detail groups concatenated."
                .to_string(),
        );
    }
    notes
}

fn direct_subqueries(expr: &Expression, out: &mut Vec<(Query, bool)>) {
    match expr {
        Expression::FunctionCall { name, args }
            if (name == "LENGTH" || name == "COUNT")
                && args.len() == 1
                && matches!(args[0], Expression::Subquery(_)) =>
        {
            if let Expression::Subquery(q) = &args[0] {
                out.push(((**q).clone(), true));
            }
        }
        Expression::Subquery(q) => out.push(((**q).clone(), false)),
        other => other.for_each_child(&mut |child| direct_subqueries(child, out)),
    }
}

impl<'a> QueryExecutor<'a> {
    pub fn explain(&self, query: &Query) -> DbResult<QueryExplain> {
        let _reads = crate::storage::collection::index_drops::IndexReads::begin();
        // The profiler below runs its own copy of the pipeline, which knows
        // nothing of SAMPLE or QUALIFY: it would report the access, the
        // counts and the rows of another query. A read that has either is
        // run as it really runs, and the plan around it is the planner's.
        // (A write is never run here: the HTTP explain applies no mutation.)
        let samples = query
            .body_clauses
            .iter()
            .any(|c| matches!(c, BodyClause::For(f) if f.sample.is_some()));
        if (samples
            || query
                .limit_clause
                .as_ref()
                .is_some_and(|l| !l.facets.is_empty())
            || query.qualify.is_some()
            || (super::execution::has_window_functions(query)
                && self.bare_sort_index(query, &Context::default()).is_some()))
            && !query.has_mutations()
        {
            return self.explain_by_running(query);
        }
        self.explain_in(query, &Context::default(), 0)
    }

    /// `explain` of a read with SAMPLE or QUALIFY: the real run gives the
    /// rows returned and the total time; the rest is `explain_plan`'s.
    fn explain_by_running(&self, query: &Query) -> DbResult<QueryExplain> {
        let start = Instant::now();
        let returned = self.execute(query)?.len();
        let total_us = start.elapsed().as_micros() as u64;
        let mut plan = self.explain_plan(query)?;
        plan.plan_only = false;
        plan.documents_returned = returned;
        plan.timing.total_us = total_us;
        plan.steps.push(OperatorProfile {
            operator: "QUERY".into(),
            input_rows: 1,
            output_rows: returned,
            time_us: total_us,
            estimated_binding_bytes: None,
            detail: Some("Whole query only. Access paths are estimates.".into()),
        });
        if let Some(first) = plan.warnings.first_mut() {
            *first = "ANALYZE ran this query: documents_returned and \
                      the total time are measured; each access is the planner's estimate and the \
                      steps are not timed"
                .to_string();
        }
        Ok(plan)
    }

    /// The plan of `query` without running it (`analyze: false`): each loop
    /// over a collection, its subqueries' included, gets the access the
    /// planner chooses for its FILTER — values read from other rows standing
    /// in as placeholders — marked `estimated`; an index-ordered SORT is named
    /// when one applies. No document is read and nothing is written; timings
    /// and document counts are zero. The data can still change the real run:
    /// a sparse index's ordered read falls back when short of rows, a trigram
    /// read when its term is too common.
    pub fn explain_plan(&self, query: &Query) -> DbResult<QueryExplain> {
        let mut folded_query = query.clone();
        self.fold_for_plan(&mut folded_query)?;
        let query = &folded_query;
        let bindings = Context::default();
        let mut warnings = vec![
            "plan only (analyze: false): nothing was run and no document was read; every access \
             is estimated from the shape of the query"
                .to_string(),
        ];
        let mut collections = Vec::new();
        self.estimate_loops(query, None, 0, &mut collections, &mut warnings)?;
        // A first loop left to a scan may fold into its COLLECT.
        let scanned_first = collections
            .first()
            .is_some_and(|c| c.subquery.is_none() && c.access_type == "full_scan");
        if scanned_first {
            warnings.extend(self.scan_collect_note(query));
        }

        // As the run decides it: a FILTER + SORT + LIMIT read in index order
        // (with the entries of the range it would walk), else a bare SORT.
        let (sort_index, sorted_entries) = if super::execution::has_window_functions(query) {
            (self.bare_sort_index(query, &bindings), None)
        } else {
            match self.planned_sorted_read(query, &bindings) {
                Some((name, entries)) => (Some(name), Some(entries)),
                None => (self.bare_sort_index(query, &bindings), None),
            }
        };
        if let (Some(name), Some(first)) = (&sort_index, collections.first_mut()) {
            if first.subquery.is_none() {
                first.access_type = "index_sort".to_string();
                first.index_used = Some(name.clone());
                first.estimated_rows = sorted_entries;
            }
        }

        let filters = query
            .body_clauses
            .iter()
            .filter_map(|c| match c {
                BodyClause::Filter(f) => Some(FilterInfo {
                    expression: format_expression(&f.expression),
                    index_candidate: None,
                    can_use_index: false,
                    documents_before: 0,
                    documents_after: 0,
                    time_us: 0,
                }),
                _ => None,
            })
            .collect();
        let limit = query
            .limit_clause
            .as_ref()
            .map(|l| {
                let (offset, count) = self.eval_limit(l, &bindings)?;
                Ok::<_, crate::error::DbError>(LimitInfo { offset, count })
            })
            .transpose()?;
        warnings.extend(clause_notes(query));
        Ok(QueryExplain {
            steps: Vec::new(),
            collections,
            let_bindings: query
                .let_clauses
                .iter()
                .map(|l| LetBinding {
                    variable: l.variable.clone(),
                    is_subquery: matches!(l.expression, Expression::Subquery(_)),
                    time_us: 0,
                })
                .collect(),
            filters,
            sort: query.sort_clause.as_ref().map(|s| SortInfo {
                field: s
                    .fields
                    .iter()
                    .map(|(e, _)| format_expression(e))
                    .collect::<Vec<_>>()
                    .join(", "),
                direction: if s.fields.first().map(|(_, asc)| *asc).unwrap_or(true) {
                    "ASC".to_string()
                } else {
                    "DESC".to_string()
                },
                time_us: 0,
                index: sort_index,
            }),
            limit,
            timing: ExecutionTiming::default(),
            documents_scanned: 0,
            documents_returned: 0,
            warnings,
            plan_only: true,
        })
    }

    /// The plans of the subqueries under `expr`, evaluated against `ctx`
    /// (the row they would see first), added to `out` labelled with `label`.
    /// A subquery that fails is reported in `warnings`, not as an error: the
    /// plan of the rest still stands.
    #[allow(clippy::too_many_arguments)]
    fn explain_subqueries(
        &self,
        expr: &Expression,
        ctx: Option<&Context>,
        label: &str,
        depth: usize,
        out: &mut Vec<CollectionAccess>,
        warnings: &mut Vec<String>,
    ) {
        let mut subs = Vec::new();
        direct_subqueries(expr, &mut subs);
        if subs.is_empty() {
            return;
        }
        if depth >= MAX_EXPLAIN_DEPTH {
            warnings.push(format!(
                "{label}: subqueries nested more than {MAX_EXPLAIN_DEPTH} deep are not explained"
            ));
            return;
        }
        let Some(ctx) = ctx else {
            warnings.push(format!(
                "{label}: no row reached the subquery; its plan is estimated from the shape of \
                 its FILTER"
            ));
            for (sub, _) in subs {
                if let Err(e) = self.estimate_loops(&sub, Some(label), depth + 1, out, warnings) {
                    warnings.push(format!("{label}: subquery not explained: {e}"));
                }
            }
            return;
        };
        for (sub, under_length) in subs {
            let counted =
                under_length && matches!(self.try_index_count_rows(&sub, ctx), Ok(Some(_)));
            match self.explain_in(&sub, ctx, depth + 1) {
                Ok(plan) => {
                    let mut counted_columnar: Option<String> = None;
                    for (n, mut access) in plan.collections.into_iter().enumerate() {
                        access.subquery = Some(match access.subquery.take() {
                            Some(inner) => format!("{label} > {inner}"),
                            None => label.to_string(),
                        });
                        if counted && n == 0 {
                            // Counted in the arrays of a columnar
                            // collection, or in an index's entries.
                            access.access_type = if self.is_columnar_name(&access.name) {
                                access.index_used = None;
                                access.index_type = None;
                                counted_columnar = Some(access.name.clone());
                                "columnar_count".to_string()
                            } else {
                                "index_count".to_string()
                            };
                        }
                        out.push(access);
                    }
                    // The plan above ran the subquery as a scan; the run
                    // counts instead, and builds no row.
                    let scan_note = counted_columnar
                        .as_ref()
                        .map(|name| format!("`{name}` is columnar:"));
                    warnings.extend(
                        plan.warnings
                            .into_iter()
                            .filter(|w| scan_note.as_ref().is_none_or(|note| !w.starts_with(note)))
                            .map(|w| format!("{label}: {w}")),
                    );
                    if let Some(name) = counted_columnar {
                        warnings.push(format!("{label}: {}", counted_in_arrays(&name)));
                    }
                }
                Err(e) => warnings.push(format!("{label}: subquery not explained: {e}")),
            }
        }
    }

    /// The loops of a subquery no row reached, planned without running it:
    /// each `FOR` over a collection gets the access [`Self::plan_index_read`]
    /// chooses for its FILTER, values read from outer rows replaced by a
    /// placeholder, marked `estimated`. Subqueries inside it are estimated
    /// the same way.
    fn estimate_loops(
        &self,
        sub: &Query,
        label: Option<&str>,
        depth: usize,
        out: &mut Vec<CollectionAccess>,
        warnings: &mut Vec<String>,
    ) -> DbResult<()> {
        use super::index_opt::{with_placeholder_values, PlannedRead};
        let clauses = &sub.body_clauses;
        for (i, clause) in clauses.iter().enumerate() {
            let BodyClause::For(for_clause) = clause else {
                continue;
            };
            let iterates_collection = for_clause.source_expression.is_none()
                && !for_clause.collection.is_empty()
                && for_clause
                    .source_variable
                    .as_ref()
                    .is_none_or(|s| s == &for_clause.collection);
            if !iterates_collection {
                continue;
            }
            let filters = leading_filters(clauses, i + 1);
            let hint = IndexHint::of(for_clause);
            let plan = match (
                self.get_collection(&for_clause.collection),
                conjunction(&filters),
            ) {
                (Ok(collection), Some(filter))
                    if !self.row_policy_applies(&for_clause.collection) =>
                {
                    let filter = with_placeholder_values(&filter, &for_clause.variable);
                    // The query's own loop given its LIMIT, as the run
                    // gives it.
                    let limited = label.is_none()
                        && !super::execution::has_window_functions(sub)
                        && !sub.needs_full_pipeline()
                        && self
                            .indexed_filter_limit(sub, &Context::default())
                            .is_some()
                        && self.filter_fully_covered_by_index(
                            &filter,
                            &for_clause.variable,
                            &Context::default(),
                        );
                    let plan = match self.plan_index_read_hinted(
                        &collection,
                        &filter,
                        &for_clause.variable,
                        &Context::default(),
                        hint.as_ref(),
                        limited,
                    ) {
                        Ok(plan) => plan,
                        // A forced hint that cannot serve: the run fails at
                        // the query's own loop, and at a subquery's only if
                        // a row reaches it.
                        Err(e) => match label {
                            None => return Err(e),
                            Some(label) => {
                                warnings.push(format!("{label}: a row reaching it fails: {e}"));
                                PlannedRead::Scan
                            }
                        },
                    };
                    let used = match &plan {
                        PlannedRead::Index(name) => Some(name.as_str()),
                        _ => None,
                    };
                    if plan != PlannedRead::Maybe {
                        warnings.extend(
                            hint.as_ref()
                                .and_then(|h| h.unserved_warning(&for_clause.collection, used))
                                .map(|w| match label {
                                    Some(label) => format!("{label}: {w}"),
                                    None => w,
                                }),
                        );
                    }
                    plan
                }
                _ => PlannedRead::Scan,
            };
            let mut estimated_rows = None;
            let (access_type, index_used) = match plan {
                PlannedRead::Index(name) if hint.as_ref().is_some_and(|h| h.served_by(&name)) => {
                    ("index_lookup", Some(name)) // a hinted read was not compared
                }
                PlannedRead::Index(name) => {
                    // A count of a placeholder standing in for an outer
                    // value says nothing about the rows: only a FILTER that
                    // needed none is counted.
                    let filter = conjunction(&filters)
                        .filter(|f| with_placeholder_values(f, &for_clause.variable) == **f);
                    if let (Ok(collection), Some(filter)) =
                        (self.get_collection(&for_clause.collection), filter)
                    {
                        estimated_rows = self.chosen_read_estimate(
                            &collection,
                            &filter,
                            &for_clause.variable,
                            &Context::default(),
                            &name,
                        );
                    }
                    ("index_lookup", Some(name))
                }
                PlannedRead::Maybe => {
                    warnings.push(format!(
                        "{}: `{}` may be read from a geo index, depending on the rows",
                        label.unwrap_or("FOR"),
                        for_clause.collection
                    ));
                    ("full_scan", None)
                }
                PlannedRead::Scan => ("full_scan", None),
            };
            out.push(CollectionAccess {
                name: for_clause.collection.clone(),
                variable: for_clause.variable.clone(),
                access_type: access_type.to_string(),
                index_used,
                index_type: None,
                documents_count: 0,
                auto_index_candidate: None,
                subquery: label.map(str::to_string),
                estimated: Some(true),
                estimated_rows,
            });
        }

        // Subqueries inside it, labelled as a run would label them.
        if depth >= MAX_EXPLAIN_DEPTH {
            return Ok(());
        }
        let lets = sub
            .let_clauses
            .iter()
            .chain(clauses.iter().filter_map(|c| match c {
                BodyClause::Let(l) => Some(l),
                _ => None,
            }));
        let mut nested: Vec<(String, &Expression)> = lets
            .chain(&sub.post_limit_lets)
            .map(|l| (format!("LET {}", l.variable), &l.expression))
            .collect();
        nested.extend(clauses.iter().filter_map(|c| match c {
            BodyClause::Filter(f) => Some(("FILTER".to_string(), &f.expression)),
            _ => None,
        }));
        if let Some(ret) = &sub.return_clause {
            nested.push(("RETURN".to_string(), &ret.expression));
        }
        for (inner, expr) in nested {
            let mut subs = Vec::new();
            direct_subqueries(expr, &mut subs);
            for (q, _) in subs {
                let nested = match label {
                    Some(label) => format!("{label} > {inner}"),
                    None => inner.clone(),
                };
                if let Err(e) = self.estimate_loops(&q, Some(&nested), depth + 1, out, warnings) {
                    warnings.push(format!("{nested}: subquery not explained: {e}"));
                }
            }
        }
        Ok(())
    }

    fn explain_in(&self, query: &Query, outer: &Context, depth: usize) -> DbResult<QueryExplain> {
        let total_start = Instant::now();
        let mut warnings: Vec<String> = Vec::new();

        // Plan what execution runs: the constant-folded tree.
        let mut folded_query = query.clone();
        let (folded, memberships) = self.fold_plan_details(&mut folded_query)?;
        let query = &folded_query;
        // Reuse as execution does, so the plan and its timings are the work
        // the query actually does. A subquery's plan keeps the caches of the
        // query that holds it.
        if depth == 0 {
            self.reset_query_caches();
            self.caches
                .enable_reuse(self.reuse_within_query && !query.has_mutations());
        }
        if memberships > 0 {
            warnings.push(format!(
                "optimizer: rewrote {memberships} boolean array membership test(s) to IN or NOT IN"
            ));
        }
        if folded > 0 {
            warnings.push(format!(
                "optimizer: folded {} constant expression(s)",
                folded
            ));
        }
        let mut collections_info: Vec<CollectionAccess> = Vec::new();
        // Accesses made by subqueries, listed after the query's own loops.
        let mut subquery_accesses: Vec<CollectionAccess> = Vec::new();
        let mut let_bindings_info: Vec<LetBinding> = Vec::new();
        let mut filters_info: Vec<FilterInfo> = Vec::new();

        // Timing accumulators
        let mut collection_scan_us: u64 = 0;
        let mut filter_us: u64 = 0;
        let mut sort_us: u64 = 0;
        let mut limit_us: u64 = 0;
        let mut return_projection_us: u64 = 0;

        // First, evaluate all LET clauses
        let let_start = Instant::now();
        // Bind variables stay in `self.bind_vars`; see `execute_with_stats`.
        let mut initial_bindings = outer.clone();

        let mut steps = Vec::new();
        let mut total_docs_scanned = 0usize;
        let mut fused = vec![false; query.let_clauses.len()];
        let mut pos = 0;
        while pos < query.let_clauses.len() {
            let remaining = &query.let_clauses[pos..];
            let start = Instant::now();
            let mut scanned = 0;
            let mut note = String::new();
            let shared = self.share_collect(remaining, &mut initial_bindings, |n, why| {
                scanned = n;
                note = why.into()
            })?;
            let n = shared.max(1);
            if shared == 0 {
                self.bind_let(&remaining[0], &mut initial_bindings)?;
            }
            let elapsed = start.elapsed().as_micros() as u64;
            let mut step = profile("LET", 1, std::slice::from_ref(&initial_bindings), elapsed);
            if shared > 0 {
                fused[pos..pos + n].fill(true);
                total_docs_scanned += scanned;
                step.operator = "SHARED COLLECT".into();
                step.input_rows = scanned;
                step.detail = Some(format!("{n} aggregates shared one scan of {note}"));
                subquery_accesses.push(CollectionAccess {
                    name: note,
                    variable: String::new(),
                    access_type: "shared_collect".into(),
                    index_used: None,
                    index_type: None,
                    documents_count: scanned,
                    auto_index_candidate: None,
                    subquery: Some(format!("LET {}", remaining[0].variable)),
                    estimated: None,
                    estimated_rows: None,
                });
            } else if matches!(
                remaining,
                [
                    LetClause {
                        expression: Expression::Subquery(_),
                        ..
                    },
                    LetClause {
                        expression: Expression::Subquery(_),
                        ..
                    },
                    ..
                ]
            ) {
                step.detail = Some(format!("Separate scans: {note}"));
            }
            steps.push(step);
            for (j, l) in remaining[..n].iter().enumerate() {
                let_bindings_info.push(LetBinding {
                    variable: l.variable.clone(),
                    is_subquery: matches!(l.expression, Expression::Subquery(_)),
                    time_us: if j == 0 { elapsed } else { 0 },
                });
            }
            pos += n;
        }
        let mut let_clauses_us = let_start.elapsed().as_micros() as u64;
        for (i, let_clause) in query.let_clauses.iter().enumerate() {
            if fused[i] {
                continue;
            }
            self.explain_subqueries(
                &let_clause.expression,
                Some(&initial_bindings),
                &format!("LET {}", let_clause.variable),
                depth,
                &mut subquery_accesses,
                &mut warnings,
            );
        }

        // Paths that answer the whole query from an index before the
        // pipeline below runs: a count read from index entries, or rows read
        // in SORT order with an early stop.
        let counted = matches!(self.try_index_count(query, &initial_bindings), Ok(Some(_)));
        // A FILTER + SORT + LIMIT read in index order is reported from the
        // read itself: what it read, what each FILTER kept, no sort.
        let sorted_start = Instant::now();
        let mut sorted_read = if counted || super::execution::has_window_functions(query) {
            None
        } else {
            self.index_sorted_read(query, &initial_bindings)
                .ok()
                .flatten()
        };
        let sorted_read_us = sorted_start.elapsed().as_micros() as u64;
        let sort_index = if counted || super::execution::has_window_functions(query) {
            None
        } else {
            match &sorted_read {
                Some(read) => Some(read.index.clone()),
                None => self.bare_sort_index(query, &initial_bindings),
            }
        };
        let read_in_sort_order = sorted_read.is_some();
        if let Some(name) = &sort_index {
            warnings.push(format!(
                "optimizer: rows read in SORT order from index '{name}'"
            ));
        }

        // `FOR … SORT DISTANCE(…) LIMIT n` served by a geo index (P11).
        let geo_sort_index = self
            .geo_sort_candidates(query, &initial_bindings)
            .map(|(_, name)| name);
        if let Some(name) = &geo_sort_index {
            warnings.push(format!(
                "optimizer: SORT DISTANCE(...) LIMIT served by geo index '{}'",
                name
            ));
        }

        // Execution Phase - Measure everything

        let mut rows: Vec<Context> = vec![initial_bindings.clone()];

        // Optimization: Check if we can push LIMIT down to storage scan
        let scan_limit = if query.sort_clause.is_none() && !query.paginated() {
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

            if for_count == 1
                && filter_count == 0
                && !super::execution::has_collect(&query.body_clauses)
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

        // The LIMIT the run pushes into the loop's index read.
        let index_limit =
            if super::execution::has_window_functions(query) || query.needs_full_pipeline() {
                None
            } else {
                self.indexed_filter_limit(query, &initial_bindings)
            };

        // Iterate through body clauses (FOR, FILTER, etc.)
        let clauses = if !query.body_clauses.is_empty() {
            &query.body_clauses
        } else {
            // Fallback for empty body clauses (legacy path not fully instrumented here)
            &query.body_clauses
        };

        let mut i = 0;
        while i < clauses.len() {
            let at = i;
            let before = rows.len();
            let scan_before = collection_scan_us;
            let prior_scanned = total_docs_scanned;
            let step_start = Instant::now();
            match &clauses[i] {
                BodyClause::For(for_clause) => {
                    let scan_start = Instant::now();

                    // Optimization: Check for Index Usage (Index Scan)
                    let mut used_index = false;
                    let mut index_name: Option<String> = None;
                    let mut index_type: Option<String> = None;
                    let mut estimated_rows: Option<usize> = None;
                    let mut auto_index_candidate: Option<String> = None;
                    let mut walked = false;

                    // Check if the FILTERs after the FOR can use an index
                    // (all of them, as execution does).
                    let filters = leading_filters(clauses, i + 1);
                    // The run folds such a COLLECT from the collection's
                    // column blocks; the rows are the same.
                    let from_blocks = scan_limit
                        .is_none()
                        .then(|| self.block_collect_note(clauses, i, &rows))
                        .flatten();
                    let in_blocks = from_blocks.is_some();
                    warnings.extend(from_blocks);
                    let sorted_here = if collections_info.is_empty() {
                        sorted_read.take()
                    } else {
                        None
                    };
                    if let Some(read) = sorted_here {
                        // The first loop, read in SORT order: its rows are
                        // those the walk kept, every FILTER already checked
                        // on each document it read.
                        used_index = true;
                        walked = true;
                        index_type = Some(read.index_type);
                        estimated_rows = Some(read.entries);
                        total_docs_scanned += read.read;
                        collection_scan_us += sorted_read_us;
                        rows = read
                            .docs
                            .iter()
                            .map(|doc| {
                                let mut ctx = initial_bindings.clone();
                                ctx.insert(for_clause.variable.clone(), doc.to_value());
                                ctx
                            })
                            .collect();
                        for (filter, (before, after)) in filters.iter().zip(read.filter_counts) {
                            self.explain_subqueries(
                                filter,
                                rows.first(),
                                "FILTER",
                                depth,
                                &mut subquery_accesses,
                                &mut warnings,
                            );
                            filters_info.push(FilterInfo {
                                expression: format_expression(filter),
                                index_candidate: None,
                                can_use_index: false,
                                documents_before: before,
                                documents_after: after,
                                time_us: 0,
                            });
                        }
                        i += 1 + filters.len();
                    } else if let Some(index_filter) = conjunction(&filters) {
                        let is_collection = if let Some(src) = &for_clause.source_variable {
                            src == &for_clause.collection
                        } else {
                            !for_clause.collection.is_empty()
                        };

                        // Mirror execution: a row-policy collection is
                        // scanned, not index-read (audit H2).
                        if is_collection && !self.row_policy_applies(&for_clause.collection) {
                            if let Ok(collection) = self.get_collection(&for_clause.collection) {
                                // EXPLAIN uses the first row's context (or
                                // an empty one) — sufficient for the
                                // structural decision of whether an index
                                // would be used at runtime.
                                let probe_ctx = rows.first().cloned().unwrap_or_default();
                                // As the run reads it: the loop's indexHint
                                // first, and a forced one that cannot serve
                                // fails here as it fails there.
                                let hint = IndexHint::of(for_clause);
                                let lookup_limit = index_limit.filter(|_| {
                                    self.filter_fully_covered_by_index(
                                        &index_filter,
                                        &for_clause.variable,
                                        &probe_ctx,
                                    )
                                });
                                if let Some((docs, name, ty)) = self
                                    .lookup_index_for_filter_hinted(
                                        &collection,
                                        &index_filter,
                                        &for_clause.variable,
                                        &probe_ctx,
                                        lookup_limit,
                                        hint.as_ref(),
                                    )?
                                {
                                    used_index = true;
                                    // A hinted read was not compared.
                                    if hint.as_ref().is_none_or(|h| !h.served_by(&name)) {
                                        estimated_rows = self.chosen_read_estimate(
                                            &collection,
                                            &index_filter,
                                            &for_clause.variable,
                                            &probe_ctx,
                                            &name,
                                        );
                                    }
                                    index_name = Some(name);
                                    index_type = Some(ty);
                                    // The run folds such a read into its
                                    // COLLECT; the rows are the same.
                                    if scan_limit.is_none()
                                        && !in_blocks
                                        && !self.tx_wrote(&for_clause.collection)
                                    {
                                        warnings.extend(self.index_collect_note(
                                            clauses,
                                            i,
                                            &rows,
                                            &index_filter,
                                        ));
                                        warnings.extend(self.range_collect_note(
                                            clauses,
                                            i,
                                            &rows,
                                            &index_filter,
                                        ));
                                    }

                                    let mut new_rows = Vec::new();
                                    for ctx in &rows {
                                        for doc in &docs {
                                            let mut new_ctx = ctx.clone();
                                            new_ctx.insert(
                                                for_clause.variable.clone(),
                                                doc.to_value(),
                                            );
                                            new_rows.push(new_ctx);
                                        }
                                    }
                                    rows = new_rows;
                                    total_docs_scanned += docs.len();
                                    // The FILTERs run next on these rows, as
                                    // the run re-checks every one of them.
                                    i += 1;
                                } else if let Some(cond) = self.extract_indexable_condition(
                                    &index_filter,
                                    &for_clause.variable,
                                    &probe_ctx,
                                ) {
                                    if self.would_auto_index(
                                        &collection,
                                        &cond.field,
                                        Some(&cond.value),
                                    ) {
                                        auto_index_candidate = Some(cond.field);
                                    }
                                }
                                warnings.extend(hint.and_then(|h| {
                                    h.unserved_warning(
                                        &for_clause.collection,
                                        index_name.as_deref(),
                                    )
                                }));
                                if !used_index {
                                    warnings.extend(self.or_scan_reasons(
                                        &collection,
                                        &index_filter,
                                        &for_clause.variable,
                                        &probe_ctx,
                                    ));
                                }
                            }
                        }
                    }

                    // The second pass execution makes when the planner
                    // leaves the stage to the scan.
                    if !used_index {
                        if let Some(stage) =
                            self.try_subquery_index_stage(for_clause, &filters, &rows, scan_limit)?
                        {
                            used_index = true;
                            index_name = Some(stage.index_name);
                            index_type = Some(stage.index_type);
                            rows = stage.rows;
                            total_docs_scanned += stage.docs_read;
                            i += 1 + filters.len();
                        }
                    }

                    // A scan folded into its COLLECT, as execution runs it.
                    let mut streamed = false;
                    if !used_index {
                        if let Some(run) = self.try_scan_collect(clauses, i, &rows)? {
                            let folded = &clauses[i + 1..i + run.consumed - 1];
                            let folded_filters = folded.iter().filter_map(|c| match c {
                                BodyClause::Filter(f) => Some(&f.expression),
                                _ => None,
                            });
                            for (expr, (before, after)) in folded_filters.zip(run.filters) {
                                filters_info.push(FilterInfo {
                                    expression: format_expression(expr),
                                    index_candidate: None,
                                    can_use_index: false,
                                    documents_before: before,
                                    documents_after: after,
                                    // Inside the scan's time.
                                    time_us: 0,
                                });
                            }
                            // Said already, when the run takes them from
                            // the column blocks.
                            if !in_blocks {
                                warnings.push(run.note);
                            }
                            rows = run.rows;
                            total_docs_scanned += run.scanned;
                            i += run.consumed;
                            streamed = true;
                        }
                    }

                    // A columnar collection whose COLLECT the run folds
                    // from the arrays of its blocks: the same call.
                    if !used_index && !streamed && scan_limit.is_none() {
                        if let Some(run) = self.try_columnar_collect(clauses, i, &rows)? {
                            let folded = &clauses[i + 1..i + run.consumed - 1];
                            let folded_filters = folded.iter().filter_map(|c| match c {
                                BodyClause::Filter(f) => Some(&f.expression),
                                _ => None,
                            });
                            for (expr, (before, after)) in folded_filters.zip(run.filters) {
                                filters_info.push(FilterInfo {
                                    expression: format_expression(expr),
                                    index_candidate: None,
                                    can_use_index: false,
                                    documents_before: before,
                                    documents_after: after,
                                    time_us: 0,
                                });
                            }
                            // A count the run reads from the arrays
                            // before it gets here says so itself.
                            warnings.push(if counted && collections_info.is_empty() {
                                counted_in_arrays(&for_clause.collection)
                            } else {
                                run.note
                            });
                            rows = run.rows;
                            total_docs_scanned += run.scanned;
                            i += run.consumed;
                            streamed = true;
                        }
                    }

                    // A columnar collection, read as the run reads it: the
                    // columns the query reads, for the rows the FILTERs that
                    // follow keep (they still run on them next).
                    let mut columnar_read = false;
                    if !used_index && !streamed {
                        if let Some(first) = rows.first() {
                            // What the run reads of the row, which it
                            // records before it starts.
                            let projection = super::projection::scan_projection(query)
                                .filter(|(scanned, _)| std::ptr::eq(*scanned, for_clause))
                                .map(|(_, fields)| fields);
                            if let Some((note, indexes)) = self.columnar_note(
                                for_clause,
                                &filters,
                                first,
                                scan_limit,
                                projection.as_deref(),
                            )? {
                                if let Some(docs) =
                                    self.columnar_for_rows(for_clause, &filters, first, scan_limit)?
                                {
                                    columnar_read = true;
                                    warnings.push(if counted && collections_info.is_empty() {
                                        counted_in_arrays(&for_clause.collection)
                                    } else {
                                        note
                                    });
                                    if !indexes.is_empty() {
                                        index_name = Some(indexes.join(", "));
                                        index_type = Some("Columnar".to_string());
                                    }
                                    let mut new_rows = Vec::new();
                                    for ctx in &rows {
                                        for doc in &docs {
                                            let mut new_ctx = ctx.clone();
                                            new_ctx
                                                .insert(for_clause.variable.clone(), doc.clone());
                                            new_rows.push(new_ctx);
                                        }
                                    }
                                    total_docs_scanned += docs.len() * rows.len();
                                    rows = new_rows;
                                    i += 1;
                                }
                            }
                        }
                    }

                    if !used_index && !streamed && !columnar_read {
                        // Full Scan or Range
                        let mut new_rows = Vec::new();
                        let mut clause_docs_scanned = 0;

                        let mut by_blocks = false;
                        let mut on_bytes = false;
                        for ctx in &rows {
                            // Measure iterator creation/fetching time as part of scan.
                            // A time series with column blocks is read as the
                            // run reads it: only the blocks that may hold a row.
                            let docs = match self.block_pruned_docs(
                                for_clause,
                                &filters,
                                ctx,
                                scan_limit,
                                index_limit.filter(|_| i == 0 && rows.len() == 1),
                            )? {
                                Some(scan) => {
                                    by_blocks |= scan.by_blocks;
                                    on_bytes |= scan.on_bytes;
                                    clause_docs_scanned += scan.visited;
                                    scan.docs
                                }
                                None => {
                                    let docs =
                                        self.get_for_source_docs(for_clause, ctx, scan_limit)?;
                                    clause_docs_scanned += docs.len();
                                    docs
                                }
                            };
                            for doc in docs {
                                let mut new_ctx = ctx.clone();
                                new_ctx.insert(for_clause.variable.clone(), doc);
                                new_rows.push(new_ctx);
                            }
                        }
                        rows = new_rows;
                        total_docs_scanned += clause_docs_scanned;
                        i += 1;
                        if by_blocks {
                            warnings.push(format!(
                                "optimizer: '{}' read by its column blocks: only the \
                                 documents of the blocks that may hold a row of the FILTER",
                                for_clause.collection
                            ));
                        }
                        if on_bytes {
                            warnings.push(format!(
                                "optimizer: FILTER on '{}' checked on the stored documents: \
                                 only those it keeps are decoded",
                                for_clause.collection
                            ));
                        }
                    }

                    collection_scan_us += scan_start.elapsed().as_micros() as u64;

                    // The geo SORT rule replaces the scan of the (single) FOR.
                    let geo_sorted =
                        !used_index && collections_info.is_empty() && geo_sort_index.is_some();
                    if geo_sorted {
                        index_name = geo_sort_index.clone();
                        index_type = Some("Geo".to_string());
                    }

                    // `FOR v IN NEAR(...)` already read the geo index inside
                    // the function. Name that access; an empty collection
                    // string would otherwise be reported as a full scan.
                    let near = self.near_source(for_clause);
                    let mut access_name = for_clause.collection.clone();
                    if let Some((coll, idx)) = &near {
                        if !coll.is_empty() {
                            access_name = coll.clone();
                        }
                        if let Some(idx) = idx {
                            index_name = Some(idx.clone());
                            index_type = Some("Geo".to_string());
                            warnings.push(format!("NEAR served by geo index '{idx}'"));
                        }
                    }

                    // The first loop is the one an index count or an
                    // index-ordered read answers.
                    let first = collections_info.is_empty();
                    let sorted_by_index = first && !counted && sort_index.is_some();
                    if sorted_by_index {
                        index_name = sort_index.clone();
                    }

                    // A columnar collection is read from its arrays, by
                    // whichever path took it.
                    let columnar = self.is_columnar_name(&for_clause.collection);

                    // Record Collection Info
                    collections_info.push(CollectionAccess {
                        name: access_name,
                        variable: for_clause.variable.clone(),
                        access_type: if near.is_some() {
                            "geo_near".to_string()
                        } else if geo_sorted {
                            "geo_index_sort".to_string()
                        } else if first && counted && columnar {
                            "columnar_count".to_string()
                        } else if first && counted {
                            "index_count".to_string()
                        } else if sorted_by_index {
                            "index_sort".to_string()
                        } else if used_index {
                            "index_lookup".to_string()
                        } else if columnar_read || (streamed && columnar) {
                            "columnar_scan".to_string()
                        } else if scan_limit.is_some() {
                            "limited_scan".to_string()
                        } else {
                            "full_scan".to_string()
                        },
                        index_used: index_name,
                        index_type,
                        documents_count: total_docs_scanned - prior_scanned,
                        auto_index_candidate,
                        subquery: None,
                        estimated: None,
                        // What the FILTER's index read chose, or the
                        // entries of the range an index-ordered read walked;
                        // an index count or a bare index SORT reports none.
                        estimated_rows: if walked {
                            estimated_rows
                        } else {
                            estimated_rows
                                .filter(|_| used_index && !sorted_by_index && !(first && counted))
                        },
                    });
                }
                BodyClause::Filter(filter_clause) => {
                    self.explain_subqueries(
                        &filter_clause.expression,
                        rows.first(),
                        "FILTER",
                        depth,
                        &mut subquery_accesses,
                        &mut warnings,
                    );
                    let filter_start = Instant::now();
                    let before_count = rows.len();
                    rows.retain(|ctx| self.filter_row(&filter_clause.expression, ctx));
                    let after_count = rows.len();
                    let duration = filter_start.elapsed().as_micros() as u64;
                    filter_us += duration;

                    filters_info.push(FilterInfo {
                        expression: format_expression(&filter_clause.expression),
                        index_candidate: None,
                        can_use_index: false, // Already checked in FOR loop optimization
                        documents_before: before_count,
                        documents_after: after_count,
                        time_us: duration,
                    });
                    i += 1;
                }
                BodyClause::Let(let_clause) => {
                    self.explain_subqueries(
                        &let_clause.expression,
                        rows.first(),
                        &format!("LET {}", let_clause.variable),
                        depth,
                        &mut subquery_accesses,
                        &mut warnings,
                    );
                    let let_start = Instant::now();
                    for ctx in &mut rows {
                        self.bind_let(let_clause, ctx)?;
                    }
                    let_clauses_us += let_start.elapsed().as_micros() as u64;
                    i += 1;
                }
                // Grouped as execution groups them, so the rows counted after
                // it are the groups.
                BodyClause::Collect(collect) => {
                    rows = self.execute_collect(collect, rows)?;
                    i += 1;
                }
                BodyClause::Insert(_) | BodyClause::Update(_) | BodyClause::Remove(_) => {
                    i += 1;
                }
                _ => {
                    i += 1;
                }
            }
            let elapsed = step_start.elapsed().as_micros() as u64;
            match &clauses[at] {
                BodyClause::For(_) => {
                    let op = if matches!(clauses[i - 1], BodyClause::Collect(_)) {
                        "FOR + COLLECT"
                    } else if i > at + 1 {
                        "FOR + FILTER"
                    } else {
                        "FOR"
                    };
                    let mut step = profile(op, before, &rows, collection_scan_us - scan_before);
                    if let Some(a) = collections_info.last() {
                        step.detail = Some(match &a.index_used {
                            Some(idx) => format!("{} using {idx}", a.access_type),
                            None if a.access_type == "full_scan"
                                && leading_filters(clauses, at + 1).is_empty() =>
                            {
                                "full_scan: no leading FILTER for an index lookup".into()
                            }
                            None if a.access_type == "full_scan" => {
                                "full_scan: no applicable index selected for the leading filters"
                                    .into()
                            }
                            None => a.access_type.clone(),
                        });
                    }
                    steps.push(step);
                }
                BodyClause::Collect(_) => steps.push(profile("COLLECT", before, &rows, elapsed)),
                BodyClause::Filter(_) => steps.push(profile("FILTER", before, &rows, elapsed)),
                BodyClause::Let(_) => steps.push(profile("LET", before, &rows, elapsed)),
                _ => {}
            }
        }

        // Apply SORT, unless the rows were read in its order.
        if let Some(sort) = query.sort_clause.as_ref().filter(|_| !read_in_sort_order) {
            let sort_start = Instant::now();
            rows = self.sort_rows(rows, &sort.fields)?;
            sort_us = sort_start.elapsed().as_micros() as u64;
            steps.push(profile("SORT", rows.len(), &rows, sort_us));
        }

        // Apply LIMIT
        let mut documents_returned = rows.len();
        let mut limit_offset_val: usize = 0;
        let mut limit_count_val: Option<usize> = None;
        if let Some(limit) = &query.limit_clause {
            let before = rows.len();
            let limit_start = Instant::now();
            let (offset, count) = self.eval_limit(limit, &initial_bindings)?;
            limit_offset_val = offset;
            limit_count_val = count;

            let start = limit_offset_val.min(rows.len());
            let end = match limit_count_val {
                Some(count) => start.saturating_add(count).min(rows.len()),
                None => rows.len(),
            };
            rows = rows[start..end].to_vec();
            documents_returned = if limit.paginate { 1 } else { rows.len() };
            limit_us = limit_start.elapsed().as_micros() as u64;
            steps.push(profile("LIMIT", before, &rows, limit_us));
        }

        // LETs after LIMIT, then RETURN: their subqueries see the first row
        // left.
        for let_clause in &query.post_limit_lets {
            self.explain_subqueries(
                &let_clause.expression,
                rows.first(),
                &format!("LET {}", let_clause.variable),
                depth,
                &mut subquery_accesses,
                &mut warnings,
            );
        }
        if let Some(ref return_clause) = query.return_clause {
            let first_row = rows.first().or_else(|| {
                // A query with no loop returns one row: its bindings.
                query
                    .body_clauses
                    .iter()
                    .all(|c| !matches!(c, BodyClause::For(_)))
                    .then_some(&initial_bindings)
            });
            self.explain_subqueries(
                &return_clause.expression,
                first_row,
                "RETURN",
                depth,
                &mut subquery_accesses,
                &mut warnings,
            );
        }

        // Apply RETURN Projection
        if let Some(ref return_clause) = query.return_clause {
            let proj_start = Instant::now();
            for ctx in &rows {
                let _ = self.evaluate_expr_with_context(&return_clause.expression, ctx);
            }
            return_projection_us = proj_start.elapsed().as_micros() as u64;
            steps.push(OperatorProfile {
                operator: "RETURN".into(),
                input_rows: rows.len(),
                output_rows: documents_returned,
                time_us: return_projection_us,
                estimated_binding_bytes: None,
                detail: None,
            });
        }

        let total_us = total_start.elapsed().as_micros() as u64;

        collections_info.extend(subquery_accesses);
        warnings.extend(clause_notes(query));
        Ok(QueryExplain {
            steps,
            collections: collections_info,
            let_bindings: let_bindings_info,
            filters: filters_info,
            sort: query.sort_clause.as_ref().map(|s| SortInfo {
                field: s
                    .fields
                    .iter()
                    .map(|(e, _)| format_expression(e))
                    .collect::<Vec<_>>()
                    .join(", "),
                direction: if s.fields.first().map(|(_, asc)| *asc).unwrap_or(true) {
                    "ASC".to_string()
                } else {
                    "DESC".to_string()
                },
                time_us: sort_us,
                index: sort_index.clone(),
            }),
            limit: query.limit_clause.as_ref().map(|_l| LimitInfo {
                offset: limit_offset_val,
                count: limit_count_val,
            }),
            timing: ExecutionTiming {
                total_us,
                let_clauses_us,
                collection_scan_us,
                filter_us,
                sort_us,
                limit_us,
                return_projection_us,
            },
            documents_scanned: total_docs_scanned,
            documents_returned,
            warnings,
            plan_only: false,
        })
    }

    /// `FOR v IN NEAR(collection, …, field)`: the collection name, and the
    /// geo index when both the collection and the field are a literal or a
    /// bind variable. `None` when the source is not a `NEAR` call.
    fn near_source(&self, for_clause: &ForClause) -> Option<(String, Option<String>)> {
        let Expression::FunctionCall { name, args } = for_clause.source_expression.as_ref()? else {
            return None;
        };
        if !name.eq_ignore_ascii_case("NEAR") {
            return None;
        }
        let collection = args.first().and_then(|a| self.static_string(a));
        let field = args.get(3).and_then(|a| self.static_string(a));
        let index = match (&collection, &field) {
            (Some(coll), Some(field)) => self.get_collection(coll).ok().and_then(|c| {
                c.readable_geo_indexes()
                    .into_iter()
                    .find(|g| g.field == *field)
                    .map(|g| g.name)
            }),
            _ => None,
        };
        Some((collection.unwrap_or_default(), index))
    }

    /// A string literal, or a bind variable bound to a string.
    fn static_string(&self, expr: &Expression) -> Option<String> {
        match expr {
            Expression::Literal(Value::String(s)) => Some(s.clone()),
            Expression::BindVariable(name) => self
                .bind_vars
                .get(name)
                .and_then(Value::as_str)
                .map(str::to_string),
            _ => None,
        }
    }
}
