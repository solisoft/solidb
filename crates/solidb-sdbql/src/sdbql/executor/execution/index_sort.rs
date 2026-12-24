//! `FILTER … SORT … LIMIT` read in SORT order from an index.
//!
//! `FOR v IN c FILTER v.tenant == x [AND v.archived == null …] SORT v.created
//! DESC LIMIT 25` is the list page of a multi-tenant application. Without this
//! path the executor reads every document of the tenant, sorts them all and
//! keeps 25. With an index `[tenant, archived, created]` the entries under the
//! prefix `tenant == x, archived == null` are already in `created` order, so
//! reading that range from the right end and stopping at the 25th row that
//! passes the FILTER returns the same rows.
//!
//! `FOR o IN orders FILTER o.created_at >= @lo AND o.created_at < @hi SORT
//! o.created_at DESC LIMIT 20` is the same read with nothing fixed: a
//! single-field index on `created_at` is walked over the window `[lo, hi)`
//! from its upper end. Range conditions on the sort field bound the walk of a
//! compound index too. [`QueryExecutor::plan_sorted_read`] decides which
//! index, if any, can be trusted with the query.
//!
//! Same guards as the index count — the protected-collection check, row
//! policies, search views, columnar and sharded collections — and anything
//! the index cannot serve is handed back to the ordinary path.

use super::super::index_opt::{conjunction, leading_filters, SortedReadPlan};
use super::super::types::{Context, MutationStats, QueryExecutionResult};
use super::super::window::contains_window_functions;
use super::super::QueryExecutor;
use crate::error::DbResult;
use crate::sdbql::ast::{BodyClause, Expression, ForClause, LetClause, Query, ReturnClause};
use crate::storage::{Collection, Document};

/// The parts of `FOR v IN c FILTER … [LET …]* SORT v.f LIMIT …` this path
/// serves: the loop, its FILTERs, the LETs after them, the sort field and
/// direction.
pub(super) struct SortPlan<'q> {
    pub(super) for_clause: &'q ForClause,
    pub(super) filters: Vec<&'q Expression>,
    pub(super) lets: Vec<&'q LetClause>,
    /// The sorted field as an index names it: `code`, or `facts.code` for
    /// `SORT d.facts.code`.
    pub(super) sort_field: String,
    pub(super) ascending: bool,
}

/// `v.a.b.c` as the index field `a.b.c`, when `expr` is a chain of field
/// reads on `var`. A segment that itself holds a dot (`` v.`a.b`.c ``) could
/// not be told from a deeper path, so it is not served.
pub(super) fn sort_path(expr: &Expression, var: &str) -> Option<String> {
    let mut segments = Vec::new();
    let mut at = expr;
    loop {
        match at {
            Expression::FieldAccess(base, field) => {
                segments.push(field.as_str());
                at = base;
            }
            Expression::Variable(v) if v == var => break,
            _ => return None,
        }
    }
    if segments.len() > 1 && segments.iter().any(|s| s.contains('.')) {
        return None;
    }
    segments.reverse();
    Some(segments.join("."))
}

fn sort_plan(query: &Query) -> Option<SortPlan<'_>> {
    if !super::guards::query_allows_fast_path(
        query,
        super::guards::QueryAllow::SORT_LIMIT_WITH_LETS,
    ) || query.limit_clause.as_ref()?.count.is_none()
    {
        return None;
    }
    let sort = query.sort_clause.as_ref()?;
    let (BodyClause::For(for_clause), rest) = query.body_clauses.split_first()? else {
        return None;
    };
    if !super::guards::is_plain_collection_loop(for_clause, super::guards::ForLoopAllow::PLAIN) {
        return None;
    }
    // The ordered index walker restores ascending document key order
    // inside equal runs, even on a descending scan.
    let (sort_expr, ascending) = match sort.fields.as_slice() {
        [field] => field,
        [field, (tie, true)] if sort_path(tie, &for_clause.variable).as_deref() == Some("_key") => {
            field
        }
        _ => return None,
    };
    let sort_field = sort_path(sort_expr, &for_clause.variable)?;

    // FILTERs straight after the FOR, then LETs only: a LET evaluated per row
    // can then wait until after LIMIT, as in the plain SORT + LIMIT path.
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
    Some(SortPlan {
        for_clause,
        filters,
        lets,
        sort_field,
        ascending: *ascending,
    })
}

/// For each of `lets`, bound in order on every row: when it is
/// `v = DOCUMENT(id)` with one argument, and the LETs after it and the RETURN
/// read `v` only as `v.field` (`projection::collect`), the function's name,
/// its argument and the fields read, sorted. `None` for any other LET, for
/// one rebound by a later LET, and for an argument that calls anything but a
/// pure function (it is evaluated before DOCUMENT is chosen, and must be
/// safe to hand on).
pub(super) fn document_projections<'q>(
    lets: &[&'q LetClause],
    ret: Option<&'q ReturnClause>,
) -> Vec<Option<(String, &'q Expression, Vec<String>)>> {
    lets.iter()
        .enumerate()
        .map(|(i, l)| {
            let Expression::FunctionCall { name, args } = &l.expression else {
                return None;
            };
            let upper = name.to_ascii_uppercase();
            let [arg] = args.as_slice() else {
                return None;
            };
            if upper != "DOCUMENT" || !pure(arg) {
                return None;
            }
            let var = l.variable.as_str();
            let mut fields = Vec::new();
            for later in &lets[i + 1..] {
                if later.variable == var {
                    return None;
                }
                super::super::projection::collect(&later.expression, var, &mut fields)?;
            }
            super::super::projection::collect(&ret?.expression, var, &mut fields)?;
            fields.sort_unstable();
            fields.dedup();
            Some((upper, arg, fields))
        })
        .collect()
}

/// Whether evaluating `expr` can only compute a value: literals, bind
/// variables, variables and their fields, operators, and calls to the
/// functions constant folding treats as pure.
fn pure(expr: &Expression) -> bool {
    !crate::sdbql::ast::expression_any(expr, &mut |e| match e {
        Expression::FunctionCall { name, args } => {
            !super::super::const_fold::is_pure_function(name, args.len())
        }
        Expression::Subquery(_)
        | Expression::Lambda { .. }
        | Expression::WindowFunctionCall { .. }
        | Expression::ArrayInline { .. } => true,
        _ => false,
    })
}

/// An index-ordered read as it ran, for EXPLAIN.
pub(in crate::sdbql::executor) struct SortedRead {
    /// The index walked, and its type.
    pub index: String,
    pub index_type: String,
    /// The rows kept, in SORT order: the LIMIT's offset and count at most.
    pub docs: Vec<Document>,
    /// The documents read from the index's range.
    pub read: usize,
    /// For each FILTER after the FOR, in order: the rows it was evaluated on
    /// and the rows that passed it.
    pub filter_counts: Vec<(usize, usize)>,
    /// The index entries in the range walked — what the walk could read at
    /// most — counted up to one past the row ceiling.
    pub entries: usize,
}

/// What [`QueryExecutor::sorted_read_target`] finds: the query's parts, the
/// collection, the read planned and the LIMIT.
pub(super) struct SortedTarget<'q> {
    pub(super) plan: SortPlan<'q>,
    pub(super) collection: Collection,
    pub(super) read: SortedReadPlan,
    pub(super) offset: usize,
    pub(super) count: usize,
}

impl QueryExecutor<'_> {
    /// The query's result, or `Ok(None)` when it has to be run the ordinary
    /// way.
    pub(super) fn try_index_sort_limit(
        &self,
        query: &Query,
        bindings: &Context,
    ) -> DbResult<Option<QueryExecutionResult>> {
        let Some(target) = self.sorted_read_target(query, bindings) else {
            return Ok(None);
        };
        let offset = target.offset;
        // The query reads only some fields of each row: decode just those.
        if let Some((_, fields)) = super::super::projection::scan_projection(query) {
            let cap = self.max_intermediate_rows();
            if let Some(rows) = self.walk_sorted_projected(&target, bindings, &fields, cap)? {
                return Ok(Some(QueryExecutionResult {
                    results: self.sorted_rows_out(query, &target, rows)?,
                    mutations: MutationStats::new(),
                }));
            }
        }
        let Some((plan, docs, _)) = self.walk_sorted(target, bindings)? else {
            return Ok(None);
        };
        let var = &plan.for_clause.variable;
        let mut results = Vec::with_capacity(docs.len().saturating_sub(offset));
        for doc in docs.iter().skip(offset) {
            let mut ctx = bindings.clone();
            ctx.insert(var.clone(), doc.to_value());
            for let_clause in plan.lets.iter().copied().chain(&query.post_limit_lets) {
                self.bind_let(let_clause, &mut ctx)?;
            }
            if let Some(ref ret) = query.return_clause {
                results.push(self.evaluate_expr_with_context(&ret.expression, &ctx)?);
            }
        }
        Ok(Some(QueryExecutionResult {
            results,
            mutations: MutationStats::new(),
        }))
    }

    /// The index-ordered read of `query` as [`Self::try_index_sort_limit`]
    /// makes it, with what it read, what each FILTER kept and the entries of
    /// the range it walked; `Ok(None)` when the query takes the ordinary
    /// path.
    pub(in crate::sdbql::executor) fn index_sorted_read(
        &self,
        query: &Query,
        bindings: &Context,
    ) -> DbResult<Option<SortedRead>> {
        let Some(target) = self.sorted_read_target(query, bindings) else {
            return Ok(None);
        };
        let cap = self.max_intermediate_rows().saturating_add(1);
        let entries = target.read.entries(&target.collection, cap);
        let index = target.read.index.name.clone();
        let index_type = format!("{:?}", target.read.index.index_type);
        Ok(self
            .walk_sorted(target, bindings)?
            .map(|(_, docs, (read, filter_counts))| SortedRead {
                index,
                index_type,
                docs,
                read,
                filter_counts,
                entries,
            }))
    }

    /// For a plan-only EXPLAIN: the index [`Self::index_sorted_read`] would
    /// walk and the entries in its range, decided without reading a
    /// document. The run can still fall back (a sort value that is an array
    /// or object, more entries than the row ceiling).
    pub(in crate::sdbql::executor) fn planned_sorted_read(
        &self,
        query: &Query,
        bindings: &Context,
    ) -> Option<(String, usize)> {
        let target = self.sorted_read_target(query, bindings)?;
        let cap = self.max_intermediate_rows().saturating_add(1);
        let entries = target.read.entries(&target.collection, cap);
        Some((target.read.index.name, entries))
    }

    /// Everything that decides whether `query` is read in index order — its
    /// shape, the collection's guards, the LIMIT and the index — with no
    /// document read (the planner may count index entries).
    pub(super) fn sorted_read_target<'q>(
        &self,
        query: &'q Query,
        bindings: &Context,
    ) -> Option<SortedTarget<'q>> {
        let plan = sort_plan(query)?;
        let name = &plan.for_clause.collection;
        // A LET-bound array of that name is iterated, not the collection.
        if !self.collection_allows_fast_path(name, Some(bindings)) {
            return None;
        }
        let db_name = self.database.as_ref()?;
        let database = self.storage.get_database(db_name).ok()?;
        if self.is_columnar(&database, name) {
            return None;
        }
        // Also the protected-collection guard: an error here is reported by
        // the ordinary path. A name that is a collection is not a search
        // view (a view is looked up only when no collection has the name),
        // so the collection found is the whole check: it used to be opened
        // twice on every request, once to find it was no view.
        let collection = self.get_collection(name).ok()?;
        if collection
            .get_shard_config()
            .is_some_and(|c| c.num_shards > 0)
        {
            return None;
        }

        let (offset, Some(count)) = self
            .eval_limit(query.limit_clause.as_ref()?, bindings)
            .ok()?
        else {
            return None;
        };
        let want = offset.checked_add(count)?;
        if want > self.max_intermediate_rows() {
            return None;
        }

        let filter = conjunction(&plan.filters)?;
        let read = self.plan_sorted_read(
            &collection,
            &filter,
            &plan.for_clause.variable,
            bindings,
            &plan.sort_field,
        )?;
        Some(SortedTarget {
            plan,
            collection,
            read,
            offset,
            count,
        })
    }

    /// [`Self::try_index_sort_limit`]'s rows, but only when its LIMIT keeps
    /// at most `max_rows` rows, the query reads only some fields of each
    /// (`projection::scan_projection`) and the walk reads at most four times
    /// `max_rows` documents: a few point reads, which the driver answers
    /// where a single-document get is answered. `Ok(None)` for anything
    /// else, with nothing left half done: the query is then run as usual.
    /// The caller checks the per-row LETs and the RETURN are cheap.
    pub fn execute_small_sorted(
        &self,
        query: &Query,
        max_rows: usize,
    ) -> DbResult<Option<Vec<serde_json::Value>>> {
        let _reads = crate::storage::collection::index_drops::IndexReads::begin();
        if !query.let_clauses.is_empty() {
            return Ok(None);
        }
        self.reset_query_caches();
        crate::sdbql::executor::builtins::crypto::reset_query_budget();
        let bound = self.bound_plan_copy(query)?;
        let query = bound.as_ref().unwrap_or(query);
        let bindings = Context::default();
        let Some(target) = self.sorted_read_target(query, &bindings) else {
            return Ok(None);
        };
        if target.offset + target.count > max_rows {
            return Ok(None);
        }
        let Some((_, fields)) = super::super::projection::scan_projection(query) else {
            return Ok(None);
        };
        // The newest row of a series, when column blocks hold it.
        if let Some(rows) = self.newest_from_blocks(&target, &bindings, &fields) {
            return self.sorted_rows_out(query, &target, rows).map(Some);
        }
        let max_scan = max_rows.saturating_mul(4);
        let Some(rows) = self.walk_sorted_projected(&target, &bindings, &fields, max_scan)? else {
            return Ok(None);
        };
        self.sorted_rows_out(query, &target, rows).map(Some)
    }

    /// The RETURN of each row a sorted walk kept past the LIMIT's offset,
    /// its LETs bound first. A `LET v = DOCUMENT(id)` the rest of the row
    /// reads only as `v.field` fetches those fields alone
    /// ([`document_projections`]).
    fn sorted_rows_out(
        &self,
        query: &Query,
        target: &SortedTarget<'_>,
        rows: Vec<Context>,
    ) -> DbResult<Vec<serde_json::Value>> {
        self.limited_rows_out(query, &target.plan.lets, target.offset, rows)
    }

    /// The RETURN of each of `rows` past `offset`, `body_lets` (the LETs
    /// between the FILTERs and the SORT) and the post-LIMIT LETs bound
    /// first: the end of a pipeline whose SORT and LIMIT were applied by
    /// the read. A `LET v = DOCUMENT(id)` the rest of the row reads only as
    /// `v.field` fetches those fields alone ([`document_projections`]).
    pub(super) fn limited_rows_out(
        &self,
        query: &Query,
        body_lets: &[&LetClause],
        offset: usize,
        rows: Vec<Context>,
    ) -> DbResult<Vec<serde_json::Value>> {
        let lets: Vec<&LetClause> = body_lets
            .iter()
            .copied()
            .chain(&query.post_limit_lets)
            .collect();
        let projections = document_projections(&lets, query.return_clause.as_ref());
        // Collections DOCUMENT read, resolved once for all the rows.
        let mut handles: Vec<(String, Collection)> = Vec::new();
        let mut rows: Vec<Context> = rows.into_iter().skip(offset).collect();
        // One LET at a time over all the rows, so that a projected DOCUMENT
        // reads the rows' documents as one batch instead of one get a row.
        for (let_clause, projection) in lets.iter().zip(&projections) {
            match projection {
                Some((name, arg, fields)) => {
                    let values =
                        self.documents_projected(name, arg, fields, &rows, &mut handles)?;
                    for (ctx, value) in rows.iter_mut().zip(values) {
                        ctx.insert(let_clause.variable.clone(), value);
                    }
                }
                None => {
                    for ctx in rows.iter_mut() {
                        self.bind_let(let_clause, ctx)?;
                    }
                }
            }
        }
        let mut results = Vec::with_capacity(rows.len());
        if let Some(ref ret) = query.return_clause {
            for ctx in &rows {
                results.push(self.evaluate_expr_with_context(&ret.expression, ctx)?);
            }
        }
        Ok(results)
    }

    /// `DOCUMENT(arg)` for each row as the evaluator computes it, the
    /// documents found holding only `fields`. The argument is evaluated
    /// once per row. The ids `collection/key` of this database are read as
    /// one batch per collection. Anything else (an array of ids, a
    /// `db:collection` name, a malformed id) goes to DOCUMENT itself with
    /// that value, and a collection a row policy applies to is read whole,
    /// for the policy, as DOCUMENT reads it.
    fn documents_projected(
        &self,
        name: &str,
        arg: &Expression,
        fields: &[String],
        rows: &[Context],
        handles: &mut Vec<(String, Collection)>,
    ) -> DbResult<Vec<serde_json::Value>> {
        let mut values = vec![serde_json::Value::Null; rows.len()];
        // Per collection handle: the rows to read from it, and their ids.
        let mut batches: Vec<Vec<(usize, serde_json::Value)>> = Vec::new();
        for (row, ctx) in rows.iter().enumerate() {
            let id = self.evaluate_expr_with_context(arg, ctx)?;
            let target = match &id {
                serde_json::Value::String(id) => id
                    .split_once('/')
                    .filter(|(collection, _)| !collection.contains(':')),
                _ => None,
            };
            let Some((collection, key)) = target else {
                values[row] = self.call_function(name, vec![id.clone()], ctx)?;
                continue;
            };
            let at = match handles.iter().position(|(n, _)| n == collection) {
                Some(at) => at,
                None => {
                    // Errors (a protected or missing collection) as DOCUMENT's.
                    handles.push((collection.to_string(), self.get_collection(collection)?));
                    handles.len() - 1
                }
            };
            let coll = &handles[at].1;
            if self.row_policy_gate_for(coll, collection).is_some() {
                values[row] = self
                    .get_visible(coll, collection, key, ctx)
                    .unwrap_or(serde_json::Value::Null);
                continue;
            }
            // A document the transaction wrote reads as staged.
            if self.staged_in_transaction(coll, key).is_some() {
                values[row] = self
                    .get_visible(coll, collection, key, ctx)
                    .unwrap_or(serde_json::Value::Null);
                continue;
            }
            if batches.len() <= at {
                batches.resize_with(at + 1, Vec::new);
            }
            batches[at].push((row, id));
        }
        for (at, batch) in batches.iter().enumerate() {
            if batch.is_empty() {
                continue;
            }
            let keys: Vec<&str> = batch
                .iter()
                .filter_map(|(_, id)| id.as_str()?.split_once('/').map(|(_, key)| key))
                .collect();
            // Absent and unreadable alike are null, as `get_visible` makes
            // them; a batch that fails as a whole is read key by key.
            let coll = &handles[at].1;
            match coll.get_values_projected(&keys, fields) {
                Ok(found) => {
                    for ((row, _), value) in batch.iter().zip(found) {
                        values[*row] = value.unwrap_or(serde_json::Value::Null);
                    }
                }
                Err(_) => {
                    for ((row, _), key) in batch.iter().zip(&keys) {
                        values[*row] = coll
                            .get_value_projected(key, fields)
                            .unwrap_or(serde_json::Value::Null);
                    }
                }
            }
        }
        Ok(values)
    }

    /// [`Self::walk_sorted`] for a query that reads only `fields` of each
    /// row (`projection::scan_projection`): each document decoded to those
    /// fields alone, straight from its stored bytes, and the rows kept as
    /// the context the FILTERs saw. `Ok(None)` when the walk gives up or a
    /// document cannot be read this way; the caller then walks with whole
    /// documents, which decides.
    fn walk_sorted_projected(
        &self,
        target: &SortedTarget<'_>,
        bindings: &Context,
        fields: &[String],
        max_scan: usize,
    ) -> DbResult<Option<Vec<Context>>> {
        let plan = &target.plan;
        let var = &plan.for_clause.variable;
        let (lower, upper) = target.read.bounds();
        let Some((rows, _)) = target.collection.index_sorted_range_by(
            &target.read.index,
            &target.read.eq_values,
            lower,
            upper,
            plan.ascending,
            target.offset + target.count,
            max_scan,
            &mut |bytes| {
                let row = crate::storage::raw_rows::project(bytes, fields)?;
                if matches!(
                    crate::sdbql::executor::helpers::get_field_ref(&row, &plan.sort_field),
                    Some(serde_json::Value::Array(_) | serde_json::Value::Object(_))
                ) {
                    return None;
                }
                let mut ctx = bindings.clone();
                ctx.insert(var.clone(), row);
                for filter in &plan.filters {
                    if !self.filter_row(filter, &ctx) {
                        return Some(None);
                    }
                }
                Some(Some(ctx))
            },
        ) else {
            return Ok(None);
        };
        self.check_budget(rows.len())?;
        Ok(Some(rows))
    }

    /// Walk the planned index range, keeping the first `offset + count` rows
    /// that pass every FILTER: the query's parts, those rows, the documents
    /// read and what each FILTER kept. `Ok(None)` when the walk gives up.
    #[allow(clippy::type_complexity)]
    fn walk_sorted<'q>(
        &self,
        target: SortedTarget<'q>,
        bindings: &Context,
    ) -> DbResult<Option<(SortPlan<'q>, Vec<Document>, (usize, Vec<(usize, usize)>))>> {
        let SortedTarget {
            plan,
            collection,
            read,
            offset,
            count,
        } = target;
        let var = &plan.for_clause.variable;

        // Each candidate is checked against every FILTER, in order, as the
        // scan does (an evaluation error rejects the row there too).
        let mut filter_counts = vec![(0usize, 0usize); plan.filters.len()];
        let mut accept = |doc: &Document| {
            let mut ctx = bindings.clone();
            ctx.insert(var.clone(), doc.to_value());
            for (filter, (checked, kept)) in plan.filters.iter().zip(filter_counts.iter_mut()) {
                *checked += 1;
                if !self.filter_row(filter, &ctx) {
                    return false;
                }
                *kept += 1;
            }
            true
        };
        let (lower, upper) = read.bounds();
        let Some((docs, scanned)) = collection.index_sorted_range(
            &read.index,
            &read.eq_values,
            lower,
            upper,
            plan.ascending,
            offset + count,
            self.max_intermediate_rows(),
            &mut accept,
        ) else {
            return Ok(None);
        };
        self.check_budget(docs.len())?;
        Ok(Some((plan, docs, (scanned, filter_counts))))
    }
}
