//! Stream simple array operations into the next consumer. Only infallible
//! reads, comparisons and slices qualify. A downstream search can stop
//! early, so never defer an error or side effect.
use super::super::{
    builtins::{
        array::{nth_index, resolve_position, search_result, ArraySlice, DistinctOutput},
        math::ArrayFold,
        misc::lookup_path,
    },
    datum::{CmpOp, Datum},
    membership::linear_position,
};
use super::{to_bool, Context, DbResult, Expression, Input, LambdaPlan, QueryExecutor, Value};
use std::borrow::Cow;

#[derive(Clone)]
enum Predicate<'a> {
    Truthy(Input<'a>),
    Compare(Input<'a>, CmpOp, &'a Value),
}

impl<'a> Predicate<'a> {
    fn compile(
        exec: &'a QueryExecutor<'_>,
        lambda: &'a Expression,
        ctx: &'a Context,
    ) -> Option<Self> {
        let Expression::Lambda { params, body } = lambda else {
            return None;
        };
        match LambdaPlan::compile(exec, params, body, ctx) {
            LambdaPlan::Read(input) => Some(Self::Truthy(input)),
            LambdaPlan::Binary(input, op, rhs) => {
                Some(Self::Compare(input, CmpOp::compile(op)?, rhs))
            }
            LambdaPlan::Interpret(_) => None,
        }
    }

    #[inline]
    fn test(&self, item: &Value) -> bool {
        match self {
            Self::Truthy(input) => to_bool(input.read(item)),
            Self::Compare(input, op, rhs) => {
                op.test(&Datum::Val(Cow::Borrowed(input.read(item))), rhs, false)
            }
        }
    }
}

#[derive(Clone)]
enum Step<'a> {
    Map(Input<'a>),
    Filter(Predicate<'a>),
    TakeWhile(Predicate<'a>),
    DropWhile(Predicate<'a>),
    Slice(ArraySlice),
    Pass,
}

/// Steps are collected from the outside in, then applied in source order.
/// Only the current row and one small plan per step are needed.
#[derive(Clone)]
pub(super) struct Pipeline<'a> {
    rows: std::slice::Iter<'a, Value>,
    steps: Vec<Step<'a>>,
}

/// The same array can be the first argument or the left side of a pipe.
fn array_call(expr: &Expression) -> Option<(&str, &Expression, &[Expression])> {
    match expr {
        Expression::FunctionCall { name, args } => {
            let (source, tail) = args.split_first()?;
            Some((name, source, tail))
        }
        Expression::Pipeline { left, right } => {
            let Expression::FunctionCall { name, args } = right.as_ref() else {
                return None;
            };
            Some((name, left, args))
        }
        _ => None,
    }
}

impl<'a> Pipeline<'a> {
    /// Also return the original array when a search can reuse its index.
    fn from_source(
        exec: &'a QueryExecutor<'_>,
        source: &'a Expression,
        ctx: &'a Context,
    ) -> Option<(Self, Option<&'a Value>)> {
        let resolved = exec.resolve_ref(source, ctx);
        let input = match resolved {
            Some(Value::Array(rows)) => Self {
                rows: rows.iter(),
                steps: Vec::new(),
            },
            Some(_) => return None,
            None => Self::compile(exec, source, ctx)?,
        };
        Some((input, resolved))
    }

    fn distinct(self, output: DistinctOutput, key_of: impl Fn(&'a Value) -> &'a Value) -> Value {
        if self.steps.is_empty() {
            output.apply(self.rows, key_of)
        } else {
            output.apply(self, key_of)
        }
    }

    pub(super) fn compile(
        exec: &'a QueryExecutor<'_>,
        mut expr: &'a Expression,
        ctx: &'a Context,
    ) -> Option<Self> {
        let mut steps = Vec::new();
        let mut has_slice = false;
        while let Some((name, source, args)) = array_call(expr) {
            let predicate = |arg| Predicate::compile(exec, arg, ctx);
            match (name, args) {
                ("MAP", [selector]) => steps.push(Step::Map(Input::from_lambda(selector)?)),
                ("FILTER", [test]) => steps.push(Step::Filter(predicate(test)?)),
                // Only direct calls currently accept both lambdas here.
                ("FILTER_MAP", [test, selector])
                    if matches!(expr, Expression::FunctionCall { .. }) =>
                {
                    steps.push(Step::Map(Input::from_lambda(selector)?));
                    steps.push(Step::Filter(predicate(test)?));
                }
                ("SLICE" | "TAKE" | "DROP" | "SKIP", [arg]) | ("SLICE", [arg, _]) => {
                    let start = exec.resolve_ref(arg, ctx)?;
                    let length = match args.get(1) {
                        Some(n) => Some(exec.resolve_ref(n, ctx)?),
                        None => None,
                    };
                    steps.push(Step::Slice(ArraySlice::new(name, start, length)));
                    has_slice = true;
                }
                ("TAKE_WHILE", [test]) => steps.push(Step::TakeWhile(predicate(test)?)),
                ("DROP_WHILE", [test]) => steps.push(Step::DropWhile(predicate(test)?)),
                _ => return None,
            }
            expr = source;
        }
        if steps.is_empty() {
            return None;
        }
        let mut rows = exec.resolve_ref(expr, ctx)?.as_array()?.as_slice();
        steps.reverse();
        if has_slice {
            // Before the first filter, offsets select a contiguous part
            // of the input even across projections. Trim it in place.
            let mut preserves_length = true;
            let mut needs_filtered_length = false;
            steps.retain(|step| match step {
                Step::Map(_) => true,
                Step::Slice(slice) if preserves_length => {
                    rows = &rows[slice.bounds(rows.len())];
                    false
                }
                Step::Slice(slice) => {
                    // Relative bounds need the length of the filtered
                    // input. Leave nested ones to ordinary evaluation.
                    needs_filtered_length |= slice.relative();
                    if slice.length == Some(0) {
                        rows = &[];
                    }
                    true
                }
                _ => {
                    preserves_length = false;
                    true
                }
            });
            if needs_filtered_length {
                return None;
            }
        }
        Some(Self {
            rows: rows.iter(),
            steps,
        })
    }
}

impl<'a> Iterator for Pipeline<'a> {
    type Item = &'a Value;

    fn count(mut self) -> usize {
        // Field projections cannot fail or change the length. In particular
        // MAP alone needs no iteration, nor does the suffix of DROP_WHILE.
        while matches!(self.steps.last(), Some(Step::Map(_))) {
            self.steps.pop();
        }
        match self.steps.as_slice() {
            [] => self.rows.len(),
            [Step::Filter(test)] => self.rows.filter(|row| test.test(row)).count(),
            // Count the common two-step forms without dispatching a
            // stateful iterator for every input row.
            [Step::Map(input), Step::Filter(test)] => {
                self.rows.filter(|row| test.test(input.read(row))).count()
            }
            [Step::Filter(first), Step::Filter(second)] => self
                .rows
                .filter(|row| first.test(row) && second.test(row))
                .count(),
            [Step::TakeWhile(test)] => self.rows.take_while(|row| test.test(row)).count(),
            [Step::DropWhile(test)] => {
                let n = self.rows.len();
                n - self.rows.take_while(|row| test.test(row)).count()
            }
            _ => self.fold(0, |n, _| n + 1),
        }
    }

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if let [Step::Filter(test)] = self.steps.as_slice() {
            return self.rows.find(|row| test.test(row));
        }
        self.advance(false)
    }
}

impl<'a> Pipeline<'a> {
    /// Evaluate only the row needed by a positional read. Stateless
    /// filters can search from either end. Prefix operations are ordered.
    pub(super) fn at(mut self, index: i64) -> Option<&'a Value> {
        let pos = resolve_position(index, self.rows.len())?;
        if pos >= self.rows.len() {
            return None;
        }
        if self.steps.iter().all(|s| matches!(s, Step::Map(_))) {
            self.rows = self.rows.as_slice()[pos..].iter();
            return self.next();
        }
        if index >= 0 {
            return self.nth(pos);
        }
        if self
            .steps
            .iter()
            .all(|s| matches!(s, Step::Map(_) | Step::Filter(_)))
        {
            let from_end = self.rows.len() - pos - 1;
            return std::iter::from_fn(|| self.advance(true)).nth(from_end);
        }
        if index == -1 {
            return self.last();
        }
        let pos = resolve_position(index, self.clone().count())?;
        self.nth(pos)
    }

    fn slice(mut self, slice: ArraySlice) -> Value {
        if self.steps.is_empty() {
            return Value::Array(self.rows.as_slice()[slice.bounds(self.rows.len())].to_vec());
        }
        if self.steps.iter().all(|s| matches!(s, Step::Map(_))) {
            self.rows = self.rows.as_slice()[slice.bounds(self.rows.len())].iter();
            return Value::Array(self.cloned().collect());
        }
        // A non-negative page only needs an upper bound. Never size a
        // buffer from an unchecked user-supplied offset or length.
        let len = if slice.relative() {
            self.clone().count()
        } else {
            self.rows.len()
        };
        let range = slice.bounds(len);
        Value::Array(self.skip(range.start).take(range.len()).cloned().collect())
    }

    #[inline]
    fn advance(&mut self, reverse: bool) -> Option<&'a Value> {
        'rows: while let Some(mut value) = if reverse {
            self.rows.next_back()
        } else {
            self.rows.next()
        } {
            for step in &mut self.steps {
                match step {
                    Step::Map(input) => value = input.read(value),
                    Step::Filter(test) if !test.test(value) => continue 'rows,
                    Step::TakeWhile(test) if !test.test(value) => {
                        self.rows = [].iter();
                        return None;
                    }
                    Step::Slice(slice) => {
                        if slice.start > 0 {
                            slice.start -= 1;
                            continue 'rows;
                        }
                        if let Some(left) = &mut slice.length {
                            *left -= 1;
                            if *left == 0 {
                                // This row must still reach the later steps,
                                // even if they end up rejecting it.
                                self.rows = [].iter();
                            }
                        } else {
                            *step = Step::Pass;
                        }
                    }
                    Step::DropWhile(test) => {
                        if test.test(value) {
                            continue 'rows;
                        }
                        *step = Step::Pass;
                    }
                    _ => {}
                }
            }
            return Some(value);
        }
        None
    }
}

impl QueryExecutor<'_> {
    /// Discard ordering and output copies only when the outer call
    /// counts an array. A scalar COUNT_DISTINCT_BY still needs LENGTH's
    /// ordinary scalar handling.
    pub(in crate::sdbql::executor) fn borrowed_distinct(
        &self,
        name: &str,
        source: &Expression,
        args: &[Expression],
        ctx: &Context,
        length: bool,
    ) -> Option<Value> {
        let output = match (name, args) {
            ("UNIQUE", []) | ("DISTINCT_BY" | "ARRAY_UNIQUE_BY", [_]) => DistinctOutput::Values,
            ("SORTED_UNIQUE", []) => DistinctOutput::Sorted,
            ("COUNT_DISTINCT_BY", [_]) if !length => DistinctOutput::Count,
            _ => return None,
        };
        let output = if length {
            DistinctOutput::Count
        } else {
            output
        };
        let (input, _) = Pipeline::from_source(self, source, ctx)?;
        if let [selector] = args {
            if let Some(key) = Input::from_lambda(selector) {
                return Some(input.distinct(output, |row| key.read(row)));
            }
            let path = self.resolve_ref(selector, ctx)?.as_str()?;
            return Some(
                input.distinct(output, |row| lookup_path(row, path).unwrap_or(&Value::Null)),
            );
        }
        if let [Step::Map(field)] = input.steps.as_slice() {
            return Some(output.apply(input.rows.map(|row| field.read(row)), |v| v));
        }
        Some(input.distinct(output, |v| v))
    }

    pub(in crate::sdbql::executor) fn borrowed_array_length(
        &self,
        expr: &Expression,
        ctx: &Context,
    ) -> Option<DbResult<Value>> {
        if let Some(pipeline) = Pipeline::compile(self, expr, ctx) {
            return Some(Ok(Value::from(pipeline.count())));
        }
        let (name, source, args) = array_call(expr)?;
        if let Some(count) = self.borrowed_distinct(name, source, args, ctx, true) {
            return Some(Ok(count));
        }
        // Preserve pipeline validation for multiple lambdas.
        if matches!(expr, Expression::Pipeline { .. }) && args.len() != 1 {
            return None;
        }
        self.borrowed_array_lambda(name, source, args, ctx, true)
    }

    pub(in crate::sdbql::executor) fn select_array(
        &self,
        name: &str,
        source: &Expression,
        args: &[Expression],
        ctx: &Context,
    ) -> Option<DbResult<Value>> {
        if !matches!(
            (name, args),
            ("FIRST" | "LAST", [])
                | ("NTH" | "TAKE" | "DROP" | "SKIP" | "SLICE", [_])
                | ("SLICE" | "POSITION", [_, _])
                | ("POSITION" | "INDEX_OF", [_])
                | ("CONTAINS" | "CONTAINS_ARRAY", [_, ..])
        ) || args.iter().any(|a| matches!(a, Expression::Lambda { .. }))
        {
            return None;
        }
        // Only a top-level consumption: keep memoization for correlated
        // loops, and never reorder evaluation of computed slice bounds.
        if ctx.is_empty() && matches!(name, "SLICE" | "TAKE" | "DROP" | "SKIP") {
            if let Expression::Subquery(q) = source {
                let start = self.resolve_ref(&args[0], ctx)?;
                let length = if args.len() == 2 {
                    Some(self.resolve_ref(&args[1], ctx)?)
                } else {
                    None
                };
                let slice = ArraySlice::new(name, start, length);
                if let Some(result) = self.sorted_array(q, ctx, Some(slice)).transpose() {
                    self.caches.count_subquery_run();
                    return Some(result.map(Value::Array));
                }
            }
        }
        let (input, resolved) = Pipeline::from_source(self, source, ctx)?;
        // Computed arguments may fail. Evaluate them once, in source order,
        // even on empty input. Only infallible upstream steps were deferred.
        Some(self.with_borrowed_args(args, ctx, |values| {
            let index = match name {
                "FIRST" => 0,
                "LAST" => -1,
                "NTH" => nth_index(&values[0])?,
                "INDEX_OF" | "POSITION" | "CONTAINS" | "CONTAINS_ARRAY" => {
                    let needle = &values[0];
                    // Only the original array owns reusable positions. An
                    // offset, filter or projection changes the search space.
                    let position = if let Some(value @ Value::Array(rows)) = resolved {
                        match self.shared_probes(source, ctx, value) {
                            Some(probes) => probes.position(rows, needle),
                            None => linear_position(rows.iter(), needle),
                        }
                    } else if let [Step::Map(field)] = input.steps.as_slice() {
                        linear_position(input.rows.map(|row| field.read(row)), needle)
                    } else {
                        linear_position(input, needle)
                    };
                    return Ok(search_result(
                        name,
                        position,
                        values.get(1).map(AsRef::as_ref),
                    ));
                }
                _ => {
                    let slice = ArraySlice::new(name, &values[0], values.get(1).map(AsRef::as_ref));
                    return Ok(input.slice(slice));
                }
            };
            Ok(input.at(index).cloned().unwrap_or(Value::Null))
        }))
    }

    pub(in crate::sdbql::executor) fn pipeline_fold(
        &self,
        name: &str,
        source: &Expression,
        ctx: &Context,
    ) -> Option<Value> {
        let fold = ArrayFold::from_name(name)?;
        let pipeline = Pipeline::compile(self, source, ctx)?;
        if let [Step::Map(input)] = pipeline.steps.as_slice() {
            return Some(fold.apply(pipeline.rows.map(|row| input.read(row))));
        }
        Some(fold.apply(pipeline))
    }
}
