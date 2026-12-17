use super::super::{compare_values, get_field_ref, types::Context, QueryExecutor};
use super::guards::{is_plain_collection_loop, ForLoopAllow};
use crate::{error::DbResult, sdbql::ast::*};

use super::super::{datum::Datum, distribution::Distribution};
use serde_json::Value;

pub(super) struct Facets<'q> {
    limit: &'q LimitClause,
    counts: Vec<Distribution>,
    buckets: usize,
}
impl<'q> Facets<'q> {
    pub(super) fn new(q: &'q Query) -> Option<Self> {
        let limit = q
            .limit_clause
            .as_ref()
            .filter(|l| l.paginate && !l.facets.is_empty())?;
        let counts = limit
            .facets
            .iter()
            .map(|_| Distribution::Facet(Default::default()))
            .collect();
        Some(Self {
            limit,
            counts,
            buckets: 0,
        })
    }
    pub(super) fn accept(&mut self, ex: &QueryExecutor<'_>, ctx: &Context) -> DbResult<bool> {
        for ((_, expr), counts) in self.limit.facets.iter().zip(&mut self.counts) {
            let v = super::collect::eval_cow(ex, expr, ctx)?;
            self.buckets += counts.push(Datum::of(v), ex.max_intermediate_rows())?;
        }
        ex.check_budget(self.buckets)?;
        Ok(self
            .limit
            .page_filter
            .as_deref()
            .is_none_or(|e| ex.filter_row(e, ctx)))
    }
    pub(super) fn finish(self) -> Value {
        Value::Object(
            self.limit
                .facets
                .iter()
                .zip(self.counts)
                .map(|((name, _), d)| (name.clone(), d.finish()))
                .collect(),
        )
    }
}

fn field<'a>(expr: &'a Expression, var: &str) -> Option<&'a str> {
    match expr {
        Expression::FieldAccess(base, name) if matches!(base.as_ref(),Expression::Variable(v) if v==var) => {
            Some(name)
        }
        _ => None,
    }
}

fn read<'a>(doc: &'a Value, name: &str) -> &'a Value {
    get_field_ref(doc, name).unwrap_or(&Value::Null)
}

/// Compare borrowed fields. The scan ordinal breaks ties across block
/// boundaries, including ties on missing fields.
fn trim_page(rows: &mut Vec<(usize, Value)>, sort: &[(&str, bool)], k: usize) {
    let cmp = |a: &(usize, Value), b: &(usize, Value)| {
        for &(name, asc) in sort {
            let order = compare_values(read(&a.1, name), read(&b.1, name));
            if !order.is_eq() {
                return if asc { order } else { order.reverse() };
            }
        }
        a.0.cmp(&b.0)
    };
    rows.select_nth_unstable_by(k - 1, cmp);
    rows.truncate(k);
    rows.sort_unstable_by(cmp);
}

impl QueryExecutor<'_> {
    /// One local scan counts all matches. For simple sort fields the stable
    /// top-k selection can discard a suffix after each block: no later row
    /// can move a discarded candidate back into the first k positions.
    pub(super) fn stream_page<'q>(
        &self,
        q: &'q Query,
        outer: &Context,
        start: usize,
        size: usize,
        facets: &mut Option<Facets<'q>>,
    ) -> DbResult<Option<(Vec<Context>, usize)>> {
        let [BodyClause::For(source), stages @ ..] = q.body_clauses.as_slice() else {
            return Ok(None);
        };
        let simple_field = |(expr, _): &(Expression, bool)| field(expr, &source.variable).is_some();
        if !is_plain_collection_loop(source, ForLoopAllow::PLAIN)
            || !stages.iter().all(|s| matches!(s, BodyClause::Filter(_)))
            || q.sort_clause
                .as_ref()
                .is_some_and(|sort| !sort.fields.iter().all(simple_field))
        {
            return Ok(None);
        }
        let Some(collection) = self.scan_collect_source(source, std::slice::from_ref(outer)) else {
            return Ok(None);
        };
        let gate = self.row_policy_gate(&source.collection);
        let mut passes = vec![(0, 0); stages.len()];
        let mut rows = Vec::new();
        let mut total = 0usize;
        let mut visited = 0usize;
        let k = start.saturating_add(size);
        let trim = k
            .saturating_mul(2)
            .max(256)
            .min(self.max_intermediate_rows());
        // The visibility gate and both filter stages always run before
        // their respective outputs. When all are absent, sort and count
        // directly on projected documents, binding only surviving rows.
        if gate.is_none()
            && stages.is_empty()
            && !source.variable.starts_with('@')
            && (q.sort_clause.is_some() || facets.is_some())
        {
            let mut plain;
            let f = match facets {
                Some(f) => f,
                None => {
                    plain = Facets {
                        limit: q.limit_clause.as_ref().expect("pagination"),
                        counts: Vec::new(),
                        buckets: 0,
                    };
                    &mut plain
                }
            };
            if f.limit.page_filter.is_none() {
                let names = f
                    .limit
                    .facets
                    .iter()
                    .map(|(_, e)| field(e, &source.variable))
                    .collect::<Option<Vec<_>>>();
                if let Some(names) = names {
                    let sort: Vec<_> = q
                        .sort_clause
                        .iter()
                        .flat_map(|s| &s.fields)
                        .map(|(e, asc)| {
                            (
                                field(e, &source.variable).expect("checked simple field"),
                                *asc,
                            )
                        })
                        .collect();
                    let mut kept = Vec::new();
                    let fields = self.scan_projection_for(source);
                    collection.for_each_value(fields.as_deref(), |doc| {
                        for (name, counts) in names.iter().zip(&mut f.counts) {
                            let v = Datum::of(std::borrow::Cow::Borrowed(read(&doc, name)));
                            f.buckets += counts.push(v, self.max_intermediate_rows())?;
                        }
                        total += 1;
                        if !sort.is_empty() || (total > start && total <= k) {
                            kept.push((total, doc));
                            if kept.len() >= trim && kept.len() > k {
                                trim_page(&mut kept, &sort, k);
                            }
                        }
                        if total.is_multiple_of(1024)
                            || f.buckets > self.max_intermediate_rows()
                            || kept.len() > self.max_intermediate_rows()
                        {
                            self.check_budget(f.buckets.max(kept.len()))?;
                        }
                        Ok(())
                    })?;
                    if kept.len() > k {
                        trim_page(&mut kept, &sort, k);
                    }
                    for (_, doc) in kept {
                        let mut ctx = outer.clone();
                        ctx.insert(source.variable.clone(), doc);
                        rows.push(ctx);
                    }
                    return Ok(Some((rows, total)));
                }
            }
        }
        let mut visit = |doc| {
            visited += 1;
            if visited.is_multiple_of(1024) {
                self.check_budget(rows.len())?;
            }
            if gate
                .as_ref()
                .is_some_and(|g| !self.row_policy_allows(g, &doc, outer))
            {
                return Ok(());
            }
            if facets.is_none()
                && stages.is_empty()
                && q.sort_clause.is_none()
                && (total < start || total >= k)
            {
                total += 1;
                return Ok(());
            }
            let mut ctx = outer.clone();
            ctx.insert(source.variable.clone(), doc);
            if !self.run_stages(stages, &mut ctx, &mut passes)? {
                return Ok(());
            }
            if let Some(f) = facets.as_mut() {
                if !f.accept(self, &ctx)? {
                    return Ok(());
                }
            }
            total += 1;
            if let Some(sort) = &q.sort_clause {
                rows.push(ctx);
                if rows.len() >= trim && rows.len() > k {
                    rows = self.sort_rows_top_k(std::mem::take(&mut rows), &sort.fields, k)?;
                }
            } else if total > start && total <= k {
                rows.push(ctx);
            }
            if rows.len() > self.max_intermediate_rows() {
                self.check_budget(rows.len())?
            }
            Ok(())
        };
        let indexed = match stages.first() {
            Some(BodyClause::Filter(f)) if gate.is_none() => self.lookup_index_for_filter_limited(
                &collection,
                &f.expression,
                &source.variable,
                outer,
                None,
            ),
            _ => None,
        };
        if let Some((docs, _, _)) = indexed {
            self.check_budget(docs.len())?;
            for doc in docs {
                visit(doc.into_value())?;
            }
        } else {
            let fields = if gate.is_none() {
                self.scan_projection_for(source)
            } else {
                None
            };
            collection.for_each_value(fields.as_deref(), visit)?;
        }
        Ok(Some((rows, total)))
    }
}
