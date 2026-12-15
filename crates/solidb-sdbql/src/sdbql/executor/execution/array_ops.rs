//! Array comparison operators and inline array expressions (AQL syntax).
//!
//! - `arr ANY == x`, `arr ALL IN list`, `arr NONE > 3`, `arr AT LEAST (2) == 1`
//!   ([`Expression::ArrayComparison`])
//! - `arr[* FILTER cond LIMIT off, n RETURN proj].path` and `arr[**]`
//!   ([`Expression::ArrayInline`])
//!
//! The expression evaluator dispatches both variants here.

use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use super::super::types::Context;
use super::super::{
    evaluate_binary_op, get_field_value, hash_value, to_bool, values_equal, QueryExecutor,
};
use crate::error::{DbError, DbResult};
use crate::sdbql::ast::{ArrayQuantifier, BinaryOperator, Expression};

/// Name the element is bound to inside an inline array expression.
const CURRENT: &str = "CURRENT";

// Keep every position. Above 2^53 a float can equal two distinct
// integers, so deduplicating candidates can lose a match.
struct Positions {
    heads: HashMap<u64, usize>,
    links: Vec<usize>,
}

impl Positions {
    fn build(rhs: &[Value]) -> Self {
        let mut heads = HashMap::with_capacity(rhs.len());
        let links = rhs
            .iter()
            .enumerate()
            .map(|(i, v)| heads.insert(hash_value(v), i).unwrap_or(usize::MAX))
            .collect();
        Self { heads, links }
    }

    fn contains(&self, rhs: &[Value], item: &Value) -> bool {
        let mut pos = self
            .heads
            .get(&hash_value(item))
            .copied()
            .unwrap_or(usize::MAX);
        while let Some(candidate) = rhs.get(pos) {
            if values_equal(item, candidate) {
                return true;
            }
            pos = self.links[pos];
        }
        false
    }
}

#[derive(Default)]
struct Probes {
    linear: AtomicUsize,
    positions: OnceLock<Positions>,
}

impl Probes {
    fn contains(&self, rhs: &[Value], item: &Value) -> bool {
        // Count across rows, so even one probe per document amortizes the
        // build. An isolated early exit needs no index.
        if self.positions.get().is_none() && self.linear.fetch_add(1, Ordering::Relaxed) < 4 {
            return rhs.iter().any(|v| values_equal(item, v));
        }
        self.positions
            .get_or_init(|| Positions::build(rhs))
            .contains(rhs, item)
    }
}

#[derive(Default)]
pub(in crate::sdbql::executor) struct QuantifiedCache {
    binds: HashMap<String, Arc<Probes>>,
    variables: HashMap<String, (Weak<Value>, Arc<Probes>)>,
    literals: HashMap<usize, (Weak<Expression>, Arc<Probes>)>,
}

impl QuantifiedCache {
    // Weak references prevent address reuse and force copy-on-write for
    // mutable bindings. Rebinding a LET replaces its entry, even under the
    // same name. The lock is released before building or probing the index.
    fn get(&mut self, expr: &Arc<Expression>, ctx: &Context) -> Option<Arc<Probes>> {
        match expr.as_ref() {
            Expression::BindVariable(name) => {
                if let Some(probes) = self.binds.get(name) {
                    return Some(probes.clone());
                }
                Some(self.binds.entry(name.clone()).or_default().clone())
            }
            Expression::Variable(name) => {
                let binding = ctx.get_shared(name)?;
                if let Some((old, probes)) = self.variables.get(name) {
                    if old.as_ptr() == Arc::as_ptr(binding) {
                        return Some(probes.clone());
                    }
                }
                let probes = Arc::new(Probes::default());
                self.variables
                    .insert(name.clone(), (Arc::downgrade(binding), probes.clone()));
                Some(probes)
            }
            Expression::Literal(_) => {
                let id = Arc::as_ptr(expr) as usize;
                if let Some((_, probes)) = self.literals.get(&id) {
                    return Some(probes.clone());
                }
                if self.literals.len() >= 16 {
                    self.literals.retain(|_, (e, _)| e.strong_count() > 0);
                }
                let probes = Arc::new(Probes::default());
                self.literals
                    .insert(id, (Arc::downgrade(expr), probes.clone()));
                Some(probes)
            }
            _ => None,
        }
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
        let membership = matches!(op, BinaryOperator::In | BinaryOperator::NotIn);
        if membership && !right_val.is_array() {
            return Ok(Value::Bool(false));
        }
        let indexed = right_val
            .as_array()
            .filter(|rhs| membership && rhs.len() >= 64 && !items.is_empty());
        // Missing bind variables can resolve to a row-local backtick name.
        let shared = indexed.and_then(|_| match right.as_ref() {
            Expression::BindVariable(name) if !self.bind_vars.contains_key(name) => None,
            Expression::BindVariable(_) | Expression::Variable(_) | Expression::Literal(_) => {
                self.caches.quantified.lock().get(right, ctx)
            }
            _ => None,
        });
        let local = Probes::default();
        let probes = shared
            .as_deref()
            .or_else(|| (items.len() >= 16).then_some(&local));
        let matches = |item: &Value| -> DbResult<bool> {
            if let (Some(rhs), Some(probes)) = (indexed, probes) {
                return Ok(probes.contains(rhs, item) != matches!(op, BinaryOperator::NotIn));
            }
            Ok(to_bool(&evaluate_binary_op(item, op, &right_val)?))
        };

        let result = match quantifier {
            ArrayQuantifier::Any => {
                let mut any = false;
                for item in items {
                    if matches(item)? {
                        any = true;
                        break;
                    }
                }
                any
            }
            ArrayQuantifier::All => {
                let mut all = true;
                for item in items {
                    if !matches(item)? {
                        all = false;
                        break;
                    }
                }
                all
            }
            ArrayQuantifier::None => {
                let mut none = true;
                for item in items {
                    if matches(item)? {
                        none = false;
                        break;
                    }
                }
                none
            }
            ArrayQuantifier::AtLeast(count_expr) => {
                let wanted = match self.evaluate_expr_with_context(count_expr, ctx)? {
                    Value::Number(n) => n.as_f64().unwrap_or(0.0),
                    other => {
                        return Err(DbError::ExecutionError(format!(
                            "AT LEAST expects a number, got {}",
                            other
                        )))
                    }
                };
                if wanted <= 0.0 {
                    true
                } else {
                    let mut hits = 0usize;
                    let mut reached = false;
                    for item in items {
                        if matches(item)? {
                            hits += 1;
                            if hits as f64 >= wanted {
                                reached = true;
                                break;
                            }
                        }
                    }
                    reached
                }
            }
        };
        Ok(Value::Bool(result))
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
        let exec = QueryExecutor::with_bind_vars(&db, [("allowed".into(), list.clone())].into());
        let mut ctx = Context::default();
        ctx.insert("ids".into(), list.clone());
        let left = Expression::Literal(json!([99]));
        let bind = Arc::new(Expression::BindVariable("allowed".into()));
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
        for rhs in [&bind, &var, &literal] {
            for _ in 0..4 {
                assert_eq!(check(rhs, &ctx), true);
            }
            let probes = exec.caches.quantified.lock().get(rhs, &ctx).unwrap();
            assert!(probes.positions.get().is_none());
            for _ in 0..10 {
                assert_eq!(check(rhs, &ctx.clone()), true);
            }
            assert!(probes.positions.get().is_some());
            let cached = exec.caches.quantified.lock().get(rhs, &ctx).unwrap();
            assert!(Arc::ptr_eq(&probes, &cached));
        }
        ctx.get_mut("ids").unwrap()[99] = json!(1000);
        assert_eq!(check(&var, &ctx), false);
        assert_eq!(check(&bind, &ctx), true);
        exec.reset_query_caches();
        let cache = exec.caches.quantified.lock();
        assert!(cache.variables.is_empty() && cache.binds.is_empty() && cache.literals.is_empty());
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
