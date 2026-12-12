//! Expressions and conditions.
//!
//! SQL and SDBQL disagree on `NULL`. In SDBQL `null` is a value: it equals
//! `null`, it is smaller than everything, and arithmetic reads it as `0`.
//! In SQL a comparison with `NULL` is unknown, which a WHERE treats as
//! false, and arithmetic on `NULL` is `NULL`. The translation adds the
//! tests that keep the SQL meaning: `age < 18` becomes
//! `(doc.age != null AND doc.age < 18)`, and `NOT` is pushed down to the
//! comparisons, so that `NOT (age < 18)` leaves out the rows without an
//! age as well.

use crate::scope::{string_literal, Shape, Tx};
use crate::{err, unsupported, DbResult, Translator};
use sqlparser::ast::{
    AccessExpr, BinaryOperator, CaseWhen, DataType, Expr, Ident, InTarget, Query, Subscript,
    UnaryOperator, Value, ValueWithSpan,
};

/// A comparison operator, after `NOT` has been folded into it.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Cmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Cmp {
    fn from_op(op: &BinaryOperator) -> Option<Cmp> {
        Some(match op {
            BinaryOperator::Eq => Cmp::Eq,
            BinaryOperator::NotEq => Cmp::Ne,
            BinaryOperator::Lt => Cmp::Lt,
            BinaryOperator::LtEq => Cmp::Le,
            BinaryOperator::Gt => Cmp::Gt,
            BinaryOperator::GtEq => Cmp::Ge,
            _ => return None,
        })
    }
    fn negate(self) -> Cmp {
        match self {
            Cmp::Eq => Cmp::Ne,
            Cmp::Ne => Cmp::Eq,
            Cmp::Lt => Cmp::Ge,
            Cmp::Ge => Cmp::Lt,
            Cmp::Gt => Cmp::Le,
            Cmp::Le => Cmp::Gt,
        }
    }
    fn text(self) -> &'static str {
        match self {
            Cmp::Eq => "==",
            Cmp::Ne => "!=",
            Cmp::Lt => "<",
            Cmp::Le => "<=",
            Cmp::Gt => ">",
            Cmp::Ge => ">=",
        }
    }
}

/// `left op right`, false when SQL would find it unknown.
///
/// In SDBQL `null` is below every value and equal to itself, so a side
/// that can be null needs a test only where that order would make the
/// comparison true: on the left of `<`, on the right of `>`, on either
/// side of `!=`, on both sides of `==`.
pub(crate) fn compare(op: Cmp, left: &Tx, right: &Tx) -> Tx {
    let core = format!("{} {} {}", left.s, op.text(), right.s);
    let mut guards: Vec<String> = Vec::new();
    let mut guard = |side: &Tx| {
        if side.may_be_null() {
            guards.push(format!("{} != null", side.s));
        }
    };
    match op {
        Cmp::Eq => {
            if left.may_be_null() && right.may_be_null() {
                guard(left);
            }
        }
        Cmp::Ne => {
            guard(left);
            guard(right);
        }
        Cmp::Lt | Cmp::Le => guard(left),
        Cmp::Gt | Cmp::Ge => guard(right),
    }
    let heavy = left.heavy || right.heavy;
    if guards.is_empty() {
        Tx::nonnull(format!("({core})")).heavy(heavy)
    } else {
        guards.push(core);
        Tx::nonnull(format!("({})", guards.join(" AND "))).heavy(heavy)
    }
}

/// `(x == null ? null : f(x))`: a function that SQL calls with NULL gives
/// NULL, where its SDBQL counterpart may give 0 or "".
pub(crate) fn strict(x: &Tx, f: impl FnOnce(&str) -> String) -> Tx {
    let body = f(&x.s);
    if x.may_be_null() {
        Tx::new(format!("({} == null ? null : {body})", x.s)).heavy(x.heavy)
    } else {
        Tx::new(body).heavy(x.heavy)
    }
}

/// The longest SDBQL text one expression may translate to. NULL in, NULL
/// out repeats each operand's text in its test (`x == null ? null : (x +
/// y)`), so a chain of operators doubles it at every level: a fuzzed 953
/// bytes of SQL grew past 4 GB (v3.7.0 release run). Checked at every
/// level, the text built stays within twice this before the refusal.
const MAX_EXPR_TEXT: usize = 1 << 20;

fn bounded(tx: Tx) -> DbResult<Tx> {
    if tx.s.len() > MAX_EXPR_TEXT {
        return Err(err(
            "the expression is too complex to translate: its SDBQL would pass 1 MiB",
        ));
    }
    Ok(tx)
}

/// `a op b` with NULL in, NULL out.
pub(crate) fn null_propagating(parts: &[&Tx], core: String) -> Tx {
    let checks: Vec<String> = parts
        .iter()
        .filter(|p| p.may_be_null())
        .map(|p| format!("{} == null", p.s))
        .collect();
    let heavy = parts.iter().any(|p| p.heavy);
    if checks.is_empty() {
        let nonnull = parts.iter().all(|p| p.nonnull);
        Tx {
            s: core,
            nonnull,
            heavy,
        }
    } else {
        let test = if checks.len() == 1 {
            checks[0].clone()
        } else {
            format!("({})", checks.join(" OR "))
        };
        Tx::new(format!("({test} ? null : {core})")).heavy(heavy)
    }
}

impl Translator {
    /// An expression whose value is used.
    pub fn expr(&mut self, e: &Expr) -> DbResult<Tx> {
        if let Some(found) = self.grouped_lookup(e)? {
            return Ok(found);
        }
        bounded(self.expr_inner(e)?)
    }

    fn expr_inner(&mut self, e: &Expr) -> DbResult<Tx> {
        match e {
            Expr::Identifier(id) => self.identifier(id),
            Expr::CompoundIdentifier(ids) => self.column(ids),
            Expr::CompoundFieldAccess { root, access_chain } => {
                let mut tx = self.expr(root)?;
                // A number before `.field` would read as its decimal point
                // (`33333.x`): the root goes in parentheses.
                if tx
                    .s
                    .starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '.')
                {
                    tx = tx.with(format!("({})", tx.s));
                }
                for access in access_chain {
                    tx = self.access(tx, access)?;
                }
                Ok(tx)
            }
            Expr::Value(v) => self.literal(v),
            Expr::Nested(inner) => self.expr(inner),
            Expr::TypedString(ts) => {
                let s = string_value(&ts.value.value)
                    .ok_or_else(|| unsupported(format!("the literal `{e}`")))?;
                Ok(Tx::nonnull(string_literal(&s)))
            }
            Expr::UnaryOp { op, expr } => match op {
                UnaryOperator::Plus => self.expr(expr),
                UnaryOperator::Minus => {
                    if let Expr::Value(ValueWithSpan {
                        value: Value::Number(n, _),
                        ..
                    }) = expr.as_ref()
                    {
                        return Ok(Tx::nonnull(format!("-{}", number_text(n)?)));
                    }
                    let x = self.expr(expr)?;
                    // `--` starts a comment in SDBQL: `- -7` must not
                    // become `--7`, which comments out the rest of the line.
                    let gap = if x.s.starts_with('-') { " " } else { "" };
                    Ok(null_propagating(&[&x], format!("(-{gap}{})", x.s)))
                }
                UnaryOperator::Not => self.cond(e, false),
                _ => Err(unsupported(format!("the operator `{op}`"))),
            },
            Expr::BinaryOp { left, op, right } => self.binary(e, left, op, right),
            Expr::IsNull(_)
            | Expr::IsNotNull(_)
            | Expr::IsTrue(_)
            | Expr::IsNotTrue(_)
            | Expr::IsFalse(_)
            | Expr::IsNotFalse(_)
            | Expr::IsUnknown(_)
            | Expr::IsNotUnknown(_)
            | Expr::IsDistinctFrom(..)
            | Expr::IsNotDistinctFrom(..)
            | Expr::In { .. }
            | Expr::Between { .. }
            | Expr::Like { .. }
            | Expr::ILike { .. }
            | Expr::RLike { .. }
            | Expr::SimilarTo { .. }
            | Expr::Exists { .. }
            | Expr::AnyOp { .. }
            | Expr::AllOp { .. } => self.cond(e, false),
            Expr::Case {
                operand,
                conditions,
                else_result,
                ..
            } => self.case(operand.as_deref(), conditions, else_result.as_deref()),
            Expr::Cast {
                expr, data_type, ..
            } => self.cast(expr, data_type),
            Expr::Extract { field, expr, .. } => self.extract(&field.to_string(), expr),
            Expr::Ceil { expr, field } | Expr::Floor { expr, field } => {
                let name = if matches!(e, Expr::Ceil { .. }) {
                    "CEIL"
                } else {
                    "FLOOR"
                };
                if !matches!(
                    field,
                    sqlparser::ast::CeilFloorKind::DateTimeField(
                        sqlparser::ast::DateTimeField::NoDateTime
                    )
                ) {
                    return Err(unsupported(format!("`{e}`")));
                }
                let x = self.expr(expr)?;
                Ok(x.with(format!("{name}({})", x.s)))
            }
            Expr::Position { expr, r#in } => {
                let needle = self.expr(expr)?;
                let text = self.expr(r#in)?;
                Ok(self.position(&text, &needle))
            }
            Expr::Substring {
                expr,
                substring_from,
                substring_for,
                ..
            } => {
                let text = self.expr(expr)?;
                let from = substring_from.as_deref();
                let length = substring_for.as_deref();
                self.substring(&text, from, length)
            }
            Expr::Trim {
                expr,
                trim_where,
                trim_what,
                trim_characters,
            } => self.trim(
                expr,
                trim_where.as_ref(),
                trim_what.as_deref(),
                trim_characters.as_deref(),
            ),
            Expr::Function(f) => self.function(f),
            Expr::Subquery(q) => {
                let sub = self.subquery(q, Shape::Scalar)?;
                Ok(Tx::new(format!("FIRST({})", sub.s)).heavy(true))
            }
            Expr::Array(array) => {
                let mut items = Vec::new();
                let mut heavy = false;
                for item in &array.elem {
                    let tx = self.expr(item)?;
                    heavy |= tx.heavy;
                    items.push(tx.s);
                }
                Ok(Tx::nonnull(format!("[{}]", items.join(", "))).heavy(heavy))
            }
            Expr::Interval(_) => Err(err(
                "an INTERVAL is only read after + or - and a date: `d + INTERVAL '2 days'`",
            )),
            Expr::Tuple(_) => Err(unsupported(format!(
                "the row value `{e}` outside of an IN list"
            ))),
            other => Err(unsupported(format!("`{other}`"))),
        }
    }

    /// A bare name: a column, or `@name`, a bind parameter.
    fn identifier(&mut self, id: &Ident) -> DbResult<Tx> {
        if id.quote_style.is_none() {
            if let Some(name) = id.value.strip_prefix('@') {
                return bind_param(name);
            }
        }
        self.column(std::slice::from_ref(id))
    }

    /// `x.field`, `x[1]` (SQL arrays count from 1).
    fn access(&mut self, base: Tx, access: &AccessExpr) -> DbResult<Tx> {
        match access {
            AccessExpr::Dot(Expr::Identifier(field)) => Ok(base.with(format!(
                "{}{}",
                base.s,
                crate::scope::field_access(&field.value)?
            ))),
            AccessExpr::Subscript(Subscript::Index { index }) => {
                let at = match index {
                    Expr::Value(ValueWithSpan {
                        value: Value::Number(n, _),
                        ..
                    }) => {
                        let n: i64 = n.parse().map_err(|_| {
                            err(format!("the array index {n} is not a whole number"))
                        })?;
                        (n - 1).to_string()
                    }
                    Expr::Value(ValueWithSpan {
                        value: Value::SingleQuotedString(key),
                        ..
                    }) => string_literal(key),
                    other => {
                        let i = self.expr(other)?;
                        format!("{} - 1", i.s)
                    }
                };
                Ok(base.with(format!("{}[{at}]", base.s)))
            }
            other => Err(unsupported(format!("the access `{other}`"))),
        }
    }

    pub fn literal(&mut self, v: &ValueWithSpan) -> DbResult<Tx> {
        match &v.value {
            Value::Number(n, _) => Ok(Tx::nonnull(number_text(n)?)),
            Value::Boolean(b) => Ok(Tx::nonnull(b.to_string())),
            Value::Null => Ok(Tx::new("null")),
            Value::Placeholder(p) => self.placeholder(p, v),
            other => match string_value(other) {
                Some(s) => Ok(Tx::nonnull(string_literal(&s))),
                None => Err(unsupported(format!("the literal {other}"))),
            },
        }
    }

    fn placeholder(&mut self, p: &str, v: &ValueWithSpan) -> DbResult<Tx> {
        if p == "?" {
            let at = (v.span.start.line, v.span.start.column);
            let n = self
                .positional
                .get(&at)
                .copied()
                .ok_or_else(|| err("internal: a ? placeholder was not numbered"))?;
            return Ok(Tx::new(format!("@p{n}")));
        }
        if let Some(n) = p.strip_prefix('$').or_else(|| p.strip_prefix('?')) {
            if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
                return Ok(Tx::new(format!("@p{n}")));
            }
        }
        if let Some(name) = p.strip_prefix(':').or_else(|| p.strip_prefix('@')) {
            return bind_param(name);
        }
        Err(unsupported(format!("the parameter {p}")))
    }

    fn binary(&mut self, e: &Expr, left: &Expr, op: &BinaryOperator, right: &Expr) -> DbResult<Tx> {
        match op {
            BinaryOperator::Plus | BinaryOperator::Minus => {
                if let Expr::Interval(interval) = right {
                    let date = self.expr(left)?;
                    return self.interval_arith(&date, interval, *op == BinaryOperator::Minus);
                }
                self.arith(left, op, right)
            }
            BinaryOperator::Multiply | BinaryOperator::Divide | BinaryOperator::Modulo => {
                self.arith(left, op, right)
            }
            BinaryOperator::StringConcat => {
                let a = self.expr(left)?;
                let b = self.expr(right)?;
                let core = format!("CONCAT({}, {})", a.s, b.s);
                Ok(null_propagating(&[&a, &b], core))
            }
            BinaryOperator::Arrow | BinaryOperator::LongArrow => {
                let base = self.expr(left)?;
                let key = match right {
                    Expr::Value(ValueWithSpan {
                        value: Value::Number(n, _),
                        ..
                    }) => number_text(n)?,
                    other => self.expr(other)?.s,
                };
                let value = format!("{}[{key}]", base.s);
                if *op == BinaryOperator::LongArrow {
                    // `->>` gives text, as in PostgreSQL.
                    Ok(Tx::new(format!(
                        "({value} == null ? null : (IS_STRING({value}) ? {value} : JSON_STRINGIFY({value})))"
                    ))
                    .heavy(base.heavy))
                } else {
                    Ok(base.with(value))
                }
            }
            _ => self.cond(e, false),
        }
    }

    fn arith(&mut self, left: &Expr, op: &BinaryOperator, right: &Expr) -> DbResult<Tx> {
        let a = self.expr(left)?;
        let b = self.expr(right)?;
        let core = format!("({} {op} {})", a.s, b.s);
        Ok(null_propagating(&[&a, &b], core))
    }

    /// `d + INTERVAL '3 days'`.
    fn interval_arith(
        &mut self,
        date: &Tx,
        interval: &sqlparser::ast::Interval,
        minus: bool,
    ) -> DbResult<Tx> {
        let raw = match interval.value.as_ref() {
            Expr::Value(v) => string_value(&v.value)
                .or_else(|| match &v.value {
                    Value::Number(n, _) => Some(n.clone()),
                    _ => None,
                })
                .ok_or_else(|| unsupported(format!("the interval {}", interval.value)))?,
            other => return Err(unsupported(format!("the interval {other}"))),
        };
        let mut words: Vec<String> = raw.split_whitespace().map(str::to_string).collect();
        if let Some(field) = &interval.leading_field {
            words.push(field.to_string());
        }
        let (amount, unit) = match words.as_slice() {
            [amount, unit] => (amount.clone(), unit.to_ascii_lowercase()),
            _ => {
                return Err(err(format!(
                    "the interval '{raw}' is read as one amount and one unit, as in '3 days'"
                )))
            }
        };
        let amount: f64 = amount
            .parse()
            .map_err(|_| err(format!("the interval amount '{amount}' is not a number")))?;
        let unit = unit.trim_end_matches('s');
        let unit = match unit {
            "year" | "month" | "week" | "day" | "hour" | "minute" | "second" => unit,
            "millisecond" | "msec" => "millisecond",
            other => return Err(unsupported(format!("the interval unit '{other}'"))),
        };
        let function = if minus { "DATE_SUBTRACT" } else { "DATE_ADD" };
        Ok(strict(date, |d| {
            format!("{function}({d}, {amount}, \"{unit}\")")
        }))
    }

    /// A condition, `negated` when a NOT surrounds it. Never true where SQL
    /// would find it unknown.
    pub fn cond(&mut self, e: &Expr, negated: bool) -> DbResult<Tx> {
        if let Some(found) = self.grouped_lookup(e)? {
            return Ok(truth(found, negated));
        }
        bounded(self.cond_inner(e, negated)?)
    }

    fn cond_inner(&mut self, e: &Expr, negated: bool) -> DbResult<Tx> {
        match e {
            Expr::Nested(inner) => self.cond(inner, negated),
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => self.cond(expr, !negated),
            Expr::BinaryOp { left, op, right } => match op {
                BinaryOperator::And | BinaryOperator::Or => {
                    let a = self.cond(left, negated)?;
                    let b = self.cond(right, negated)?;
                    let and = (*op == BinaryOperator::And) != negated;
                    let word = if and { "AND" } else { "OR" };
                    Ok(Tx::nonnull(format!("({} {word} {})", a.s, b.s)).heavy(a.heavy || b.heavy))
                }
                BinaryOperator::PGRegexMatch
                | BinaryOperator::PGRegexIMatch
                | BinaryOperator::PGRegexNotMatch
                | BinaryOperator::PGRegexNotIMatch => {
                    let not = matches!(
                        op,
                        BinaryOperator::PGRegexNotMatch | BinaryOperator::PGRegexNotIMatch
                    );
                    let ci = matches!(
                        op,
                        BinaryOperator::PGRegexIMatch | BinaryOperator::PGRegexNotIMatch
                    );
                    self.regex(left, right, ci, not != negated)
                }
                BinaryOperator::PGLikeMatch
                | BinaryOperator::PGILikeMatch
                | BinaryOperator::PGNotLikeMatch
                | BinaryOperator::PGNotILikeMatch => {
                    let not = matches!(
                        op,
                        BinaryOperator::PGNotLikeMatch | BinaryOperator::PGNotILikeMatch
                    );
                    let ci = matches!(
                        op,
                        BinaryOperator::PGILikeMatch | BinaryOperator::PGNotILikeMatch
                    );
                    self.like(left, right, None, ci, not != negated)
                }
                _ => match Cmp::from_op(op) {
                    Some(cmp) => {
                        let a = self.expr(left)?;
                        let b = self.expr(right)?;
                        let cmp = if negated { cmp.negate() } else { cmp };
                        Ok(compare(cmp, &a, &b))
                    }
                    None => {
                        let value = self.binary_value(e)?;
                        Ok(truth(value, negated))
                    }
                },
            },
            Expr::IsNull(x) | Expr::IsUnknown(x) => self.is(x, "==", "null", negated),
            Expr::IsNotNull(x) | Expr::IsNotUnknown(x) => self.is(x, "!=", "null", negated),
            Expr::IsTrue(x) => self.is(x, "==", "true", negated),
            Expr::IsNotTrue(x) => self.is(x, "!=", "true", negated),
            Expr::IsFalse(x) => self.is(x, "==", "false", negated),
            Expr::IsNotFalse(x) => self.is(x, "!=", "false", negated),
            Expr::IsDistinctFrom(a, b) | Expr::IsNotDistinctFrom(a, b) => {
                // SDBQL's == and != are already NULL-safe.
                let distinct = matches!(e, Expr::IsDistinctFrom(..)) != negated;
                let a = self.expr(a)?;
                let b = self.expr(b)?;
                let op = if distinct { "!=" } else { "==" };
                Ok(Tx::nonnull(format!("({} {op} {})", a.s, b.s)).heavy(a.heavy || b.heavy))
            }
            Expr::In {
                expr,
                target,
                negated: not,
                ..
            } => self.in_cond(expr, target, *not != negated),
            Expr::Between {
                expr,
                negated: not,
                low,
                high,
            } => {
                let x = self.expr(expr)?;
                let lo = self.expr(low)?;
                let hi = self.expr(high)?;
                if *not != negated {
                    let below = compare(Cmp::Lt, &x, &lo);
                    let above = compare(Cmp::Gt, &x, &hi);
                    Ok(Tx::nonnull(format!("({} OR {})", below.s, above.s)).heavy(x.heavy))
                } else {
                    let from = compare(Cmp::Ge, &x, &lo);
                    let to = compare(Cmp::Le, &x, &hi);
                    Ok(Tx::nonnull(format!("({} AND {})", from.s, to.s)).heavy(x.heavy))
                }
            }
            Expr::Like {
                negated: not,
                any,
                expr,
                pattern,
                escape_char,
            }
            | Expr::ILike {
                negated: not,
                any,
                expr,
                pattern,
                escape_char,
            } => {
                if *any {
                    return Err(unsupported("LIKE ANY"));
                }
                let ci = matches!(e, Expr::ILike { .. });
                self.like(expr, pattern, escape_char.as_deref(), ci, *not != negated)
            }
            Expr::RLike {
                negated: not,
                expr,
                pattern,
                ..
            } => self.regex(expr, pattern, false, *not != negated),
            Expr::SimilarTo { .. } => Err(err(
                "SIMILAR TO is not supported: use LIKE, or ~ with a regular expression",
            )),
            Expr::Exists {
                subquery,
                negated: not,
            } => {
                let sub = self.subquery(subquery, Shape::Exists)?;
                let op = if *not != negated { "==" } else { ">" };
                Ok(Tx::nonnull(format!("(LENGTH({}) {op} 0)", sub.s)).heavy(true))
            }
            Expr::AnyOp {
                left,
                compare_op,
                right,
                ..
            } if *compare_op == BinaryOperator::Eq => self.member(left, right, negated),
            Expr::AllOp {
                left,
                compare_op,
                right,
            } if *compare_op == BinaryOperator::NotEq => self.member(left, right, !negated),
            Expr::AnyOp { .. } | Expr::AllOp { .. } => Err(err(
                "only `= ANY (…)` and `<> ALL (…)` are supported: they are IN and NOT IN",
            )),
            Expr::Value(ValueWithSpan {
                value: Value::Boolean(b),
                ..
            }) => Ok(Tx::nonnull((*b != negated).to_string())),
            other => {
                let value = self.expr_inner(other)?;
                Ok(truth(value, negated))
            }
        }
    }

    /// A binary operator that is not a condition, read as a value.
    fn binary_value(&mut self, e: &Expr) -> DbResult<Tx> {
        match e {
            Expr::BinaryOp { left, op, right } => match op {
                BinaryOperator::Plus
                | BinaryOperator::Minus
                | BinaryOperator::Multiply
                | BinaryOperator::Divide
                | BinaryOperator::Modulo
                | BinaryOperator::StringConcat
                | BinaryOperator::Arrow
                | BinaryOperator::LongArrow => self.binary(e, left, op, right),
                other => Err(unsupported(format!("the operator `{other}`"))),
            },
            other => self.expr(other),
        }
    }

    fn is(&mut self, x: &Expr, op: &str, value: &str, negated: bool) -> DbResult<Tx> {
        let x = self.expr(x)?;
        let op = match (op, negated) {
            ("==", false) | ("!=", true) => "==",
            _ => "!=",
        };
        Ok(Tx::nonnull(format!("({} {op} {value})", x.s)).heavy(x.heavy))
    }

    fn in_cond(&mut self, expr: &Expr, target: &InTarget, negated: bool) -> DbResult<Tx> {
        let x = self.expr(expr)?;
        let set = match target {
            InTarget::List(items) => {
                if negated
                    && items.iter().any(|i| {
                        matches!(
                            i,
                            Expr::Value(ValueWithSpan {
                                value: Value::Null,
                                ..
                            })
                        )
                    })
                {
                    // `x NOT IN (…, NULL)` is never true in SQL.
                    return Ok(Tx::nonnull("false"));
                }
                let mut texts = Vec::new();
                let mut heavy = false;
                for item in items {
                    let tx = self.expr(item)?;
                    heavy |= tx.heavy;
                    texts.push(tx.s);
                }
                Tx::nonnull(format!("[{}]", texts.join(", "))).heavy(heavy)
            }
            InTarget::Subquery(q) => self.subquery(q, Shape::Scalar)?,
            other => return Err(unsupported(format!("IN {other}"))),
        };
        Ok(membership(&x, &set, negated))
    }

    /// `x = ANY (subquery or array)`, the same as IN.
    fn member(&mut self, left: &Expr, right: &Expr, negated: bool) -> DbResult<Tx> {
        let x = self.expr(left)?;
        let set = match right {
            Expr::Subquery(q) => self.subquery(q, Shape::Scalar)?,
            other => self.expr(other)?,
        };
        Ok(membership(&x, &set, negated))
    }

    fn like(
        &mut self,
        expr: &Expr,
        pattern: &Expr,
        escape: Option<&Expr>,
        case_insensitive: bool,
        negated: bool,
    ) -> DbResult<Tx> {
        if let Some(escape) = escape {
            let backslash =
                matches!(escape, Expr::Value(v) if string_value(&v.value).as_deref() == Some("\\"));
            if !backslash {
                return Err(err(
                    "LIKE … ESCAPE takes only '\\': a backslash is what escapes % and _",
                ));
            }
        }
        let x = self.expr(expr)?;
        let p = self.expr(pattern)?;
        let test = if case_insensitive {
            format!("LIKE({}, {}, true)", x.s, p.s)
        } else {
            format!("{} LIKE {}", x.s, p.s)
        };
        Ok(guarded_test(&x, test, negated))
    }

    fn regex(&mut self, expr: &Expr, pattern: &Expr, ci: bool, negated: bool) -> DbResult<Tx> {
        let x = self.expr(expr)?;
        let p = self.expr(pattern)?;
        let test = if ci {
            format!("REGEX_TEST({}, {}, true)", x.s, p.s)
        } else {
            format!("REGEX_TEST({}, {})", x.s, p.s)
        };
        Ok(guarded_test(&x, test, negated))
    }

    fn case(
        &mut self,
        operand: Option<&Expr>,
        conditions: &[CaseWhen],
        else_result: Option<&Expr>,
    ) -> DbResult<Tx> {
        let subject = match operand {
            Some(o) => Some(self.expr(o)?),
            None => None,
        };
        let mut out = match else_result {
            Some(e) => self.expr(e)?,
            None => Tx::new("null"),
        };
        for when in conditions.iter().rev() {
            let test = match &subject {
                Some(subject) => {
                    let value = self.expr(&when.condition)?;
                    compare(Cmp::Eq, subject, &value)
                }
                None => self.cond(&when.condition, false)?,
            };
            let result = self.expr(&when.result)?;
            out = Tx {
                s: format!("({} ? {} : {})", test.s, result.s, out.s),
                nonnull: result.nonnull && out.nonnull,
                heavy: test.heavy || result.heavy || out.heavy,
            };
        }
        Ok(out)
    }

    /// CAST(x AS type), x::type.
    fn cast(&mut self, expr: &Expr, data_type: &DataType) -> DbResult<Tx> {
        let x = self.expr(expr)?;
        let ty = data_type.to_string().to_ascii_uppercase();
        let head = ty
            .split(|c: char| c == '(' || c.is_whitespace())
            .next()
            .unwrap_or("");
        let out = match head {
            "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "INT2" | "INT4" | "INT8"
            | "INT16" | "INT32" | "INT64" | "MEDIUMINT" | "SIGNED" | "UNSIGNED" => {
                // A whole number written as one: TO_STRING drops the ".0"
                // ROUND leaves.
                strict(&x, |v| {
                    format!("TO_NUMBER(TO_STRING(ROUND(TO_NUMBER({v}))))")
                })
            }
            "NUMERIC" | "DECIMAL" | "DEC" | "REAL" | "FLOAT" | "FLOAT4" | "FLOAT8" | "FLOAT32"
            | "FLOAT64" | "DOUBLE" | "NUMBER" => strict(&x, |v| format!("TO_NUMBER({v})")),
            "TEXT" | "VARCHAR" | "CHAR" | "CHARACTER" | "STRING" | "NVARCHAR" | "NCHAR"
            | "UUID" | "CLOB" => strict(&x, |v| format!("TO_STRING({v})")),
            "BOOLEAN" | "BOOL" => strict(&x, |v| {
                format!(
                    "(IS_STRING({v}) ? LOWER(TRIM({v})) IN [\"t\", \"true\", \"y\", \"yes\", \"on\", \"1\"] : TO_BOOL({v}))"
                )
            }),
            "DATE" => strict(&x, |v| format!("LEFT(DATE_ISO8601({v}), 10)")),
            "TIMESTAMP" | "TIMESTAMPTZ" | "DATETIME" => {
                strict(&x, |v| format!("DATE_ISO8601({v})"))
            }
            "JSON" | "JSONB" => strict(&x, |v| format!("(IS_STRING({v}) ? JSON_PARSE({v}) : {v})")),
            _ => return Err(unsupported(format!("CAST to {ty}"))),
        };
        Ok(out)
    }

    /// A subquery as a value: its rows as an array. One that reads nothing
    /// of the rows around it is computed once, in a LET before the loops.
    pub fn subquery(&mut self, q: &Query, shape: Shape) -> DbResult<Tx> {
        let base = self.frames.len();
        self.trackers.push(crate::scope::Tracker {
            base,
            correlated: false,
            cte_depth: 0,
        });
        let block = self.query(q, shape, false);
        let Some(tracker) = self.trackers.pop() else {
            return Err(err("internal: subquery tracker lost"));
        };
        let text = format!("({})", block?.0.inline());
        let root = self.roots.iter().rposition(|r| r.enabled);
        if let Some(root) = root {
            let root_base = self.roots[root].base;
            if !tracker.correlated
                && tracker.cte_depth <= root_base
                && self.preamble_visible(root_base)
                && base > root_base
            {
                let var = self.hidden("q");
                self.roots[root].lets.push(format!("LET {var} = {text}"));
                return Ok(Tx::nonnull(var));
            }
        }
        Ok(Tx::nonnull(text).heavy(true))
    }
}

/// `x IN set` or `x NOT IN set`, false when x is null.
fn membership(x: &Tx, set: &Tx, negated: bool) -> Tx {
    let op = if negated { "NOT IN" } else { "IN" };
    let test = format!("{} {op} {}", x.s, set.s);
    let heavy = x.heavy || set.heavy;
    if x.may_be_null() {
        Tx::nonnull(format!("({} != null AND {test})", x.s)).heavy(heavy)
    } else {
        Tx::nonnull(format!("({test})")).heavy(heavy)
    }
}

/// A test on `x` that SQL finds unknown when x is NULL, either way.
fn guarded_test(x: &Tx, test: String, negated: bool) -> Tx {
    let test = if negated {
        format!("NOT ({test})")
    } else {
        test
    };
    if x.may_be_null() {
        Tx::nonnull(format!("({} != null AND {test})", x.s)).heavy(x.heavy)
    } else {
        Tx::nonnull(format!("({test})")).heavy(x.heavy)
    }
}

/// A value used as a condition.
fn truth(value: Tx, negated: bool) -> Tx {
    if negated {
        Tx::nonnull(format!("({} == false)", value.s)).heavy(value.heavy)
    } else {
        value
    }
}

/// `@name`, checked: SDBQL bind variables are words.
fn bind_param(name: &str) -> DbResult<Tx> {
    let ok = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if ok {
        Ok(Tx::new(format!("@{name}")))
    } else {
        Err(err(format!("'{name}' is not a usable parameter name")))
    }
}

/// A number as SDBQL writes it: `.5` is `0.5`. One too large for a double
/// (`1e5411` reads as infinity), or an integer (no `.`, no exponent) too
/// large for 64 bits, is refused, as the SDBQL parser refuses it.
pub(crate) fn number_text(n: &str) -> DbResult<String> {
    match n.parse::<f64>() {
        Ok(v) if v.is_finite() => {}
        Ok(_) => return Err(err(format!("'{n}' is out of range"))),
        Err(_) => return Err(err(format!("'{n}' is not a number"))),
    }
    if n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<i64>().is_err() {
        return Err(err(format!("'{n}' is out of range")));
    }
    let mut s = n.to_string();
    if s.starts_with('.') {
        s.insert(0, '0');
    }
    if s.ends_with('.') {
        s.push('0');
    }
    Ok(s)
}

/// The text of a string literal of any SQL spelling.
pub(crate) fn string_value(v: &Value) -> Option<String> {
    match v {
        Value::SingleQuotedString(s)
        | Value::DoubleQuotedString(s)
        | Value::EscapedStringLiteral(s)
        | Value::UnicodeStringLiteral(s)
        | Value::NationalStringLiteral(s)
        | Value::TripleSingleQuotedString(s)
        | Value::TripleDoubleQuotedString(s) => Some(s.clone()),
        Value::DollarQuotedString(d) => Some(d.value.clone()),
        _ => None,
    }
}
