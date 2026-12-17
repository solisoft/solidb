//! Adjacent independent scalar aggregates can share the streaming fold.
//! Keep the input language narrow: no calls, outer variable references,
//! arbitrary subqueries or operations whose evaluation order matters.
use super::super::{types::Context, QueryExecutor};
use super::guards::{is_plain_collection_loop, query_allows_fast_path, ForLoopAllow, QueryAllow};
use crate::{error::DbResult, sdbql::ast::*};
use serde_json::Value;

fn simple(e: &Expression, var: &str) -> bool {
    match e {
        Expression::Literal(_) | Expression::BindVariable(_) => true,
        Expression::FieldAccess(base, _) => {
            matches!(&**base,Expression::Variable(name) if name==var)
        }
        Expression::BinaryOp {
            left,
            right,
            op:
                BinaryOperator::Equal
                | BinaryOperator::NotEqual
                | BinaryOperator::LessThan
                | BinaryOperator::LessThanOrEqual
                | BinaryOperator::GreaterThan
                | BinaryOperator::GreaterThanOrEqual
                | BinaryOperator::And
                | BinaryOperator::Or,
        } => simple(left, var) && simple(right, var),
        _ => false,
    }
}

fn candidate(binding: &LetClause) -> Option<&Query> {
    let Expression::Subquery(q) = &binding.expression else {
        return None;
    };
    let [BodyClause::For(source), filters @ .., BodyClause::Collect(c)] = q.body_clauses.as_slice()
    else {
        return None;
    };
    let [agg] = c.aggregates.as_slice() else {
        return None;
    };
    let ret = q.return_clause.as_ref()?;
    if !query_allows_fast_path(q, QueryAllow::BARE)
        || !is_plain_collection_loop(source, ForLoopAllow::PLAIN)
        || binding.variable.starts_with('@')
        || binding.variable == source.collection
        || !filters
            .iter()
            .all(|f| matches!(f,BodyClause::Filter(f) if simple(&f.expression,&source.variable)))
        || c.into_var.is_some()
        || c.method.is_some()
        || c.count_var.is_some()
        || !c.group_vars.is_empty()
        || c.grouping != Grouping::None
        || ret.distinct
        || !matches!(&ret.expression,Expression::Variable(v) if *v==agg.variable)
        || !matches!(
            agg.function.as_str(),
            "SUM" | "COUNT" | "MIN" | "MAX" | "AVG" | "COUNT_IF"
        )
        || !agg.options.is_empty()
        || !agg.order.is_empty()
        || agg.limit.is_some()
        || agg
            .argument
            .as_ref()
            .is_some_and(|e| !simple(e, &source.variable))
    {
        return None;
    }
    Some(q)
}

impl QueryExecutor<'_> {
    pub(in crate::sdbql::executor) fn share_collect(
        &self,
        lets: &[LetClause],
        ctx: &mut Context,
        report: impl FnOnce(usize, &str),
    ) -> DbResult<usize> {
        if lets.len() < 2 || !self.stream_collect || self.tx_writer.is_some() {
            report(
                0,
                "requires adjacent LETs, streaming enabled and no transaction",
            );
            return Ok(0);
        }
        let Some(q) = candidate(&lets[0]) else {
            report(0, "first LET is not a supported scalar aggregate");
            return Ok(0);
        };
        let end = q.body_clauses.len() - 1;
        let mut prefix = &q.body_clauses[..end];
        // Keep at least one common FILTER when the final predicates
        // differ. A single residual predicate can be evaluated inside
        // each aggregate without materializing another set of rows.
        let mut count = 1;
        for l in &lets[1..] {
            let Some(other) = candidate(l) else { break };
            let Some((_, input)) = other.body_clauses.split_last() else {
                break;
            };
            if input.len() != end {
                break;
            }
            if input != prefix {
                if end < 3 || input[..end - 1] != prefix[..end - 1] {
                    break;
                }
                prefix = &prefix[..end - 1];
            }
            count += 1;
        }
        if count < 2 {
            report(
                0,
                "no adjacent aggregate with a compatible source and filters",
            );
            return Ok(0);
        }
        let BodyClause::For(source) = &prefix[0] else {
            unreachable!()
        };
        let rows = std::slice::from_ref(&*ctx);
        if self.row_policy_gate(&source.collection).is_some()
            || (end > 1
                && self
                    .scan_collect_source(source, rows)
                    .is_none_or(|c| !c.get_all_indexes().is_empty()))
        {
            report(0, "row policy, unavailable source or indexed filter");
            return Ok(0);
        }
        let mut clauses = q.body_clauses.clone();
        let residual = prefix.len() != end;
        if residual {
            clauses.remove(end - 1);
        }
        let BodyClause::Collect(merged) = &mut clauses[prefix.len()] else {
            unreachable!()
        };
        merged.aggregates.clear();
        for (i, l) in lets[..count].iter().enumerate() {
            let Expression::Subquery(query) = &l.expression else {
                unreachable!()
            };
            let BodyClause::Collect(c) = &query.body_clauses[end] else {
                unreachable!()
            };
            let mut a = c.aggregates[0].clone();
            if residual {
                let BodyClause::Filter(f) = &query.body_clauses[end - 1] else {
                    unreachable!()
                };
                // Missing parameters must fail in the same order as in
                // separate queries, even if a filter would drop every row.
                if query_any_expression(
                    query,
                    &mut |e| matches!(e,Expression::BindVariable(k) if !self.bind_vars.contains_key(k)),
                ) {
                    report(0, "missing bind variable");
                    return Ok(0);
                }
                a.argument = Some(match (a.function.as_str(), a.argument.take()) {
                    ("COUNT", None) => {
                        a.function = "COUNT_IF".into();
                        f.expression.clone()
                    }
                    ("SUM" | "COUNT" | "AVG", Some(arg @ Expression::FieldAccess(..))) => {
                        Expression::Ternary {
                            condition: Box::new(f.expression.clone()),
                            true_expr: Box::new(arg),
                            false_expr: Box::new(Expression::Literal(Value::Null)),
                        }
                    }
                    _ => {
                        report(0, "aggregate cannot absorb its final filter");
                        return Ok(0);
                    }
                });
            }
            a.variable = format!("\0aggregate{i}");
            merged.aggregates.push(a);
        }
        let Some(mut run) = self.try_scan_collect(&clauses, 0, rows)? else {
            report(0, "streaming fold unavailable");
            return Ok(0);
        };
        self.hold_subquery_rows(run.rows.len() * count)?;
        let BodyClause::Collect(merged) = &clauses[prefix.len()] else {
            unreachable!()
        };
        for (l, a) in lets.iter().zip(&merged.aggregates) {
            let values = run
                .rows
                .iter_mut()
                .map(|r| r.remove(&a.variable).unwrap_or(Value::Null))
                .collect();
            ctx.insert(l.variable.clone(), Value::Array(values));
        }
        report(run.scanned, &source.collection);
        Ok(count)
    }
}
