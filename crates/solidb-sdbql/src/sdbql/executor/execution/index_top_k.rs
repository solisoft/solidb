//! `FILTER … SORT … LIMIT` through a compound index, with a sort the index
//! order cannot give: the matches are streamed and only the first
//! `offset + count` of the sorted order are ever held.
//!
//! `FOR j IN _jobs FILTER j.state IN ["pending", "failed"] AND j.run_at <= @now
//! SORT j.priority DESC, j.run_at ASC LIMIT 4` is the claim query of a job
//! queue. An index `[state, run_at, priority]` narrows the read to the jobs
//! due, but cannot hand them over in `priority` order, so
//! [`super::index_sort`] declines it. The ordinary path then read every due
//! job into memory, decoded each into a row and only then kept four: a queue
//! that had piled up a few hundred thousand failed jobs took gigabytes per
//! poll, and a worker polling every second or two stacked those reads until
//! the server was killed for its memory.
//!
//! Here the documents the index names are decoded one at a time, checked
//! against every FILTER and compared with the worst row kept so far; at most
//! twice `offset + count` rows are held at any time. The index ranges are the
//! ones the ordinary path reads, in the same order, and ties are broken by
//! that order, so the rows returned are the ones it returned.
//!
//! Same guards as [`super::index_sort`]: a plain collection loop, no row
//! policy, no write of the running transaction, not columnar, not sharded;
//! the LETs between the FILTERs and the SORT are bound on the kept rows only,
//! so the SORT may read nothing but the loop variable.

use std::cmp::Ordering;

use serde_json::Value;

use super::super::helpers::compare_key_rows;
use super::super::index_opt::{conjunction, leading_filters, IndexHint};
use super::super::types::{Context, MutationStats, QueryExecutionResult};
use super::super::window::contains_window_functions;
use super::super::QueryExecutor;
use super::clauses::BUDGET_CHECK_INTERVAL;
use crate::error::DbResult;
use crate::sdbql::ast::{expression_any, BodyClause, Expression, LetClause, Query};
use crate::storage::serializer::deserialize_doc;

/// A kept row: its sort keys, its position in the read (the tiebreaker of a
/// stable sort) and the row.
type Kept = (Vec<Value>, u64, Context);

/// The parts of `FOR v IN c FILTER … [LET …]* SORT … LIMIT …` this path
/// serves.
struct TopKPlan<'q> {
    for_clause: &'q crate::sdbql::ast::ForClause,
    filters: Vec<&'q Expression>,
    lets: Vec<&'q LetClause>,
    sort: &'q [(Expression, bool)],
}

fn top_k_plan(query: &Query) -> Option<TopKPlan<'_>> {
    if !super::guards::query_allows_fast_path(
        query,
        super::guards::QueryAllow::SORT_LIMIT_WITH_LETS,
    ) {
        return None;
    }
    let sort = query.sort_clause.as_ref()?;
    if sort.fields.is_empty() {
        return None;
    }
    let (BodyClause::For(for_clause), rest) = query.body_clauses.split_first()? else {
        return None;
    };
    // OPTIONS for the index hint, honoured below; a columnar tag is not
    // read by an index.
    if !super::guards::is_plain_collection_loop(
        for_clause,
        super::guards::ForLoopAllow::WITH_OPTIONS,
    ) || for_clause.options.as_ref().is_some_and(|o| o.tag.is_some())
    {
        return None;
    }
    let var = for_clause.variable.as_str();
    // The SORT is evaluated on the loop variable alone, before the LETs: it
    // may read nothing else, and compute nothing but a value.
    if sort.fields.iter().any(|(expr, _)| {
        expression_any(expr, &mut |e| match e {
            Expression::Variable(v) => v != var,
            Expression::FunctionCall { name, args } => {
                !super::super::const_fold::is_pure_function(name, args.len())
            }
            Expression::Subquery(_)
            | Expression::Lambda { .. }
            | Expression::WindowFunctionCall { .. } => true,
            _ => false,
        })
    }) {
        return None;
    }
    let filters = leading_filters(&query.body_clauses, 1);
    if filters.is_empty() {
        return None;
    }
    let lets = rest[filters.len()..]
        .iter()
        .map(|c| match c {
            BodyClause::Let(l) if !contains_window_functions(&l.expression) => Some(l),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    if query
        .post_limit_lets
        .iter()
        .any(|l| contains_window_functions(&l.expression))
        || query
            .return_clause
            .as_ref()
            .is_some_and(|rc| contains_window_functions(&rc.expression))
    {
        return None;
    }
    Some(TopKPlan {
        for_clause,
        filters,
        lets,
        sort: &sort.fields,
    })
}

impl QueryExecutor<'_> {
    /// The query's result, or `Ok(None)` when it has to be run the ordinary
    /// way. Tried after [`Self::try_index_sort_limit`].
    pub(super) fn try_index_top_k(
        &self,
        query: &Query,
        bindings: &Context,
    ) -> DbResult<Option<QueryExecutionResult>> {
        let Some(plan) = top_k_plan(query) else {
            return Ok(None);
        };
        let name = &plan.for_clause.collection;
        if !self.collection_allows_fast_path(name, Some(bindings)) {
            return Ok(None);
        }
        let Some(db_name) = self.database.as_ref() else {
            return Ok(None);
        };
        let Ok(database) = self.storage.get_database(db_name) else {
            return Ok(None);
        };
        if self.is_columnar(&database, name) {
            return Ok(None);
        }
        // The protected-collection guard among them: its error is reported
        // by the ordinary path.
        let Ok(collection) = self.get_collection(name) else {
            return Ok(None);
        };
        let Some(limit) = query.limit_clause.as_ref() else {
            return Ok(None);
        };
        let Ok((offset, Some(count))) = self.eval_limit(limit, bindings) else {
            return Ok(None);
        };
        let Some(want) = offset.checked_add(count) else {
            return Ok(None);
        };
        if want == 0 || want > self.max_intermediate_rows() {
            return Ok(None);
        }
        let var = &plan.for_clause.variable;
        let Some(filter) = conjunction(&plan.filters) else {
            return Ok(None);
        };
        // The ranges the ordinary index read would walk, in its order (both
        // decline sharded collections). A hint is honoured as there: its
        // first index is tried first, so this path serves only when that
        // index is a compound one and serves the FILTER; anything else
        // (another kind of index, a forced hint it cannot serve) is left to
        // the ordinary path.
        let ranges = match IndexHint::of(plan.for_clause).filter(|h| !h.names.is_empty()) {
            Some(hint) => {
                let first = &hint.names[0];
                let compound = collection
                    .readable_indexes()
                    .iter()
                    .any(|i| i.name == *first && i.fields.len() > 1);
                if !compound {
                    return Ok(None);
                }
                self.hinted_composite_read(&collection, &filter, var, bindings, first)
            }
            None => self.composite_read_ranges(&collection, &filter, var, bindings, false),
        };
        let Some(ranges) = ranges else {
            return Ok(None);
        };

        let ascending: Vec<bool> = plan.sort.iter().map(|(_, asc)| *asc).collect();
        let cmp = |a: &Kept, b: &Kept| compare_key_rows(&a.0, &b.0, &ascending).then(a.1.cmp(&b.1));
        // Rows are let in up to twice `want`, then cut back to `want`: the
        // cut is linear, so the whole read stays O(N) comparisons.
        let high_water = want.saturating_mul(2).max(64);
        let mut kept: Vec<Kept> = Vec::with_capacity(high_water.min(4096));
        // The last row kept at the latest cut: a row sorting after it can
        // never be among the first `want`.
        let mut worst: Option<(Vec<Value>, u64)> = None;
        let mut seq = 0u64;
        let mut visited = 0usize;

        for (prefix, start, end) in &ranges {
            collection.for_each_indexed_doc_bytes(prefix, start, end, |bytes| {
                visited += 1;
                if visited.is_multiple_of(BUDGET_CHECK_INTERVAL) {
                    self.check_budget(kept.len())?;
                }
                // An undecodable document is passed over, as the index read
                // of the ordinary path drops it.
                let Ok(doc) = deserialize_doc(bytes) else {
                    return Ok(());
                };
                let mut ctx = bindings.clone();
                ctx.insert(var.clone(), doc.into_value());
                if !plan.filters.iter().all(|f| self.filter_row(f, &ctx)) {
                    return Ok(());
                }
                let keys = plan
                    .sort
                    .iter()
                    .map(|(expr, asc)| self.sort_key(expr, *asc, &ctx))
                    .collect::<DbResult<Vec<_>>>()?;
                let at = seq;
                seq += 1;
                if let Some((worst_keys, worst_seq)) = &worst {
                    // Equal keys: this row was read later, so it sorts after.
                    let order =
                        compare_key_rows(&keys, worst_keys, &ascending).then(at.cmp(worst_seq));
                    if order != Ordering::Less {
                        return Ok(());
                    }
                }
                kept.push((keys, at, ctx));
                if kept.len() >= high_water {
                    kept.select_nth_unstable_by(want - 1, cmp);
                    kept.truncate(want);
                    let last = kept.iter().max_by(|a, b| cmp(a, b)).expect("want > 0");
                    worst = Some((last.0.clone(), last.1));
                }
                Ok(())
            })?;
        }

        if kept.len() > want {
            kept.select_nth_unstable_by(want - 1, cmp);
            kept.truncate(want);
        }
        kept.sort_by(cmp);
        self.check_budget(kept.len())?;
        let rows: Vec<Context> = kept.into_iter().map(|(_, _, ctx)| ctx).collect();
        let results = self.limited_rows_out(query, &plan.lets, offset, rows)?;
        Ok(Some(QueryExecutionResult {
            results,
            mutations: MutationStats::new(),
        }))
    }
}
