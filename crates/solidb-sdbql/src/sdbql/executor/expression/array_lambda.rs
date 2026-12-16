//! Single-pass array lambdas. Borrow immutable inputs and move items from
//! computed arrays. Only the rows that reach a lambda need to be evaluated.
use super::pipeline::Pipeline;
use super::{
    evaluate_binary_op, to_bool, Context, DbResult, Expression, LambdaPlan, LambdaScope,
    QueryExecutor, Value,
};
use std::borrow::Cow;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum ArrayOp {
    Find,
    FindIndex,
    All,
    Any,
    None,
    TakeWhile,
    DropWhile,
    Filter,
    FilterMap,
    Map,
    FlatMap,
}

impl ArrayOp {
    pub(super) fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "FIND" | "FIND_FIRST" => Self::Find,
            "FIND_INDEX" => Self::FindIndex,
            "ALL" | "EVERY" => Self::All,
            "ANY" | "SOME" => Self::Any,
            "NONE" => Self::None,
            "TAKE_WHILE" => Self::TakeWhile,
            "DROP_WHILE" => Self::DropWhile,
            "FILTER" => Self::Filter,
            "FILTER_MAP" => Self::FilterMap,
            "MAP" => Self::Map,
            "FLAT_MAP" => Self::FlatMap,
            _ => return None,
        })
    }

    fn returns_array(self) -> bool {
        matches!(
            self,
            Self::TakeWhile
                | Self::DropWhile
                | Self::Filter
                | Self::FilterMap
                | Self::Map
                | Self::FlatMap
        )
    }

    pub(super) fn run<'v>(
        self,
        exec: &QueryExecutor<'_>,
        mut items: impl Iterator<Item = Cow<'v, Value>>,
        mut scope: LambdaScope<'_>,
        mut mapper: Option<LambdaScope<'_>>,
        length: bool,
    ) -> DbResult<Value> {
        // A direct read always produces exactly one value, even for
        // missing fields. Other mappers can fail and must still run.
        if length && self == Self::Map && matches!(scope.plan, LambdaPlan::Read(_)) {
            return Ok(Value::from(items.count()));
        }
        let mut out = if length {
            Output::Length(0)
        } else {
            Output::Values(if self == Self::Map {
                Vec::with_capacity(items.size_hint().0)
            } else {
                Vec::new()
            })
        };
        match self {
            Self::Find | Self::FindIndex => {
                for (at, item) in items.enumerate() {
                    let (hit, item) = scope.test(exec, item)?;
                    if hit {
                        return Ok(if self == Self::Find {
                            item.into_owned()
                        } else {
                            Value::from(at)
                        });
                    }
                }
                return Ok(if self == Self::Find {
                    Value::Null
                } else {
                    Value::from(-1)
                });
            }
            Self::Any | Self::None | Self::All => {
                for item in items {
                    let (hit, _) = scope.test(exec, item)?;
                    if self == Self::All {
                        if !hit {
                            return Ok(Value::Bool(false));
                        }
                    } else if hit {
                        return Ok(Value::Bool(self == Self::Any));
                    }
                }
                return Ok(Value::Bool(self != Self::Any));
            }
            Self::Map | Self::FlatMap => {
                for item in items {
                    let mapped = scope.project(exec, item)?;
                    if self == Self::FlatMap {
                        out.flatten(mapped);
                    } else {
                        out.push(mapped);
                    }
                }
            }
            Self::Filter | Self::FilterMap => {
                for item in items {
                    let (keep, item) = scope.test(exec, item)?;
                    if keep {
                        out.push(match &mut mapper {
                            Some(map) => map.project(exec, item)?,
                            None => item,
                        });
                    }
                }
            }
            Self::TakeWhile | Self::DropWhile => {
                for item in items.by_ref() {
                    let (keep, item) = scope.test(exec, item)?;
                    if !keep {
                        if self == Self::DropWhile {
                            out.push(item);
                            match &mut out {
                                Output::Length(n) => *n += items.count(),
                                Output::Values(rows) => rows.extend(items.map(Cow::into_owned)),
                            }
                        }
                        break;
                    }
                    if self == Self::TakeWhile {
                        out.push(item);
                    }
                }
            }
        }
        Ok(match out {
            Output::Values(v) => Value::Array(v),
            Output::Length(n) => Value::from(n),
        })
    }
}

enum Output {
    Values(Vec<Value>),
    Length(usize),
}

impl Output {
    fn push(&mut self, value: Cow<'_, Value>) {
        match self {
            Self::Length(n) => *n += 1,
            Self::Values(out) => out.push(value.into_owned()),
        }
    }

    fn flatten(&mut self, value: Cow<'_, Value>) {
        match value {
            Cow::Borrowed(Value::Array(a)) => match self {
                Self::Length(n) => *n += a.len(),
                Self::Values(out) => out.extend_from_slice(a),
            },
            Cow::Owned(Value::Array(a)) => match self {
                Self::Length(n) => *n += a.len(),
                Self::Values(out) => out.extend(a),
            },
            other => self.push(other),
        }
    }
}

impl LambdaScope<'_> {
    /// Return the row as well, so an interpreted predicate can hand its
    /// parameter back to FILTER or FIND without a second copy.
    fn test<'v>(
        &mut self,
        exec: &QueryExecutor<'_>,
        item: Cow<'v, Value>,
    ) -> DbResult<(bool, Cow<'v, Value>)> {
        let keep = match self.plan {
            LambdaPlan::Read(ref input) => to_bool(input.read(&item)),
            LambdaPlan::Binary(ref input, op, rhs) => {
                to_bool(&evaluate_binary_op(input.read(&item), op, rhs)?)
            }
            LambdaPlan::Interpret(_) => {
                let (keep, item) = self.eval_keep(exec, item.into_owned())?;
                return Ok((to_bool(&keep), Cow::Owned(item)));
            }
        };
        Ok((keep, item))
    }

    fn project<'v>(
        &mut self,
        exec: &QueryExecutor<'_>,
        item: Cow<'v, Value>,
    ) -> DbResult<Cow<'v, Value>> {
        if let Cow::Borrowed(row) = item {
            match self.plan {
                LambdaPlan::Read(ref input) => return Ok(Cow::Borrowed(input.read(row))),
                LambdaPlan::Binary(ref input, op, rhs) => {
                    return evaluate_binary_op(input.read(row), op, rhs).map(Cow::Owned)
                }
                LambdaPlan::Interpret(_) => {}
            }
        }
        self.eval(exec, item.into_owned()).map(Cow::Owned)
    }
}

impl QueryExecutor<'_> {
    /// Handle both LENGTH(FILTER(...)) and a pipeline ending in COUNT().
    pub(in crate::sdbql::executor) fn borrowed_lambda_length(
        &self,
        expr: &Expression,
        ctx: &Context,
    ) -> Option<DbResult<Value>> {
        if let Some(pipeline) = Pipeline::compile(self, expr, ctx) {
            return Some(Ok(Value::from(pipeline.count())));
        }
        match expr {
            Expression::FunctionCall { name, args } => {
                let (source, tail) = args.split_first()?;
                self.borrowed_array_lambda(name, source, tail, ctx, true)
            }
            Expression::Pipeline { left, right } => {
                let Expression::FunctionCall { name, args } = right.as_ref() else {
                    return None;
                };
                // Preserve pipeline validation for multiple lambdas.
                if args.len() != 1 {
                    return None;
                }
                self.borrowed_array_lambda(name, left, args, ctx, true)
            }
            _ => None,
        }
    }

    /// Borrow an existing array, or stream simple preceding steps into this
    /// final lambda. Fall back before evaluating any unsupported expression.
    pub(in crate::sdbql::executor) fn borrowed_array_lambda(
        &self,
        name: &str,
        source: &Expression,
        args: &[Expression],
        ctx: &Context,
        length: bool,
    ) -> Option<DbResult<Value>> {
        let op = ArrayOp::from_name(name)?;
        if length && !op.returns_array() {
            return None;
        }
        let [first, rest @ ..] = args else {
            return None;
        };
        let Expression::Lambda { params, body } = first else {
            return None;
        };
        let rows = self.resolve_ref(source, ctx);
        let pipeline = match rows {
            Some(Value::Array(_)) => None,
            Some(_) => return None,
            None => Some(Pipeline::compile(self, source, ctx)?),
        };
        let mapper = match (op, rest) {
            (ArrayOp::FilterMap, [Expression::Lambda { params, body }]) => {
                Some(LambdaScope::new(self, params, body, ctx))
            }
            (ArrayOp::FilterMap, _) => return None,
            (_, []) => None,
            _ => return None,
        };
        let scope = LambdaScope::new(self, params, body, ctx);
        if let Some(pipeline) = pipeline {
            return Some(op.run(self, pipeline.map(Cow::Borrowed), scope, mapper, length));
        }
        let rows = rows?.as_array()?;
        Some(op.run(self, rows.iter().map(Cow::Borrowed), scope, mapper, length))
    }
}
