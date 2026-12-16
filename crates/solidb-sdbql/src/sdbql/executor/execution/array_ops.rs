//! Array comparison operators and inline array expressions (AQL syntax).
//!
//! - `arr ANY == x`, `arr ALL IN list`, `arr NONE > 3`, `arr AT LEAST (2) == 1`
//!   ([`Expression::ArrayComparison`])
//! - `arr[* FILTER cond LIMIT off, n RETURN proj].path` and `arr[**]`
//!   ([`Expression::ArrayInline`])
//!
//! The expression evaluator dispatches both variants here.

use super::super::membership::{linear_contains, Probes, MIN_HASH_LEN};
use serde_json::Value;
use std::borrow::Cow;
use std::sync::Arc;

use super::super::types::Context;
use super::super::{evaluate_binary_op, get_field_value, to_bool, QueryExecutor};
use crate::error::{DbError, DbResult};
use crate::sdbql::ast::{ArrayQuantifier, BinaryOperator, Expression};

/// Name the element is bound to inside an inline array expression.
const CURRENT: &str = "CURRENT";

/// Shared by the expression evaluator and the stored-array reader. An
/// iterator can stop before decoding the next element once the result is known.
#[derive(Debug, Clone, Copy)]
pub(super) enum Quantifier {
    Any,
    All,
    None,
    AtLeast(f64),
}

impl Quantifier {
    /// Whether this test reduces to the presence (true) or absence
    /// (false) of any overlap. Higher thresholds count left duplicates.
    pub(super) fn overlap_test(self, negated: bool) -> Option<bool> {
        match (self, negated) {
            (Self::Any, false) => Some(true),
            (Self::AtLeast(n), false) if n > 0.0 && n <= 1.0 => Some(true),
            (Self::None, false) | (Self::All, true) => Some(false),
            _ => None,
        }
    }

    pub(super) fn test<E>(self, results: impl Iterator<Item = Result<bool, E>>) -> Result<bool, E> {
        if matches!(self, Self::AtLeast(n) if n <= 0.0) {
            return Ok(true);
        }
        let mut hits = 0usize;
        for result in results {
            match (self, result?) {
                (Self::Any, true) => return Ok(true),
                (Self::None, true) | (Self::All, false) => return Ok(false),
                (Self::AtLeast(n), true) => {
                    hits += 1;
                    if hits as f64 >= n {
                        return Ok(true);
                    }
                }
                _ => {}
            }
        }
        Ok(matches!(self, Self::All | Self::None))
    }
}

impl<'a> QueryExecutor<'a> {
    /// Evaluate `left QUANTIFIER op right` with AQL semantics: a non-array
    /// `left` is `false`, and so is a non-array `right` for `IN` / `NOT IN`.
    pub(in crate::sdbql::executor) fn evaluate_array_comparison(
        &self,
        quantifier: &ArrayQuantifier,
        left: &Expression,
        op: &BinaryOperator,
        right: &Arc<Expression>,
        ctx: &Context,
    ) -> DbResult<Value> {
        let value = |expr| match self.resolve_ref(expr, ctx) {
            Some(v) => Ok(Cow::Borrowed(v)),
            None => self.evaluate_expr_with_context(expr, ctx).map(Cow::Owned),
        };
        let left_val = value(left)?;
        let right_val = value(right.as_ref())?;
        let Value::Array(items) = left_val.as_ref() else {
            return Ok(Value::Bool(false));
        };
        let membership = match op {
            BinaryOperator::In | BinaryOperator::NotIn => {
                let Value::Array(rhs) = right_val.as_ref() else {
                    return Ok(Value::Bool(false));
                };
                Some((rhs, matches!(op, BinaryOperator::NotIn)))
            }
            _ => None,
        };
        let quantifier = match quantifier {
            ArrayQuantifier::Any => Quantifier::Any,
            ArrayQuantifier::All => Quantifier::All,
            ArrayQuantifier::None => Quantifier::None,
            ArrayQuantifier::AtLeast(expr) => match self.evaluate_expr_with_context(expr, ctx)? {
                Value::Number(n) => Quantifier::AtLeast(n.as_f64().unwrap_or(0.0)),
                other => {
                    return Err(DbError::ExecutionError(format!(
                        "AT LEAST expects a number, got {}",
                        other
                    )))
                }
            },
        };
        let Some((rhs, negated)) = membership else {
            return quantifier
                .test(
                    items
                        .iter()
                        .map(|item| evaluate_binary_op(item, op, &right_val).map(|v| to_bool(&v))),
                )
                .map(Value::Bool);
        };

        // A short row list can probe the same large left parameter
        // across rows. Do not retain a computed temporary.
        if items.len() >= MIN_HASH_LEN && items.len() > rhs.len() {
            if let (Some(expected), Cow::Borrowed(value)) =
                (quantifier.overlap_test(negated), &left_val)
            {
                if rhs.is_empty() {
                    return Ok(Value::Bool(!expected));
                }
                if let Some(set) = self.shared_probes(left, ctx, value) {
                    let found = rhs.iter().any(|v| set.contains(items, v));
                    return Ok(Value::Bool(found == expected));
                }
            }
        }

        let shared = match &right_val {
            Cow::Borrowed(v) if rhs.len() >= MIN_HASH_LEN && !items.is_empty() => {
                self.quantified_probes(right, ctx, v)
            }
            _ => None,
        };
        let local = Probes::default();
        let probes = shared.as_deref().or_else(|| {
            (items.len() >= MIN_HASH_LEN && rhs.len() >= MIN_HASH_LEN).then_some(&local)
        });
        if let Some(set) = probes {
            match (quantifier, negated) {
                (Quantifier::All, false) | (Quantifier::None, true) => {
                    return Ok(Value::Bool(set.contains_all(rhs, items)))
                }
                (Quantifier::Any, true) => return Ok(Value::Bool(!set.contains_all(rhs, items))),
                _ => {}
            }
        }
        quantifier
            .test(items.iter().map(|item| {
                let found = match probes {
                    Some(set) => set.contains(rhs, item),
                    None => linear_contains(rhs, item),
                };
                Ok(found != negated)
            }))
            .map(Value::Bool)
    }

    /// Evaluate an inline array expression:
    /// `base[*…* FILTER f LIMIT off, n RETURN proj].field_path`.
    ///
    /// A non-array `base` yields `[]`. With `depth > 1` the operand is
    /// flattened `depth - 1` levels first. FILTER, then LIMIT (applied to the
    /// elements that passed the filter), then RETURN, then the trailing
    /// attribute path; `CURRENT` is the element throughout.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::sdbql::executor) fn evaluate_array_inline(
        &self,
        base: &Expression,
        depth: usize,
        filter: Option<&Expression>,
        limit: Option<(&Expression, &Expression)>,
        projection: Option<&Expression>,
        field_path: Option<&str>,
        ctx: &Context,
    ) -> DbResult<Value> {
        let Value::Array(items) = self.evaluate_expr_with_context(base, ctx)? else {
            return Ok(Value::Array(Vec::new()));
        };

        let items = if depth > 1 {
            let mut flat = Vec::with_capacity(items.len());
            flatten_into(items, depth - 1, &mut flat);
            flat
        } else {
            items
        };

        // LIMIT bounds are evaluated once, in the enclosing scope.
        let (offset, count) = match limit {
            Some((offset_expr, count_expr)) => (
                limit_bound(self.evaluate_expr_with_context(offset_expr, ctx)?, "offset")?,
                Some(limit_bound(
                    self.evaluate_expr_with_context(count_expr, ctx)?,
                    "count",
                )?),
            ),
            None => (0, None),
        };

        // One copy of the scope for the whole loop; CURRENT is overwritten
        // per element rather than cloning the context for every item.
        let needs_scope = filter.is_some() || projection.is_some();
        let mut scope = if needs_scope { Some(ctx.clone()) } else { None };

        let mut out = Vec::new();
        let mut passed = 0usize;
        for item in items {
            if count.is_some_and(|c| out.len() >= c) {
                break;
            }

            let value = if let Some(scope) = scope.as_mut() {
                scope.insert(CURRENT.to_string(), item);
                if let Some(f) = filter {
                    if !to_bool(&self.evaluate_expr_with_context(f, scope)?) {
                        continue;
                    }
                }
                passed += 1;
                if passed <= offset {
                    continue;
                }
                match projection {
                    Some(p) => self.evaluate_expr_with_context(p, scope)?,
                    None => scope.remove(CURRENT).unwrap_or(Value::Null),
                }
            } else {
                passed += 1;
                if passed <= offset {
                    continue;
                }
                item
            };

            out.push(match field_path {
                Some(path) => get_field_value(&value, path),
                None => value,
            });
        }

        Ok(Value::Array(out))
    }
}

/// Splice nested arrays into `out`, `levels` levels deep.
fn flatten_into(items: Vec<Value>, levels: usize, out: &mut Vec<Value>) {
    for item in items {
        match item {
            Value::Array(inner) if levels > 0 => flatten_into(inner, levels - 1, out),
            other => out.push(other),
        }
    }
}

/// A LIMIT bound inside an inline expression: a non-negative integer.
fn limit_bound(value: Value, what: &str) -> DbResult<usize> {
    match value.as_f64() {
        Some(n) if n >= 0.0 && n.is_finite() => Ok(n as usize),
        _ => Err(DbError::ExecutionError(format!(
            "Inline LIMIT {} must be a non-negative number, got {}",
            what, value
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn short_rows_share_one_lazy_index_and_rebinding_invalidates_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::storage::StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        let list = json!((0..100).collect::<Vec<_>>());
        let exec = QueryExecutor::with_bind_vars(
            &db,
            [
                ("allowed".into(), list.clone()),
                ("policy".into(), json!({"allowed":list})),
            ]
            .into(),
        );
        let mut ctx = Context::default();
        ctx.insert("ids".into(), list.clone());
        let left = Expression::Literal(json!([99]));
        let bind = Arc::new(Expression::BindVariable("allowed".into()));
        let path = Arc::new(Expression::FieldAccess(
            Box::new(Expression::BindVariable("policy".into())),
            "allowed".into(),
        ));
        let var = Arc::new(Expression::Variable("ids".into()));
        let literal = Arc::new(Expression::Literal(list));
        let check = |rhs: &Arc<Expression>, context: &Context| {
            exec.evaluate_array_comparison(
                &ArrayQuantifier::Any,
                &left,
                &BinaryOperator::In,
                rhs,
                context,
            )
            .unwrap()
        };
        for rhs in [&bind, &path, &var, &literal] {
            for _ in 0..4 {
                assert_eq!(check(rhs, &ctx), true);
            }
            let probes = exec
                .quantified_probes(rhs, &ctx, exec.resolve_ref(rhs, &ctx).unwrap())
                .unwrap();
            assert!(probes.positions.get().is_none());
            for _ in 0..10 {
                assert_eq!(check(rhs, &ctx.clone()), true);
            }
            assert!(probes.positions.get().is_some());
            let cached = exec
                .quantified_probes(rhs, &ctx, exec.resolve_ref(rhs, &ctx).unwrap())
                .unwrap();
            assert!(Arc::ptr_eq(&probes, &cached));
        }
        ctx.get_mut("ids").unwrap()[99] = json!(1000);
        assert_eq!(check(&var, &ctx), false);
        assert_eq!(check(&bind, &ctx), true);
        exec.reset_query_caches();
        assert!(exec.caches.membership.lock().is_empty());
    }

    #[test]
    fn flatten_levels() {
        let mut out = Vec::new();
        flatten_into(vec![json!([1, [2]]), json!(3), json!([[4]])], 1, &mut out);
        assert_eq!(out, vec![json!(1), json!([2]), json!(3), json!([4])]);
    }

    #[test]
    fn limit_bound_rejects_negative() {
        assert!(limit_bound(json!(-1), "count").is_err());
        assert_eq!(limit_bound(json!(2), "count").unwrap(), 2);
    }
}
