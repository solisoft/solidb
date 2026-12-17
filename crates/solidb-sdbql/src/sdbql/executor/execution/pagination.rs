use super::super::{types::Context, QueryExecutor};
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

impl QueryExecutor<'_> {
    /// One local scan counts all matches. For simple sort fields the stable
    /// top-k selection can discard a suffix after each block: no later row
    /// can move a discarded candidate back into the first k positions.
    pub(super) fn stream_page(
        &self,
        q: &Query,
        outer: &Context,
        start: usize,
        size: usize,
        facets: &mut Option<Facets>,
    ) -> DbResult<Option<(Vec<Context>, usize)>> {
        let [BodyClause::For(source), stages @ ..] = q.body_clauses.as_slice() else {
            return Ok(None);
        };
        let simple_field = |(expr, _): &(Expression, bool)| matches!(expr, Expression::FieldAccess(base,_) if matches!(&**base, Expression::Variable(v) if *v == source.variable));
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
