//! Stream simple array operations into the next consumer. Only infallible
//! reads and comparisons qualify. A downstream FIND may stop before the
//! previous step would have finished, so never defer an error or side effect.
use super::super::{
    builtins::math::ArrayFold,
    datum::{CmpOp, Datum},
};
use super::{to_bool, Context, Expression, Input, LambdaPlan, QueryExecutor, Value};
use std::borrow::Cow;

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

enum Step<'a> {
    Map(Input<'a>),
    Filter(Predicate<'a>),
    TakeWhile(Predicate<'a>),
    DropWhile(Predicate<'a>),
    Pass,
}

/// Steps are collected from the outside in, then applied in source order.
/// Only the current row and one small plan per step are needed.
pub(super) struct Pipeline<'a> {
    rows: std::slice::Iter<'a, Value>,
    steps: Vec<Step<'a>>,
}

impl<'a> Pipeline<'a> {
    pub(super) fn compile(
        exec: &'a QueryExecutor<'_>,
        mut expr: &'a Expression,
        ctx: &'a Context,
    ) -> Option<Self> {
        let mut steps = Vec::new();
        loop {
            let (name, source, args) = match expr {
                Expression::FunctionCall { name, args } => {
                    let (source, tail) = args.split_first()?;
                    (name.as_str(), source, tail)
                }
                Expression::Pipeline { left, right } => {
                    let Expression::FunctionCall { name, args } = right.as_ref() else {
                        return None;
                    };
                    // A pipeline currently accepts one lambda at this point.
                    if args.len() != 1 {
                        return None;
                    }
                    (name.as_str(), left.as_ref(), args.as_slice())
                }
                _ => break,
            };
            let predicate = |arg| Predicate::compile(exec, arg, ctx);
            match (name, args) {
                ("MAP", [selector]) => steps.push(Step::Map(Input::from_lambda(selector)?)),
                ("FILTER", [test]) => steps.push(Step::Filter(predicate(test)?)),
                ("FILTER_MAP", [test, selector]) => {
                    steps.push(Step::Map(Input::from_lambda(selector)?));
                    steps.push(Step::Filter(predicate(test)?));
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
        let rows = exec.resolve_ref(expr, ctx)?.as_array()?.iter();
        steps.reverse();
        Some(Self { rows, steps })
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
        'rows: for mut value in self.rows.by_ref() {
            for step in &mut self.steps {
                match step {
                    Step::Map(input) => value = input.read(value),
                    Step::Filter(test) if !test.test(value) => continue 'rows,
                    Step::TakeWhile(test) if !test.test(value) => {
                        self.rows = [].iter();
                        return None;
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
