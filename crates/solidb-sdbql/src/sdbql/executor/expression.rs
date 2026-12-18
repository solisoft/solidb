//! Expression evaluation for SDBQL executor.
//!
//! This module contains expression evaluation logic:
//! - evaluate_expr_with_context: Main expression evaluator
//! - evaluate_filter_with_context: Filter expression evaluation
//! - evaluate_hof_with_lambda: Higher-order function evaluation

mod array_lambda;
mod pipeline;

use super::aggregation::DistinctValues;
use super::execution::clauses::ROWS_BETWEEN_CHECKS;
use super::window::generate_window_key;
use array_lambda::ArrayOp;
use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};

use super::types::Context;
use super::{
    compare_key_rows, compare_values, evaluate_binary_op, evaluate_unary_op, get_field_ref,
    get_field_value, hash_value, to_bool, values_equal, QueryExecutor,
};
use crate::error::{DbError, DbResult};
use crate::sdbql::ast::*;

impl<'a> QueryExecutor<'a> {
    pub(super) fn build_row_combinations_with_context(
        &self,
        for_clauses: &[ForClause],
        let_bindings: &Context,
    ) -> DbResult<Vec<Context>> {
        if for_clauses.is_empty() {
            // If no FOR clauses but we have LET bindings, return single row with bindings
            if !let_bindings.is_empty() {
                return Ok(vec![let_bindings.clone()]);
            }
            return Ok(vec![Context::default()]);
        }

        // Start with LET bindings as initial context
        let mut result: Vec<Context> = vec![let_bindings.clone()];

        for for_clause in for_clauses {
            let source_name = for_clause
                .source_variable
                .as_ref()
                .unwrap_or(&for_clause.collection);

            // First check if source is a LET variable (array)
            let docs: Vec<Value> = if let Some(let_value) = let_bindings.get(source_name) {
                // Source is a LET variable - should be an array
                match let_value {
                    Value::Array(arr) => arr.clone(),
                    // If it's a single value, wrap it in an array
                    other => vec![other.clone()],
                }
            } else {
                // Source is a collection name
                let collection = self.get_collection(&for_clause.collection)?;
                let docs = self.scan_bounded(&collection)?;
                self.apply_row_policy(&for_clause.collection, docs, let_bindings)
            };

            let var_name = &for_clause.variable;

            // Cross product: for each existing row, create new rows with each doc
            let mut new_result = Vec::with_capacity(result.len() * docs.len());

            for existing_ctx in &result {
                for doc in &docs {
                    let mut new_ctx = existing_ctx.clone();
                    new_ctx.insert(var_name.clone(), doc.clone());
                    new_result.push(new_ctx);
                }
            }

            result = new_result;
        }

        Ok(result)
    }
    /// Resolve simple variable / field-path expressions to a borrow of the
    /// value already in the context, so FILTER predicates, SORT keys and
    /// projections don't deep-clone the whole document just to read one
    /// field. `None` means "not resolvable by reference" and the caller falls
    /// back to the owned evaluation path (which also reproduces its error
    /// semantics, e.g. the "Variable not found" error).
    pub(super) fn resolve_ref<'v>(
        &'v self,
        expr: &'v Expression,
        ctx: &'v Context,
    ) -> Option<&'v Value> {
        static NULL: Value = Value::Null;
        match expr {
            Expression::Variable(name) => ctx.get(name),
            // Literals are borrowed from the AST: `x IN ["a", ..., "z"]` used
            // to copy the array for every row (audit P5).
            Expression::Literal(v) => Some(v),
            // A bind var not passed in falls back to an "@name" context key,
            // which only a backtick identifier (`` LET `@ids` = ... ``) binds.
            Expression::BindVariable(name) => self
                .bind_vars
                .get(name)
                .or_else(|| ctx.get(&format!("@{}", name))),
            Expression::FieldAccess(base, field) => {
                let base_value = self.resolve_ref(base, ctx)?;
                // A missing segment reads as Null, matching get_field_value
                Some(get_field_ref(base_value, field).unwrap_or(&NULL))
            }
            Expression::OptionalFieldAccess(base, field) => {
                let base_value = self.resolve_ref(base, ctx)?;
                match base_value {
                    Value::Object(_) => Some(get_field_ref(base_value, field).unwrap_or(&NULL)),
                    // Null and non-object bases read as Null
                    _ => Some(&NULL),
                }
            }
            // `doc.tags[0]`, `doc[@f]`: borrow instead of cloning the base
            // (audit P7). An invalid key falls back to the owned path, which
            // reports the error.
            Expression::ArrayAccess(base, key) | Expression::DynamicFieldAccess(base, key) => {
                let base_value = self.resolve_ref(base, ctx)?;
                let key_value = self.resolve_ref(key, ctx)?;
                element_of(base_value, key_value)
                    .ok()
                    .map(|v| v.unwrap_or(&NULL))
            }
            _ => None,
        }
    }

    /// Evaluate a `LET` into `ctx`. A subquery the memo can reuse is bound to
    /// the memoised rows themselves: every row shares one array, where
    /// evaluating it copied the result into each row (2.1 s for 2,022
    /// comments × 1,079 cards, against 2.6 ms shared).
    pub(super) fn bind_let(&self, let_clause: &LetClause, ctx: &mut Context) -> DbResult<()> {
        let variable = let_clause.variable.clone();
        if let Expression::Subquery(q) = &let_clause.expression {
            match self.memoized_subquery(q, ctx)? {
                Some(rows) => ctx.insert_shared(variable, rows),
                None => {
                    let rows = self.execute_with_parent_context(q, ctx)?;
                    self.hold_subquery_rows(rows.len())?;
                    ctx.insert(variable, Value::Array(rows))
                }
            };
            return Ok(());
        }
        let value = self.evaluate_expr_with_context(&let_clause.expression, ctx)?;
        ctx.insert(variable, value);
        Ok(())
    }

    /// `left IN (subquery)` / `NOT IN`, with the generic path's order: the
    /// left operand first (its error wins), then the subquery, looked up in
    /// the memo once. Memoised rows are tested where they are, by hash set
    /// when large, never copied.
    fn evaluate_in_subquery(
        &self,
        left: &Expression,
        op: &BinaryOperator,
        q: &Query,
        ctx: &Context,
    ) -> DbResult<Value> {
        let left_owned;
        let left_val = match self.resolve_ref(left, ctx) {
            Some(v) => v,
            None => {
                left_owned = self.evaluate_expr_with_context(left, ctx)?;
                &left_owned
            }
        };
        match self.memoized_subquery(q, ctx)? {
            Some(rows) => {
                if let Some(set) = self.memoized_subquery_set(q, &rows) {
                    let found = set.contains(rows.as_array().expect("memoized rows"), left_val);
                    return Ok(Value::Bool(found != matches!(op, BinaryOperator::NotIn)));
                }
                evaluate_binary_op(left_val, op, &rows)
            }
            None => {
                let rows = Value::Array(self.execute_with_parent_context(q, ctx)?);
                evaluate_binary_op(left_val, op, &rows)
            }
        }
    }

    /// The context key a window function's precomputed value is stored under.
    /// Computed once per call site rather than per row: the key serialises
    /// the whole call. The cached node is compared on each hit, so another
    /// AST reusing the same address can never read a stale key.
    fn window_key(
        &self,
        expr: &Expression,
        function: &str,
        arguments: &[Expression],
        over_clause: &WindowSpec,
    ) -> Arc<str> {
        let addr = expr as *const Expression as usize;
        if let Some((cached, key)) = self.caches.window_keys.lock().get(&addr) {
            if cached == expr {
                return key.clone();
            }
        }
        let key: Arc<str> = generate_window_key(function, arguments, over_clause).into();
        self.caches
            .window_keys
            .lock()
            .insert(addr, (expr.clone(), key.clone()));
        key
    }

    /// A row's SORT key for `expr`. An error that belongs to the row reads
    /// as null, as it always has; a mistake of the query (an unknown
    /// function, a bind variable not sent) fails it (card #1191), before
    /// any later UPDATE or REMOVE could act on the rows: it used to sort
    /// every row by null and answer in storage order.
    pub(in crate::sdbql::executor) fn sort_key(
        &self,
        expr: &Expression,
        ascending: bool,
        ctx: &Context,
    ) -> DbResult<Value> {
        if let Expression::UnaryOp {
            op: UnaryOperator::Nulls { first },
            operand,
        } = expr
        {
            // Evaluate once, even for volatile expressions. A pair makes
            // null sort high without a sentinel that collides with user data.
            let value = self.sort_key(operand, ascending, ctx)?;
            return if *first == ascending {
                Ok(value)
            } else {
                Ok(Value::Array(vec![Value::Bool(value.is_null()), value]))
            };
        }
        match self.evaluate_expr_with_context(expr, ctx) {
            Ok(v) => Ok(v),
            Err(DbError::ExecutionError(message)) if is_query_mistake(&message) => {
                Err(DbError::ExecutionError(message))
            }
            Err(_) => Ok(Value::Null),
        }
    }

    /// Sort rows by precomputing each row's sort keys once
    /// (decorate-sort-undecorate) instead of re-evaluating the sort
    /// expressions for both sides of every comparison. Evaluation errors read
    /// as Null, a mistake of the query fails it ([`Self::sort_key`]);
    /// `sort_by` is stable, so tie order is unchanged.
    pub fn sort_rows(
        &self,
        rows: Vec<Context>,
        fields: &[(Expression, bool)],
    ) -> DbResult<Vec<Context>> {
        let ascending: Vec<bool> = fields.iter().map(|(_, asc)| *asc).collect();
        // The keys are where the time goes: checked as a FILTER is, so a
        // cancelled or overdue query stops while computing them (card
        // #1228).
        let mut decorated: Vec<(Vec<Value>, Context)> = rows
            .into_iter()
            .enumerate()
            .map(|(at, ctx)| {
                if at % ROWS_BETWEEN_CHECKS == ROWS_BETWEEN_CHECKS - 1 {
                    self.check_budget(0)?;
                }
                let keys = fields
                    .iter()
                    .map(|(expr, asc)| self.sort_key(expr, *asc, &ctx))
                    .collect::<DbResult<Vec<_>>>()?;
                Ok((keys, ctx))
            })
            .collect::<DbResult<_>>()?;
        decorated.sort_by(|a, b| compare_key_rows(&a.0, &b.0, &ascending));
        Ok(decorated.into_iter().map(|(_, ctx)| ctx).collect())
    }

    /// Keep only the first `k` rows of the sorted order, for SORT immediately
    /// followed by LIMIT. The original row index is the final tiebreaker,
    /// making the order total — the result is exactly the first `k` rows of
    /// the stable full sort, at O(N + k log k) comparisons instead of
    /// O(N log N).
    pub fn sort_rows_top_k(
        &self,
        rows: Vec<Context>,
        fields: &[(Expression, bool)],
        k: usize,
    ) -> DbResult<Vec<Context>> {
        if k == 0 {
            return Ok(Vec::new());
        }
        let ascending: Vec<bool> = fields.iter().map(|(_, asc)| *asc).collect();
        let mut decorated: Vec<(Vec<Value>, usize, Context)> = rows
            .into_iter()
            .enumerate()
            .map(|(index, ctx)| {
                if index % ROWS_BETWEEN_CHECKS == ROWS_BETWEEN_CHECKS - 1 {
                    self.check_budget(0)?;
                }
                let keys = fields
                    .iter()
                    .map(|(expr, asc)| self.sort_key(expr, *asc, &ctx))
                    .collect::<DbResult<Vec<_>>>()?;
                Ok((keys, index, ctx))
            })
            .collect::<DbResult<_>>()?;
        let cmp = |a: &(Vec<Value>, usize, Context), b: &(Vec<Value>, usize, Context)| {
            compare_key_rows(&a.0, &b.0, &ascending).then(a.1.cmp(&b.1))
        };
        if k < decorated.len() {
            decorated.select_nth_unstable_by(k - 1, cmp);
            decorated.truncate(k);
        }
        decorated.sort_by(cmp);
        Ok(decorated.into_iter().map(|(_, _, ctx)| ctx).collect())
    }

    /// Evaluate a filter expression with full context. The result is cast
    /// with AQL truthiness ([`to_bool`]), as the ternary, `!` and row
    /// policies already were: `FILTER 1` keeps the row, `FILTER null` drops it.
    pub fn evaluate_filter_with_context(&self, expr: &Expression, ctx: &Context) -> DbResult<bool> {
        if let Some(v) = self.resolve_ref(expr, ctx) {
            return Ok(to_bool(v));
        }
        Ok(to_bool(&self.evaluate_expr_with_context(expr, ctx)?))
    }

    /// Whether a row passes `expr`, for a FILTER. An evaluation error drops
    /// the row, as it always has: a function given a value it cannot take is
    /// a fact about that row. Two errors are not: a function that does not
    /// exist and a bind variable that was not sent are mistakes in the query,
    /// true of every row, and dropping them all answered `[]` and success
    /// (card #794). The first one is kept, and the query fails with it
    /// (`execute_with_stats`).
    pub(in crate::sdbql::executor) fn filter_row(&self, expr: &Expression, ctx: &Context) -> bool {
        match self.evaluate_filter_with_context(expr, ctx) {
            Ok(passes) => passes,
            Err(DbError::ExecutionError(message)) if is_query_mistake(&message) => {
                self.caches.filter_mistake.lock().get_or_insert(message);
                false
            }
            Err(_) => false,
        }
    }

    /// The mistake a FILTER of this query met, if any.
    pub(in crate::sdbql::executor) fn filter_mistake(&self) -> Option<DbError> {
        self.caches
            .filter_mistake
            .lock()
            .clone()
            .map(DbError::ExecutionError)
    }

    /// Evaluate an expression with a context containing multiple variables
    pub fn evaluate_expr_with_context(&self, expr: &Expression, ctx: &Context) -> DbResult<Value> {
        match expr {
            Expression::Variable(name) => ctx
                .get(name)
                .cloned()
                .ok_or_else(|| DbError::ExecutionError(format!("Variable '{}' not found", name))),

            Expression::BindVariable(name) => {
                if let Some(value) = self.bind_vars.get(name) {
                    return Ok(value.clone());
                }
                // Or a backtick identifier bound it: `` LET `@ids` = ... ``.
                ctx.get(&format!("@{}", name)).cloned().ok_or_else(|| {
                    DbError::ExecutionError(format!(
                        "Bind variable '@{}' not found. Did you forget to pass it in bindVars?",
                        name
                    ))
                })
            }

            Expression::FieldAccess(base, field) => {
                // Fast path: borrow the base from the context and clone only
                // the leaf instead of deep-cloning the whole document.
                if let Some(base_value) = self.resolve_ref(base, ctx) {
                    return Ok(get_field_value(base_value, field));
                }
                let base_value = self.evaluate_expr_with_context(base, ctx)?;
                Ok(get_field_value(&base_value, field))
            }

            Expression::OptionalFieldAccess(base, field) => {
                if let Some(base_value) = self.resolve_ref(base, ctx) {
                    return Ok(match base_value {
                        Value::Object(_) => get_field_value(base_value, field),
                        _ => Value::Null,
                    });
                }
                let base_value = self.evaluate_expr_with_context(base, ctx)?;
                // Return null if base is null or not an object
                match base_value {
                    Value::Null => Ok(Value::Null),
                    Value::Object(_) => Ok(get_field_value(&base_value, field)),
                    _ => Ok(Value::Null), // Non-object types return null for optional access
                }
            }

            // `base[key]`: a number indexes an array (negative counts from the
            // end), a string is a literal object key (no dot splitting).
            Expression::DynamicFieldAccess(base, key) | Expression::ArrayAccess(base, key) => {
                if let Some(v) = self.resolve_ref(expr, ctx) {
                    return Ok(v.clone());
                }
                if let Some(input) = pipeline::Pipeline::compile(self, base, ctx) {
                    let key = self.evaluate_expr_with_context(key, ctx)?;
                    let value = match &key {
                        Value::Number(n) => array_index(n)?.and_then(|i| input.at(i)),
                        Value::String(_) | Value::Null => None,
                        other => return Err(invalid_key(other)),
                    };
                    return Ok(value.cloned().unwrap_or(Value::Null));
                }
                let base_owned;
                let base_value = match self.resolve_ref(base, ctx) {
                    Some(v) => v,
                    None => {
                        base_owned = self.evaluate_expr_with_context(base, ctx)?;
                        &base_owned
                    }
                };
                let key_owned;
                let key_value = match self.resolve_ref(key, ctx) {
                    Some(v) => v,
                    None => {
                        key_owned = self.evaluate_expr_with_context(key, ctx)?;
                        &key_owned
                    }
                };
                Ok(element_of(base_value, key_value)?
                    .cloned()
                    .unwrap_or(Value::Null))
            }

            Expression::ArraySpreadAccess(base, field_path) => {
                let base_owned;
                let base_value = match self.resolve_ref(base, ctx) {
                    Some(v) => v,
                    None => {
                        base_owned = self.evaluate_expr_with_context(base, ctx)?;
                        &base_owned
                    }
                };
                let Value::Array(arr) = base_value else {
                    return Ok(Value::Array(vec![])); // Non-array returns empty array
                };
                let mut results = Vec::with_capacity(arr.len());
                for elem in arr {
                    match field_path {
                        Some(path) => results.push(get_field_value(elem, path)),
                        // Flatten nested arrays when no field path
                        None => match elem {
                            Value::Array(inner) => results.extend(inner.iter().cloned()),
                            other => results.push(other.clone()),
                        },
                    }
                }
                Ok(Value::Array(results))
            }

            Expression::Literal(value) => Ok(value.clone()),

            Expression::BinaryOp { left, op, right } => match op {
                BinaryOperator::And => {
                    let left_val = self.evaluate_expr_with_context(left, ctx)?;
                    if !to_bool(&left_val) {
                        return Ok(Value::Bool(false));
                    }
                    let right_val = self.evaluate_expr_with_context(right, ctx)?;
                    Ok(Value::Bool(to_bool(&right_val)))
                }
                BinaryOperator::Or => {
                    let left_val = self.evaluate_expr_with_context(left, ctx)?;
                    if to_bool(&left_val) {
                        return Ok(Value::Bool(true));
                    }
                    let right_val = self.evaluate_expr_with_context(right, ctx)?;
                    Ok(Value::Bool(to_bool(&right_val)))
                }
                BinaryOperator::NullCoalesce => {
                    let left_val = self.evaluate_expr_with_context(left, ctx)?;
                    if !left_val.is_null() {
                        return Ok(left_val);
                    }
                    self.evaluate_expr_with_context(right, ctx)
                }
                BinaryOperator::LogicalOr => {
                    // || returns left if truthy, otherwise right (short-circuit)
                    let left_val = self.evaluate_expr_with_context(left, ctx)?;
                    if to_bool(&left_val) {
                        return Ok(left_val);
                    }
                    self.evaluate_expr_with_context(right, ctx)
                }
                _ => {
                    if matches!(op, BinaryOperator::In | BinaryOperator::NotIn) {
                        if let Expression::Subquery(q) = right.as_ref() {
                            return self.evaluate_in_subquery(left, op, q, ctx);
                        }
                    }
                    if let Some(test) = super::evaluate::set_test(left, op, right) {
                        return self.evaluate_set(
                            test.name,
                            test.args,
                            ctx,
                            super::builtins::array::SetOutput::Test {
                                nonempty: test.nonempty,
                            },
                        );
                    }
                    // Borrow operands that are simple variable/field paths so
                    // `FILTER doc.f == @v` evaluates without cloning anything.
                    let left_owned;
                    let left_val = match self.resolve_ref(left, ctx) {
                        Some(v) => v,
                        None => {
                            left_owned = self.evaluate_expr_with_context(left, ctx)?;
                            &left_owned
                        }
                    };
                    let right_owned;
                    let right_val = match self.resolve_ref(right, ctx) {
                        Some(v) => {
                            if matches!(op, BinaryOperator::In | BinaryOperator::NotIn) {
                                if let (Value::Array(items), Some(probes)) =
                                    (v, self.shared_probes(right, ctx, v))
                                {
                                    return Ok(Value::Bool(
                                        probes.contains(items, left_val)
                                            != matches!(op, BinaryOperator::NotIn),
                                    ));
                                }
                            }
                            v
                        }
                        None => {
                            right_owned = self.evaluate_expr_with_context(right, ctx)?;
                            &right_owned
                        }
                    };
                    evaluate_binary_op(left_val, op, right_val)
                }
            },

            Expression::UnaryOp { op, operand } => {
                let val = self.evaluate_expr_with_context(operand, ctx)?;
                evaluate_unary_op(op, &val)
            }

            Expression::Object(fields) => {
                let mut obj = serde_json::Map::with_capacity(fields.len());
                for (key, value_expr) in fields {
                    let value = self.evaluate_expr_with_context(value_expr, ctx)?;
                    obj.insert(key.clone(), value);
                }
                Ok(Value::Object(obj))
            }

            Expression::Array(elements) => {
                let mut arr = Vec::with_capacity(elements.len());
                for elem in elements {
                    arr.push(self.evaluate_expr_with_context(elem, ctx)?);
                }
                Ok(Value::Array(arr))
            }

            Expression::Range(start_expr, end_expr) => {
                let start_val = self.evaluate_expr_with_context(start_expr, ctx)?;
                let end_val = self.evaluate_expr_with_context(end_expr, ctx)?;

                let start = match &start_val {
                    Value::Number(n) => {
                        if let Some(i) = n.as_i64() {
                            i
                        } else if let Some(f) = n.as_f64() {
                            if !f.is_finite() {
                                return Err(DbError::ExecutionError(format!(
                                    "Range start must be finite, got: {}",
                                    f
                                )));
                            }
                            f as i64
                        } else {
                            return Err(DbError::ExecutionError(
                                "Range start must be a number".to_string(),
                            ));
                        }
                    }
                    _ => {
                        return Err(DbError::ExecutionError(format!(
                            "Range start must be a number, got: {:?}",
                            start_val
                        )))
                    }
                };

                let end = match &end_val {
                    Value::Number(n) => {
                        if let Some(i) = n.as_i64() {
                            i
                        } else if let Some(f) = n.as_f64() {
                            if !f.is_finite() {
                                return Err(DbError::ExecutionError(format!(
                                    "Range end must be finite, got: {}",
                                    f
                                )));
                            }
                            f as i64
                        } else {
                            return Err(DbError::ExecutionError(
                                "Range end must be a number".to_string(),
                            ));
                        }
                    }
                    _ => {
                        return Err(DbError::ExecutionError(format!(
                            "Range end must be a number, got: {:?}",
                            end_val
                        )))
                    }
                };

                const MAX_RANGE_SIZE: i64 = 10_000_000;
                // Use checked_sub so `start = i64::MIN` does not panic / wrap.
                // Any subtraction overflow is itself proof the range exceeds MAX.
                let range_size = end
                    .checked_sub(start)
                    .and_then(i64::checked_abs)
                    .ok_or_else(|| {
                        DbError::ExecutionError(format!(
                            "Range size overflow (start={}, end={})",
                            start, end
                        ))
                    })?;
                if range_size > MAX_RANGE_SIZE {
                    return Err(DbError::ExecutionError(format!(
                        "Range size {} exceeds maximum allowed size of {}",
                        range_size, MAX_RANGE_SIZE
                    )));
                }
                // An array built here is an intermediate result like any
                // other: held to the query's row ceiling and its deadline
                // before it is built. `FOR i IN a..b` does not come here (it
                // streams). Found by the sdbql_exec fuzz target: `0..8367640
                // ~ 0` built 8 million values, then compared their text,
                // past a 200 ms deadline.
                self.check_budget(usize::try_from(range_size).unwrap_or(usize::MAX))?;

                // Generate array from start to end (inclusive)
                let arr: Vec<Value> = (start..=end)
                    .map(|i| Value::Number(serde_json::Number::from(i)))
                    .collect();

                Ok(Value::Array(arr))
            }

            Expression::FunctionCall { name, args } => self.evaluate_function(name, args, ctx),

            Expression::Subquery(subquery) => {
                if let Some(rows) = self.memoized_subquery(subquery, ctx)? {
                    return Ok((*rows).clone());
                }
                // Not reusable here: run it directly, never through a second
                // lookup (see `memoized_subquery`). The parent context enables
                // correlated subqueries.
                let results = self.execute_with_parent_context(subquery, ctx)?;
                self.hold_subquery_rows(results.len())?;
                Ok(Value::Array(results))
            }

            Expression::Ternary {
                condition,
                true_expr,
                false_expr,
            } => {
                let cond_val = self.evaluate_expr_with_context(condition, ctx)?;
                if to_bool(&cond_val) {
                    self.evaluate_expr_with_context(true_expr, ctx)
                } else {
                    self.evaluate_expr_with_context(false_expr, ctx)
                }
            }

            Expression::Case {
                operand,
                when_clauses,
                else_clause,
            } => {
                // Evaluate operand once if present (simple CASE)
                let operand_val = match operand {
                    Some(op) => Some(self.evaluate_expr_with_context(op, ctx)?),
                    None => None,
                };

                // Check each WHEN clause
                for (condition, result) in when_clauses {
                    let matches = if let Some(ref op_val) = operand_val {
                        // Simple CASE: compare operand to WHEN value
                        let when_val = self.evaluate_expr_with_context(condition, ctx)?;
                        values_equal(op_val, &when_val)
                    } else {
                        // Searched CASE: evaluate WHEN condition as boolean
                        let cond_val = self.evaluate_expr_with_context(condition, ctx)?;
                        to_bool(&cond_val)
                    };

                    if matches {
                        return self.evaluate_expr_with_context(result, ctx);
                    }
                }

                // No WHEN matched - return ELSE or null
                match else_clause {
                    Some(else_expr) => self.evaluate_expr_with_context(else_expr, ctx),
                    None => Ok(Value::Null),
                }
            }

            Expression::Pipeline { left, right } => {
                if let Expression::FunctionCall { name, args } = right.as_ref() {
                    if let Some(value) = self.borrowed_distinct(name, left, args, ctx, false) {
                        return Ok(value);
                    }
                    if let Some(result) = self.select_array(name, left, args, ctx) {
                        return result;
                    }
                    if args.is_empty() && matches!(name.as_str(), "COUNT" | "LENGTH") {
                        if let Some(result) = self.borrowed_array_length(left, ctx) {
                            return result;
                        }
                    } else if args.is_empty() {
                        if let Some(result) = self.pipeline_fold(name, left, ctx) {
                            return Ok(result);
                        }
                    } else if args.len() == 1 {
                        if let Some(result) =
                            self.borrowed_array_lambda(name, left, args, ctx, false)
                        {
                            return result;
                        }
                    }
                }
                // Evaluate left side first
                let left_val = self.evaluate_expr_with_context(left, ctx)?;

                // Right side must be a FunctionCall - prepend left_val to args
                match right.as_ref() {
                    Expression::FunctionCall { name, args } => {
                        let name_upper = super::builtins::upper_name(name);
                        let mut evaluated_args = Vec::with_capacity(args.len() + 1);
                        evaluated_args.push(left_val);
                        let mut has_lambda = false;
                        for arg in args {
                            if matches!(arg, Expression::Lambda { .. }) {
                                has_lambda = true;
                            } else {
                                evaluated_args.push(self.evaluate_expr_with_context(arg, ctx)?);
                            }
                        }
                        if has_lambda {
                            return self.evaluate_hof_with_lambda(
                                &name_upper,
                                evaluated_args,
                                args,
                                ctx,
                            );
                        }
                        // Every function, including the executor's own
                        // (MERGE, DOCUMENT, ...), not just the value builtins.
                        self.call_function(&name_upper, evaluated_args, ctx)
                    }
                    _ => Err(DbError::ExecutionError(
                        "Pipeline operator |> requires a function call on the right side"
                            .to_string(),
                    )),
                }
            }

            Expression::Lambda { params, body: _ } => {
                // Lambdas cannot be evaluated directly - they must be used with HOFs
                // Return an error if someone tries to evaluate a lambda standalone
                Err(DbError::ExecutionError(format!(
                    "Lambda expression with params {:?} cannot be evaluated directly. \
                     Use it with higher-order functions like FILTER, MAP, etc.",
                    params
                )))
            }

            Expression::WindowFunctionCall {
                function,
                arguments,
                over_clause,
            } => {
                // Window functions are pre-computed and stored in the context
                // under a key derived from the call.
                let key = self.window_key(expr, function, arguments, over_clause);
                if let Some(val) = ctx.get(&key) {
                    return Ok(val.clone());
                }
                Err(DbError::ExecutionError(format!(
                    "Window function {function} must be used in RETURN, QUALIFY, or a LET. \
                     Window functions are computed over the rows of the clause that holds them."
                )))
            }

            Expression::ArrayComparison {
                quantifier,
                left,
                op,
                right,
            } => self.evaluate_array_comparison(quantifier, left, op, right, ctx),

            Expression::ArrayInline {
                base,
                depth,
                filter,
                limit,
                projection,
                field_path,
            } => self.evaluate_array_inline(
                base,
                *depth,
                filter.as_deref(),
                limit.as_ref().map(|(off, n)| (&**off, &**n)),
                projection.as_deref(),
                field_path.as_deref(),
                ctx,
            ),

            Expression::TemplateString { parts } => {
                let mut result = String::new();

                for part in parts {
                    match part {
                        TemplateStringPart::Literal(s) => {
                            result.push_str(s);
                        }
                        TemplateStringPart::Expression(expr) => {
                            let value = self.evaluate_expr_with_context(expr, ctx)?;
                            // Type coercion to string
                            match value {
                                Value::String(s) => result.push_str(&s),
                                Value::Number(n) => {
                                    // Format integers without decimal point
                                    if let Some(i) = n.as_i64() {
                                        result.push_str(&i.to_string());
                                    } else if let Some(f) = n.as_f64() {
                                        // Check if it's a whole number
                                        if f.fract() == 0.0 && f.abs() < (i64::MAX as f64) {
                                            result.push_str(&(f as i64).to_string());
                                        } else {
                                            result.push_str(&f.to_string());
                                        }
                                    } else {
                                        result.push_str(&n.to_string());
                                    }
                                }
                                Value::Bool(b) => result.push_str(&b.to_string()),
                                Value::Null => result.push_str("null"),
                                Value::Array(_) | Value::Object(_) => {
                                    result.push_str(
                                        &serde_json::to_string(&value).unwrap_or_default(),
                                    );
                                }
                            }
                        }
                    }
                }

                Ok(Value::String(result))
            }
        }
    }

    /// Evaluate a higher-order function with lambda argument.
    ///
    /// `evaluated_args` are the non-lambda arguments in order: the array
    /// first (the piped value in the pipeline form), then any further value
    /// such as REDUCE's initial accumulator — so `REDUCE(arr, f, 0)` and
    /// `arr |> REDUCE(f, 0)` both start from 0.
    ///
    /// Lambda errors propagate (they used to read as `false` in FILTER, FIND
    /// and the quantifiers, deadline errors included). The body runs in one
    /// scratch context per call holding the parameters and only the outer
    /// variables it reads; items are moved in and out of it rather than the
    /// whole row being cloned per element (audit P6).
    pub(super) fn evaluate_hof_with_lambda(
        &self,
        name: &str,
        evaluated_args: Vec<Value>,
        original_args: &[Expression],
        ctx: &Context,
    ) -> DbResult<Value> {
        if matches!(
            name,
            "MAP_VALUES" | "MAP_KEYS" | "FILTER_KEYS" | "PICK_BY" | "OMIT_BY"
        ) {
            return self.evaluate_object_hof(name, evaluated_args, original_args, ctx);
        }
        if name == "APPLY_LOCAL" {
            if let Some(Expression::Lambda { params, body }) = original_args.last() {
                if params.len() == evaluated_args.len() && original_args.len() == params.len() + 1 {
                    let mut scope = LambdaScope::new(self, params, body, ctx);
                    for (i, v) in evaluated_args.into_iter().enumerate() {
                        scope.bind(i, v)
                    }
                    return self.evaluate_expr_with_context(body, &scope.ctx);
                }
            }
            return Err(DbError::ExecutionError(
                "Invalid local function arguments".into(),
            ));
        }
        let mut values = evaluated_args.into_iter();
        let arr = match values.next() {
            Some(Value::Array(a)) => a,
            Some(other) => {
                return Err(DbError::ExecutionError(format!(
                    "{} expects an array as first argument, got {:?}",
                    name, other
                )))
            }
            None => {
                return Err(DbError::ExecutionError(format!(
                    "{} requires arguments",
                    name
                )))
            }
        };
        let extra: Vec<Value> = values.collect();

        let lambdas: Vec<(&[String], &Expression)> = original_args
            .iter()
            .filter_map(|arg| match arg {
                Expression::Lambda { params, body } => Some((params.as_slice(), body.as_ref())),
                _ => None,
            })
            .collect();
        let Some(&(params, body)) = lambdas.first() else {
            return Err(DbError::ExecutionError(format!(
                "{} requires a lambda argument",
                name
            )));
        };

        if let Some(op) = ArrayOp::from_name(name) {
            let mapper = if op == ArrayOp::FilterMap {
                if lambdas.len() != 2
                    || !extra.is_empty()
                    || original_args.len() != 3
                    || !matches!(original_args[1], Expression::Lambda { .. })
                    || !matches!(original_args[2], Expression::Lambda { .. })
                {
                    return Err(DbError::ExecutionError(
                        "FILTER_MAP requires an array, a predicate and a mapper".into(),
                    ));
                }
                let (map_params, map_body) = lambdas[1];
                Some(LambdaScope::new(self, map_params, map_body, ctx))
            } else {
                None
            };
            let scope = LambdaScope::new(self, params, body, ctx);
            return op.run(
                self,
                arr.into_iter().map(std::borrow::Cow::Owned),
                scope,
                mapper,
                false,
            );
        }
        match name {
            "GROUP_BY" => {
                // Keys hashed once each: the old version compared every item
                // against every group so far (O(n·groups)).
                let mut scope = LambdaScope::new(self, params, body, ctx);
                let mut index: HashMap<u64, Vec<usize>> = HashMap::new();
                let mut groups: Vec<(Value, Vec<Value>)> = Vec::new();
                for item in arr {
                    let (key, item) = scope.eval_keep(self, item)?;
                    let bucket = index.entry(hash_value(&key)).or_default();
                    match bucket.iter().find(|&&g| values_equal(&groups[g].0, &key)) {
                        Some(&g) => groups[g].1.push(item),
                        None => {
                            bucket.push(groups.len());
                            groups.push((key, vec![item]));
                        }
                    }
                }
                let out: Vec<Value> = groups
                    .into_iter()
                    .map(|(key, items)| json!({ "key": key, "items": items }))
                    .collect();
                Ok(Value::Array(out))
            }
            "SORT_BY" => {
                let mut scope = LambdaScope::new(self, params, body, ctx);
                let mut keyed: Vec<(Value, Value)> = Vec::with_capacity(arr.len());
                for item in arr {
                    keyed.push(scope.eval_keep(self, item)?);
                }
                keyed.sort_by(|a, b| compare_values(&a.0, &b.0));
                Ok(Value::Array(keyed.into_iter().map(|(_, v)| v).collect()))
            }
            "KEY_BY" | "COUNT_BY" => {
                let mut scope = LambdaScope::new(self, params, body, ctx);
                let mut out = serde_json::Map::new();
                for item in arr {
                    let (key, item) = scope.eval_keep(self, item)?;
                    if name == "KEY_BY" {
                        super::builtins::array::key_by_insert(&mut out, &key, item);
                    } else {
                        super::builtins::array::count_by_insert(&mut out, &key);
                    }
                }
                Ok(Value::Object(out))
            }
            "DISTINCT_BY" | "ARRAY_UNIQUE_BY" | "COUNT_DISTINCT_BY" => {
                // The first element of each key, in order (card #1137).
                let mut scope = LambdaScope::new(self, params, body, ctx);
                let mut seen = DistinctValues::default();
                let mut out = Vec::new();
                let mut count = 0usize;
                for item in arr {
                    let (key, item) = scope.eval_keep(self, item)?;
                    if seen.insert_owned(key) {
                        count += 1;
                        if name != "COUNT_DISTINCT_BY" {
                            out.push(item);
                        }
                    }
                }
                Ok(if name == "COUNT_DISTINCT_BY" {
                    Value::from(count)
                } else {
                    Value::Array(out)
                })
            }
            "MIN_BY" | "MAX_BY" => {
                let want = if name == "MIN_BY" {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                };
                let mut scope = LambdaScope::new(self, params, body, ctx);
                let mut best: Option<(Value, Value)> = None;
                for item in arr {
                    let (key, item) = scope.eval_keep(self, item)?;
                    super::builtins::array::keep_extreme(&mut best, key, item, want);
                }
                Ok(best.map(|(_, item)| item).unwrap_or(Value::Null))
            }
            "WINDOW_BY" => {
                // WINDOW_BY(arr, order_lambda) or WINDOW_BY(arr, part_lambda, order_lambda)
                let (part_l, order_l) = if lambdas.len() >= 2 {
                    (Some(lambdas[0]), lambdas[1])
                } else {
                    (None, lambdas[0])
                };
                let mut order_scope = LambdaScope::new(self, order_l.0, order_l.1, ctx);
                let mut part_scope = part_l.map(|(p, b)| LambdaScope::new(self, p, b, ctx));
                let mut rows: Vec<(Value, Value, Value)> = Vec::with_capacity(arr.len());
                for item in arr {
                    let (order_key, item) = order_scope.eval_keep(self, item)?;
                    let (part_key, item) = match part_scope.as_mut() {
                        Some(scope) => scope.eval_keep(self, item)?,
                        _ => (Value::Null, item),
                    };
                    rows.push((part_key, order_key, item));
                }
                rows.sort_by(|a, b| {
                    compare_values(&a.0, &b.0).then_with(|| compare_values(&a.1, &b.1))
                });
                let mut out = Vec::with_capacity(rows.len());
                let mut last_part: Option<Value> = None;
                let mut rn = 0u64;
                for (part, _ord, item) in rows {
                    if last_part.as_ref().is_none_or(|p| !values_equal(p, &part)) {
                        rn = 0;
                        last_part = Some(part);
                    }
                    rn += 1;
                    let mut obj = match item {
                        Value::Object(m) => m,
                        other => {
                            let mut m = serde_json::Map::new();
                            m.insert("value".into(), other);
                            m
                        }
                    };
                    obj.insert("row_number".into(), json!(rn));
                    out.push(Value::Object(obj));
                }
                Ok(Value::Array(out))
            }
            "SUM_BY" => {
                // SUM's exact arithmetic, without the array MAP would build.
                let mut scope = LambdaScope::new(self, params, body, ctx);
                let mut sum = super::builtins::math::NumberSum::default();
                for item in arr {
                    sum.push(&scope.eval(self, item)?);
                }
                Ok(sum.finish())
            }
            "PARTITION" => {
                // `{pass, fail}` in one pass, each side in order.
                let mut scope = LambdaScope::new(self, params, body, ctx);
                let mut split = super::builtins::array::Partition::default();
                for item in arr {
                    let (keep, item) = scope.eval_keep(self, item)?;
                    split.push(to_bool(&keep), item);
                }
                Ok(split.finish())
            }
            "TOP_K" => {
                // TOP_K(arr, k, x -> key, order?): `extra` is [k, order?].
                let mut scope = LambdaScope::new(self, params, body, ctx);
                let mut keyed = Vec::with_capacity(arr.len());
                for item in arr {
                    keyed.push(scope.eval_keep(self, item)?);
                }
                let mut extra = extra.into_iter();
                let k = extra.next().unwrap_or(Value::Null);
                super::builtins::array::top_k(keyed, &k, extra.next().as_ref())
            }
            "SCAN" => {
                // REDUCE that keeps every step: SCAN([1, 2, 3], (acc, x) ->
                // acc + x, 0) is [1, 3, 6] (the initial value is not in it).
                let mut acc = extra.into_iter().next().unwrap_or(Value::Null);
                let mut scope = LambdaScope::new(self, params, body, ctx);
                if params.len() < 2 {
                    return Err(DbError::ExecutionError(
                        "SCAN takes a lambda of two parameters: (acc, item) -> …".to_string(),
                    ));
                }
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    scope.bind(0, acc);
                    scope.bind(1, item);
                    acc = self.evaluate_expr_with_context(body, &scope.ctx)?;
                    out.push(acc.clone());
                }
                Ok(Value::Array(out))
            }
            "ZIP_WITH" => {
                let invalid = || {
                    DbError::ExecutionError(
                        "ZIP_WITH expects two equal-length arrays and a two-parameter lambda"
                            .into(),
                    )
                };
                if params.len() != 2
                    || params[0] == params[1]
                    || lambdas.len() != 1
                    || extra.len() != 1
                    || !matches!(original_args.last(), Some(Expression::Lambda { .. }))
                {
                    return Err(invalid());
                }
                let Some(Value::Array(other)) = extra.into_iter().next() else {
                    return Err(invalid());
                };
                if arr.len() != other.len() {
                    return Err(invalid());
                }
                self.check_budget(arr.len())?;
                let mut scope = LambdaScope::new(self, params, body, ctx);
                let mut out = Vec::with_capacity(arr.len());
                for (i, (a, b)) in arr.into_iter().zip(other).enumerate() {
                    if i % ROWS_BETWEEN_CHECKS == 0 {
                        self.check_budget(0)?
                    }
                    scope.bind(0, a);
                    scope.bind(1, b);
                    out.push(self.evaluate_expr_with_context(body, &scope.ctx)?);
                }
                Ok(out.into())
            }
            "REDUCE" => {
                // The initial value is the argument after the lambda (the
                // first non-lambda argument was the array itself).
                let mut acc = extra.into_iter().next().unwrap_or(Value::Null);
                let mut scope = LambdaScope::new(self, params, body, ctx);
                // Lambda should have 2 params: (acc, item)
                for item in arr {
                    if params.len() >= 2 {
                        scope.bind(0, acc);
                        scope.bind(1, item);
                    } else {
                        scope.bind(0, item);
                    }
                    acc = self.evaluate_expr_with_context(body, &scope.ctx)?;
                }
                Ok(acc)
            }
            _ => Err(DbError::ExecutionError(format!(
                "Function {} does not support lambda arguments",
                name
            ))),
        }
    }
}

impl<'a> QueryExecutor<'a> {
    /// `MAP_VALUES(obj, (v, k) -> …)`, `MAP_KEYS(obj, (k, v) -> …)` and
    /// `FILTER_KEYS(obj, (k, v) -> …)`: the lambda's first parameter is what
    /// the function is named after, the optional second one the other half
    /// of the entry. A key that `MAP_KEYS` maps to null is dropped; two keys
    /// mapped to the same name keep the later value.
    fn evaluate_object_hof(
        &self,
        name: &str,
        evaluated_args: Vec<Value>,
        original_args: &[Expression],
        ctx: &Context,
    ) -> DbResult<Value> {
        let obj = match evaluated_args.into_iter().next() {
            Some(Value::Object(o)) => o,
            Some(Value::Null) => return Ok(Value::Null),
            Some(other) => {
                return Err(DbError::ExecutionError(format!(
                    "{} expects an object as first argument, got {}",
                    name,
                    super::builtins::misc::type_name(&other)
                )))
            }
            None => {
                return Err(DbError::ExecutionError(format!(
                    "{} requires an object and a lambda",
                    name
                )))
            }
        };
        let Some((params, body)) = original_args.iter().find_map(|arg| match arg {
            Expression::Lambda { params, body } => Some((params.as_slice(), body.as_ref())),
            _ => None,
        }) else {
            return Err(DbError::ExecutionError(format!(
                "{} requires a lambda argument",
                name
            )));
        };
        let mut scope = LambdaScope::new(self, params, body, ctx);
        let mut out = serde_json::Map::new();
        for (key, value) in obj {
            let key_value = Value::String(key.clone());
            match name {
                "MAP_VALUES" => {
                    scope.bind(0, value);
                    scope.bind(1, key_value);
                    out.insert(key, self.evaluate_expr_with_context(body, &scope.ctx)?);
                }
                "MAP_KEYS" => {
                    scope.bind(0, key_value);
                    scope.bind(1, value.clone());
                    let new_key = self.evaluate_expr_with_context(body, &scope.ctx)?;
                    if !new_key.is_null() {
                        out.insert(super::builtins::string::stringify(&new_key), value);
                    }
                }
                _ => {
                    scope.bind(0, key_value);
                    scope.bind(1, value.clone());
                    if to_bool(&self.evaluate_expr_with_context(body, &scope.ctx)?)
                        != (name == "OMIT_BY")
                    {
                        out.insert(key, value);
                    }
                }
            }
        }
        Ok(Value::Object(out))
    }
}

/// A parameter or a static path rooted at it. Keep the original field
/// boundaries so `x["a.b"]` still checks a literal dotted key before
/// trying nested fields, while `x.a.b` always looks up two fields.
#[derive(Clone)]
pub(super) enum Input<'a> {
    Item,
    Field(&'a str),
    Path(Vec<&'a str>),
    DottedPath(Vec<&'a str>),
}

impl<'a> Input<'a> {
    fn compile(param: &str, mut expr: &'a Expression) -> Option<Self> {
        let mut path = Vec::new();
        // Both access forms read null on a missing or non-object base.
        while let Expression::FieldAccess(base, field)
        | Expression::OptionalFieldAccess(base, field) = expr
        {
            if path.is_empty()
                && matches!(base.as_ref(), Expression::Variable(v) if v == param)
                && !field.contains('.')
            {
                return Some(Self::Field(field));
            }
            path.push(field.as_str());
            expr = base;
        }
        if !matches!(expr, Expression::Variable(v) if v == param) {
            return None;
        }
        if path.is_empty() {
            return Some(Self::Item);
        }
        path.reverse();
        // Inspect the static names once. Plain keys need only an object
        // lookup per row. Dotted keys retain get_field_ref's fallback.
        Some(if path.iter().any(|field| field.contains('.')) {
            Self::DottedPath(path)
        } else {
            Self::Path(path)
        })
    }

    pub(super) fn from_lambda(selector: &'a Expression) -> Option<Self> {
        let Expression::Lambda { params, body } = selector else {
            return None;
        };
        let [param] = params.as_slice() else {
            return None;
        };
        Self::compile(param, body)
    }

    #[inline]
    pub(super) fn read<'v>(&self, item: &'v Value) -> &'v Value {
        match self {
            Self::Item => item,
            Self::Field(field) => item.get(*field).unwrap_or(&Value::Null),
            Self::Path(fields) => fields
                .iter()
                .try_fold(item, |v, field| v.get(*field))
                .unwrap_or(&Value::Null),
            Self::DottedPath(fields) => fields
                .iter()
                .try_fold(item, |v, field| get_field_ref(v, field))
                .unwrap_or(&Value::Null),
        }
    }
}

/// Cache the operation and constant operand for the whole array. Use the ordinary
/// operator implementation so heterogeneous arrays keep SDBQL coercions.
enum LambdaPlan<'a> {
    Read(Input<'a>),
    Binary(Input<'a>, &'a BinaryOperator, &'a Value),
    Interpret(&'a Expression),
}

impl<'a> LambdaPlan<'a> {
    fn compile(
        exec: &'a QueryExecutor<'_>,
        params: &[String],
        body: &'a Expression,
        outer: &'a Context,
    ) -> Self {
        if let [param] = params {
            if let Some(input) = Input::compile(param, body) {
                return Self::Read(input);
            }
            if let Expression::BinaryOp { left, op, right } = body {
                use BinaryOperator::*;
                if matches!(
                    op,
                    Equal
                        | NotEqual
                        | LessThan
                        | LessThanOrEqual
                        | GreaterThan
                        | GreaterThanOrEqual
                        | Add
                        | Subtract
                        | Multiply
                        | Divide
                        | Modulus
                ) {
                    let rhs = match right.as_ref() {
                        Expression::Literal(value) => Some(value),
                        Expression::BindVariable(name) => exec.bind_vars.get(name),
                        Expression::Variable(name) if name != param => outer.get(name),
                        _ => None,
                    };
                    if let (Some(input), Some(value)) = (Input::compile(param, left), rhs) {
                        return Self::Binary(input, op, value);
                    }
                }
            }
        }
        Self::Interpret(body)
    }
}

/// The scratch context a lambda body runs in: its parameters, rebound per
/// element in place, plus the outer variables the body reads.
struct LambdaScope<'p> {
    ctx: Context,
    params: &'p [String],
    plan: LambdaPlan<'p>,
}

impl<'p> LambdaScope<'p> {
    fn new(
        exec: &'p QueryExecutor<'_>,
        params: &'p [String],
        body: &'p Expression,
        outer: &'p Context,
    ) -> Self {
        let ctx = match lambda_free_names(body) {
            None => outer.clone(),
            Some(names) => {
                let mut scope = Context::with_capacity_and_hasher(
                    names.len() + params.len(),
                    Default::default(),
                );
                for n in names {
                    if params.contains(&n) || scope.contains_key(&n) {
                        continue;
                    }
                    // Parameters are rebound below. Captures are read-only
                    // and can share even a large LET value with the caller.
                    if let Some(v) = outer.get_shared(&n) {
                        scope.insert_shared(n, Arc::clone(v));
                    }
                }
                scope
            }
        };
        Self {
            ctx,
            params,
            plan: LambdaPlan::compile(exec, params, body, outer),
        }
    }

    /// Bind parameter `i` (a no-op when the lambda has fewer parameters).
    fn bind(&mut self, i: usize, v: Value) {
        if let Some(p) = self.params.get(i) {
            match self.ctx.get_mut(p) {
                Some(slot) => *slot = v,
                None => {
                    self.ctx.insert(p.clone(), v);
                }
            }
        }
    }

    fn eval(&mut self, exec: &QueryExecutor<'_>, item: Value) -> DbResult<Value> {
        match self.plan {
            LambdaPlan::Read(Input::Item) => Ok(item),
            LambdaPlan::Read(ref input) => Ok(input.read(&item).clone()),
            LambdaPlan::Binary(ref input, op, rhs) => {
                evaluate_binary_op(input.read(&item), op, rhs)
            }
            LambdaPlan::Interpret(body) => {
                self.bind(0, item);
                exec.evaluate_expr_with_context(body, &self.ctx)
            }
        }
    }

    /// Keep the original item for filtering, grouping and sorting.
    fn eval_keep(&mut self, exec: &QueryExecutor<'_>, item: Value) -> DbResult<(Value, Value)> {
        let body = match self.plan {
            LambdaPlan::Read(ref input) => return Ok((input.read(&item).clone(), item)),
            LambdaPlan::Binary(ref input, op, rhs) => {
                return Ok((evaluate_binary_op(input.read(&item), op, rhs)?, item))
            }
            LambdaPlan::Interpret(body) => body,
        };
        let params = self.params;
        let Some(p) = params.first() else {
            return Ok((exec.evaluate_expr_with_context(body, &self.ctx)?, item));
        };
        self.bind(0, item);
        let result = exec.evaluate_expr_with_context(body, &self.ctx);
        let item = self
            .ctx
            .get_mut(p)
            .map(std::mem::take)
            .unwrap_or(Value::Null);
        Ok((result?, item))
    }
}

/// The outer names a lambda body reads (variables, and bind variables as
/// `@name`), or `None` when it may read the context in ways a name scan
/// cannot see — subqueries, window-function keys, `SEARCH_SCORE()`, dynamic
/// `APPLY` / `CALL` — and must get all of it.
fn lambda_free_names(body: &Expression) -> Option<Vec<String>> {
    fn walk(e: &Expression, out: &mut Vec<String>) -> bool {
        match e {
            Expression::Variable(n) => out.push(n.clone()),
            Expression::BindVariable(n) => out.push(format!("@{}", n)),
            Expression::Subquery(_) | Expression::WindowFunctionCall { .. } => return false,
            Expression::FunctionCall { name, .. }
                if ["SEARCH_SCORE", "APPLY", "CALL"]
                    .iter()
                    .any(|f| name.eq_ignore_ascii_case(f)) =>
            {
                return false
            }
            _ => {}
        }
        let mut ok = true;
        e.for_each_child(&mut |child| {
            if ok && !walk(child, out) {
                ok = false;
            }
        });
        ok
    }
    let mut out = Vec::new();
    walk(body, &mut out).then_some(out)
}

/// `base[key]`. A number indexes an array, counting from the end when
/// negative (`arr[-1]` is the last element), or reads the object key of the
/// same spelling; a string is a literal object key (`doc["a.b"]` does not
/// split on the dot). `Ok(None)` reads as null; a key of any other type is an
/// error (`null` reads as null).
fn element_of<'v>(base: &'v Value, key: &Value) -> DbResult<Option<&'v Value>> {
    match key {
        Value::String(k) => Ok(match base {
            Value::Object(o) => o.get(k.as_str()),
            _ => None,
        }),
        Value::Number(n) => match base {
            Value::Array(arr) => Ok(array_index(n)?
                .and_then(|i| super::builtins::array::resolve_position(i, arr.len()))
                .and_then(|i| arr.get(i))),
            Value::Object(o) => Ok(match n.as_i64() {
                Some(i) => o.get(&i.to_string()),
                None => o.get(&n.to_string()),
            }),
            _ => Ok(None),
        },
        Value::Null => Ok(None),
        other => Err(invalid_key(other)),
    }
}

fn invalid_key(key: &Value) -> DbError {
    DbError::ExecutionError(format!(
        "Dynamic field access requires a string or number, got: {key:?}"
    ))
}

/// Signed array index. Fractional indexes truncate. An unsigned integer
/// above i64::MAX is beyond the end of every array.
fn array_index(n: &serde_json::Number) -> DbResult<Option<i64>> {
    let i: i64 = match n.as_i64() {
        Some(i) => i,
        None if n.as_u64().is_some() => return Ok(None), // beyond any array
        None => {
            let f = n.as_f64().unwrap_or(0.0);
            if !f.is_finite() {
                return Err(DbError::ExecutionError(format!(
                    "Array index must be finite, got: {}",
                    f
                )));
            }
            f.trunc() as i64
        }
    };
    Ok(Some(i))
}

/// Errors that say the query is wrong, whatever the row: the messages of an
/// unknown function (`evaluate.rs`) and of a missing bind variable (above).
fn is_query_mistake(message: &str) -> bool {
    message.starts_with("Unknown function: ")
        || message.starts_with("Bind variable '@")
        // A misused GROUPING() is a mistake of the query, not a row that
        // fails its FILTER.
        || message.starts_with("GROUPING(")
}
