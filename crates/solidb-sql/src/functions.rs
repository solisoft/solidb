//! Function calls: SQL names mapped to SDBQL, aggregates, window functions.
//!
//! A name this module does not know is passed on as it is, so every SDBQL
//! function can be called from SQL (`LEVENSHTEIN`, `GEO_DISTANCE`…).

use crate::expr::{null_propagating, strict, string_value};
use crate::scope::{group_key, Agg, Tx};
use crate::{err, unsupported, DbResult, Translator};
use sqlparser::ast::{
    DuplicateTreatment, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentClause,
    FunctionArguments, OrderByExpr, TrimWhereField, WindowFrameBound, WindowFrameUnits, WindowType,
};

/// `name = FUNC(…)`, a declaration of COLLECT's AGGREGATE clause.
pub(crate) type Decl = (String, String);

/// Aggregate functions: those of SQL and those of SDBQL's COLLECT.
const AGGREGATES: &[&str] = &[
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "STRING_AGG",
    "GROUP_CONCAT",
    "LISTAGG",
    "ARRAY_AGG",
    "BOOL_AND",
    "BOOL_OR",
    "EVERY",
    "STDDEV",
    "STDDEV_SAMP",
    "STDDEV_POP",
    "STDDEV_SAMPLE",
    "STDDEV_POPULATION",
    "VARIANCE",
    "VAR_SAMP",
    "VAR_POP",
    "VARIANCE_SAMPLE",
    "VARIANCE_POPULATION",
    "MEDIAN",
    "PERCENTILE",
    "PERCENTILES",
    "APPROX_PERCENTILE",
    "APPROX_PERCENTILES",
    "APPROX_COUNT_DISTINCT",
    "COUNT_IF",
    "COUNT_DISTINCT",
    "COUNT_DISTINCT_IF",
    "SUM_IF",
    "AVG_IF",
    "MIN_IF",
    "MAX_IF",
    "ARG_MIN",
    "ARG_MAX",
    "MIN_BY",
    "MAX_BY",
    "ANY_VALUE",
    "OBJECT_AGG",
    "BIT_AND",
    "BIT_OR",
    "BIT_XOR",
    "DEC_SUM",
    "DEC_SUM_IF",
    "DEC_MIN",
    "DEC_MAX",
    "DEC_AVG",
    "AVERAGE_IF",
    "COLLECT_LIST",
    "COUNT_UNIQUE",
    "UNIQUE_COUNT",
    "QUANTILE",
    "WEIGHTED_AVG",
    "CORR",
    "COVAR_POP",
    "COVAR_SAMP",
    "REGR_SLOPE",
    "REGR_INTERCEPT",
    "REGR_R2",
    "MAD",
    "SKEWNESS",
    "KURTOSIS",
    "VECTOR_AVG",
];

/// Functions that SDBQL computes over a window.
const WINDOW_FUNCTIONS: &[&str] = &[
    "ROW_NUMBER",
    "RANK",
    "DENSE_RANK",
    "PERCENT_RANK",
    "CUME_DIST",
    "NTILE",
    "LAG",
    "LEAD",
    "FIRST_VALUE",
    "LAST_VALUE",
    "NTH_VALUE",
    "SUM",
    "AVG",
    "COUNT",
    "MIN",
    "MAX",
];

/// The upper-case name of a function call (`schema.f` is `F`).
pub(crate) fn function_name(f: &Function) -> String {
    f.name
        .0
        .last()
        .map(|part| part.to_string().trim_matches('"').to_ascii_uppercase())
        .unwrap_or_default()
}

/// An aggregate call (not a window function).
pub(crate) fn is_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Function(f) => f.over.is_none() && AGGREGATES.contains(&function_name(f).as_str()),
        _ => false,
    }
}

/// Visits `e` and its sub-expressions, not those of subqueries. `f`
/// returns false to stop going down.
pub(crate) fn walk<'a>(e: &'a Expr, f: &mut dyn FnMut(&'a Expr) -> bool) {
    if !f(e) {
        return;
    }
    let mut go = |x: &'a Expr| walk(x, f);
    match e {
        Expr::Nested(x)
        | Expr::UnaryOp { expr: x, .. }
        | Expr::IsNull(x)
        | Expr::IsNotNull(x)
        | Expr::IsTrue(x)
        | Expr::IsNotTrue(x)
        | Expr::IsFalse(x)
        | Expr::IsNotFalse(x)
        | Expr::IsUnknown(x)
        | Expr::IsNotUnknown(x)
        | Expr::Cast { expr: x, .. }
        | Expr::Extract { expr: x, .. }
        | Expr::Ceil { expr: x, .. }
        | Expr::Floor { expr: x, .. }
        | Expr::Collate { expr: x, .. } => go(x),
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right)
        | Expr::AnyOp { left, right, .. }
        | Expr::AllOp { left, right, .. } => {
            go(left);
            go(right);
        }
        Expr::Like { expr, pattern, .. }
        | Expr::ILike { expr, pattern, .. }
        | Expr::RLike { expr, pattern, .. }
        | Expr::SimilarTo { expr, pattern, .. } => {
            go(expr);
            go(pattern);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            go(expr);
            go(low);
            go(high);
        }
        Expr::In { expr, target, .. } => {
            go(expr);
            if let sqlparser::ast::InTarget::List(items) = target {
                items.iter().for_each(&mut go);
            }
        }
        Expr::Position { expr, r#in } => {
            go(expr);
            go(r#in);
        }
        Expr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            go(expr);
            if let Some(x) = substring_from {
                go(x);
            }
            if let Some(x) = substring_for {
                go(x);
            }
        }
        Expr::Trim {
            expr,
            trim_what,
            trim_characters,
            ..
        } => {
            go(expr);
            if let Some(x) = trim_what {
                go(x);
            }
            if let Some(list) = trim_characters {
                list.iter().for_each(&mut go);
            }
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            if let Some(x) = operand {
                go(x);
            }
            for when in conditions {
                go(&when.condition);
                go(&when.result);
            }
            if let Some(x) = else_result {
                go(x);
            }
        }
        Expr::Function(func) => {
            if let FunctionArguments::List(list) = &func.args {
                for arg in &list.args {
                    if let Some(x) = arg_expr(arg) {
                        go(x);
                    }
                }
                for clause in &list.clauses {
                    if let FunctionArgumentClause::OrderBy(items) = clause {
                        items.iter().for_each(|o| go(&o.expr));
                    }
                }
            }
            if let Some(x) = &func.filter {
                go(x);
            }
            if let Some(WindowType::WindowSpec(spec)) = &func.over {
                spec.partition_by.iter().for_each(&mut go);
                spec.order_by.iter().for_each(|o| go(&o.expr));
            }
        }
        Expr::Tuple(items) => items.iter().for_each(&mut go),
        Expr::Array(a) => a.elem.iter().for_each(&mut go),
        Expr::CompoundFieldAccess { root, .. } => go(root),
        _ => {}
    }
}

/// Does `e` hold an aggregate call outside of subqueries?
pub(crate) fn has_aggregate(e: &Expr) -> bool {
    let mut found = false;
    walk(e, &mut |x| {
        if is_aggregate(x) {
            found = true;
            false
        } else {
            !found
        }
    });
    found
}

/// Does `e` hold a window function?
pub(crate) fn has_window(e: &Expr) -> bool {
    let mut found = false;
    walk(e, &mut |x| {
        if matches!(x, Expr::Function(f) if f.over.is_some()) {
            found = true;
        }
        !found
    });
    found
}

fn arg_expr(arg: &FunctionArg) -> Option<&Expr> {
    match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
        | FunctionArg::Named {
            arg: FunctionArgExpr::Expr(e),
            ..
        }
        | FunctionArg::ExprNamed {
            arg: FunctionArgExpr::Expr(e),
            ..
        } => Some(e),
        _ => None,
    }
}

/// The parts of a call's argument list this translation reads.
struct Args<'a> {
    exprs: Vec<&'a Expr>,
    star: bool,
    distinct: bool,
    order_by: Vec<&'a OrderByExpr>,
    separator: Option<String>,
}

fn args_of<'a>(f: &'a Function, name: &str) -> DbResult<Args<'a>> {
    let mut out = Args {
        exprs: Vec::new(),
        star: false,
        distinct: false,
        order_by: Vec::new(),
        separator: None,
    };
    match &f.args {
        FunctionArguments::None => {}
        FunctionArguments::Subquery(_) => {
            return Err(unsupported(format!("a subquery as the argument of {name}")))
        }
        FunctionArguments::List(list) => {
            out.distinct = matches!(list.duplicate_treatment, Some(DuplicateTreatment::Distinct));
            for arg in &list.args {
                match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => out.exprs.push(e),
                    FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => out.star = true,
                    _ => {
                        return Err(unsupported(format!("the argument `{arg}` of {name}")));
                    }
                }
            }
            for clause in &list.clauses {
                match clause {
                    FunctionArgumentClause::OrderBy(items) => out.order_by.extend(items.iter()),
                    FunctionArgumentClause::Separator(v) => {
                        out.separator = string_value(&v.value);
                    }
                    other => {
                        return Err(unsupported(format!("`{other}` in {name}")));
                    }
                }
            }
        }
    }
    if !f.within_group.is_empty() {
        return Err(unsupported(format!("WITHIN GROUP in {name}")));
    }
    if f.null_treatment.is_some() {
        return Err(unsupported(format!("IGNORE/RESPECT NULLS in {name}")));
    }
    Ok(out)
}

fn arity(name: &str, args: &Args, min: usize, max: usize) -> DbResult<()> {
    let n = args.exprs.len();
    if n < min || n > max || args.star {
        let wanted = if min == max {
            format!("{min}")
        } else {
            format!("{min} to {max}")
        };
        return Err(err(format!("{name} takes {wanted} argument(s), here {n}")));
    }
    Ok(())
}

impl Translator {
    /// After a GROUP BY: an aggregate reads its AGGREGATE variable, an
    /// expression that is a grouping key reads the key.
    pub fn grouped_lookup(&mut self, e: &Expr) -> DbResult<Option<Tx>> {
        let Some(frame) = self.frames.last() else {
            return Ok(None);
        };
        let Some(group) = &frame.group else {
            return Ok(None);
        };
        if is_aggregate(e) {
            let key = e.to_string();
            return match group.aggs.iter().find(|a| a.key == key) {
                Some(agg) => Ok(Some(agg.value.clone())),
                None => Err(err(format!(
                    "internal: the aggregate {key} was not collected"
                ))),
            };
        }
        // Columns resolve against the keys themselves; literals need nothing.
        if matches!(
            e,
            Expr::Identifier(_)
                | Expr::CompoundIdentifier(_)
                | Expr::Value(_)
                | Expr::Nested(_)
                | Expr::Subquery(_)
                | Expr::Exists { .. }
        ) || has_aggregate(e)
            || has_window(e)
        {
            return Ok(None);
        }
        let keys = group.keys.clone();
        if keys.is_empty() {
            return Ok(None);
        }
        // The same expression, translated as on a row, is it a key?
        let text = self.trial(|t| {
            if let Some(frame) = t.frames.last_mut() {
                frame.group = None;
            }
            t.expr(e).map(|tx| tx.s)
        });
        let group = crate::scope::Group {
            keys,
            ..Default::default()
        };
        Ok(text.ok().and_then(|text| group_key(&group, &text)))
    }

    /// Collects the aggregates of the expressions of a grouped block, as
    /// AGGREGATE declarations, before its COLLECT.
    pub fn collect_aggregates<'a>(
        &mut self,
        exprs: &[&'a Expr],
    ) -> DbResult<(Vec<Agg>, Vec<Decl>)> {
        let mut calls: Vec<&'a Expr> = Vec::new();
        for e in exprs.iter().copied() {
            walk(e, &mut |x| {
                if is_aggregate(x) {
                    calls.push(x);
                    return false;
                }
                true
            });
        }
        let mut aggs: Vec<Agg> = Vec::new();
        let mut decls: Vec<(String, String)> = Vec::new();
        for call in calls {
            let key = call.to_string();
            if aggs.iter().any(|a| a.key == key) {
                continue;
            }
            let Expr::Function(f) = call else { continue };
            let value = self.aggregate(f, &mut decls)?;
            aggs.push(Agg { key, value });
        }
        Ok((aggs, decls))
    }

    /// One aggregate call: its declarations, and the expression that reads
    /// them after the COLLECT.
    fn aggregate(&mut self, f: &Function, decls: &mut Vec<(String, String)>) -> DbResult<Tx> {
        let name = function_name(f);
        let args = args_of(f, &name)?;
        let filter = match &f.filter {
            Some(c) => Some(self.cond(c, false)?.s),
            None => None,
        };
        let mut declare = |t: &mut Translator, call: String| -> String {
            if let Some((var, _)) = decls.iter().find(|(_, c)| *c == call) {
                return var.clone();
            }
            let var = t.hidden("a");
            decls.push((var.clone(), call));
            var
        };
        let first = |t: &mut Translator| -> DbResult<Tx> {
            match args.exprs.first() {
                Some(e) => t.expr(e),
                None => Err(err(format!("{name} needs an argument"))),
            }
        };
        let order = self.agg_order(&args.order_by)?;
        match name.as_str() {
            "COUNT" => {
                let call = match (args.star || args.exprs.is_empty(), args.distinct, &filter) {
                    (true, _, None) => "COUNT()".to_string(),
                    (true, _, Some(c)) => format!("COUNT_IF({c})"),
                    (false, false, None) => format!("COUNT({})", first(self)?.s),
                    (false, false, Some(c)) => {
                        let x = first(self)?.s;
                        format!("COUNT_IF({x} != null AND {c})")
                    }
                    (false, true, c) => {
                        let x = first(self)?.s;
                        let c = c.as_ref().map(|c| format!(" AND {c}")).unwrap_or_default();
                        format!("COUNT_DISTINCT_IF({x}, {x} != null{c})")
                    }
                };
                Ok(Tx::nonnull(declare(self, call)))
            }
            "SUM" | "AVG" | "MIN" | "MAX" => {
                if args.distinct && name != "MIN" && name != "MAX" {
                    return Err(unsupported(format!(
                        "{name}(DISTINCT …): only COUNT(DISTINCT …) is"
                    )));
                }
                arity(&name, &args, 1, 1)?;
                let x = first(self)?.s;
                let call = match &filter {
                    None => format!("{name}({x})"),
                    Some(c) => format!("{name}_IF({x}, {c})"),
                };
                let var = declare(self, call);
                if name == "SUM" {
                    // SUM of no value is NULL in SQL, 0 in SDBQL.
                    let count = match &filter {
                        None => format!("COUNT({x})"),
                        Some(c) => format!("COUNT_IF({x} != null AND {c})"),
                    };
                    let n = declare(self, count);
                    return Ok(Tx::new(format!("({n} == 0 ? null : {var})")));
                }
                Ok(Tx::new(var))
            }
            "STRING_AGG" | "GROUP_CONCAT" | "LISTAGG" => {
                if filter.is_some() {
                    return Err(unsupported(format!("FILTER on {name}")));
                }
                let x = first(self)?.s;
                let separator = match (args.exprs.get(1), &args.separator) {
                    (Some(e), _) => self.expr(e)?.s,
                    (None, Some(s)) => crate::scope::string_literal(s),
                    (None, None) if name == "GROUP_CONCAT" => "\",\"".to_string(),
                    (None, None) => "\"\"".to_string(),
                };
                let distinct = if args.distinct { ", true" } else { "" };
                Ok(Tx::new(declare(
                    self,
                    format!("STRING_AGG({x}, {separator}{distinct}{order})"),
                )))
            }
            "ARRAY_AGG" => {
                if filter.is_some() || args.distinct {
                    return Err(unsupported("ARRAY_AGG with DISTINCT or FILTER"));
                }
                let x = first(self)?.s;
                Ok(Tx::new(declare(self, format!("ARRAY_AGG({x}{order})"))))
            }
            _ => {
                if filter.is_some() || args.distinct || !args.order_by.is_empty() {
                    return Err(unsupported(format!(
                        "DISTINCT, ORDER BY or FILTER in {name}"
                    )));
                }
                let sdbql_name = match name.as_str() {
                    // PostgreSQL's STDDEV and VARIANCE are those of a sample.
                    "STDDEV" | "STDDEV_SAMP" => "STDDEV_SAMPLE",
                    "VARIANCE" | "VAR_SAMP" => "VARIANCE_SAMPLE",
                    "STDDEV_POP" => "STDDEV",
                    "VAR_POP" => "VARIANCE",
                    other => other,
                };
                let mut texts = Vec::new();
                for e in &args.exprs {
                    texts.push(self.expr(e)?.s);
                }
                Ok(Tx::new(declare(
                    self,
                    format!("{sdbql_name}({})", texts.join(", ")),
                )))
            }
        }
    }

    /// ` ORDER BY a DESC, b` inside an aggregate call.
    fn agg_order(&mut self, items: &[&OrderByExpr]) -> DbResult<String> {
        if items.is_empty() {
            return Ok(String::new());
        }
        let mut keys = Vec::new();
        for item in items {
            let x = self.expr(&item.expr)?;
            let desc = matches!(item.options.sort, Some(sqlparser::ast::OrderBySort::Desc));
            keys.push(format!("{}{}", x.s, if desc { " DESC" } else { "" }));
        }
        Ok(format!(" ORDER BY {}", keys.join(", ")))
    }

    /// A function call that is not an aggregate of a grouped block.
    pub fn function(&mut self, f: &Function) -> DbResult<Tx> {
        let name = function_name(f);
        if f.over.is_some() {
            return self.window(f, &name);
        }
        if AGGREGATES.contains(&name.as_str()) {
            return Err(err(format!(
                "the aggregate {name} is not allowed here: an aggregate goes in SELECT, \
                 HAVING or ORDER BY, not in WHERE, ON or GROUP BY"
            )));
        }
        if f.filter.is_some() {
            return Err(err(format!(
                "FILTER (WHERE …) applies to aggregates, not to {name}"
            )));
        }
        let args = args_of(f, &name)?;
        if args.distinct || !args.order_by.is_empty() {
            return Err(err(format!(
                "DISTINCT and ORDER BY are for aggregates, not {name}"
            )));
        }
        if args.star {
            return Err(err(format!("{name}(*) means nothing: * goes in COUNT(*)")));
        }
        let mut x: Vec<Tx> = Vec::new();
        for e in &args.exprs {
            x.push(self.expr(e)?);
        }
        // GROUPING(a, b): a bit per key, 1 when the grouping set being
        // translated leaves the key out (its value is then null).
        if name == "GROUPING" {
            if !self.frames.last().is_some_and(|f| f.group.is_some()) || x.is_empty() {
                return Err(err(
                    "GROUPING(key, …) goes with a GROUP BY and names its keys",
                ));
            }
            let rolled = self
                .frames
                .last()
                .and_then(|f| f.group.as_ref())
                .is_some_and(|g| g.rolled);
            if rolled {
                // COLLECT … ROLLUP: SDBQL's GROUPING(var), one bit per key.
                let n = x.len();
                let terms: Vec<String> = x
                    .iter()
                    .enumerate()
                    .map(|(i, t)| match n - 1 - i {
                        0 => format!("GROUPING({})", t.s),
                        shift => format!("GROUPING({}) * {}", t.s, 1u64 << shift),
                    })
                    .collect();
                return Ok(Tx::new(if n == 1 {
                    terms[0].clone()
                } else {
                    format!("({})", terms.join(" + "))
                }));
            }
            let bits = x
                .iter()
                .fold(0u64, |acc, t| (acc << 1) | u64::from(t.s == "null"));
            return Ok(Tx::new(bits.to_string()));
        }
        let n = x.len();
        let call = |f: &str, x: &[Tx]| -> String {
            let texts: Vec<&str> = x.iter().map(|t| t.s.as_str()).collect();
            format!("{f}({})", texts.join(", "))
        };
        let heavy = x.iter().any(|t| t.heavy);
        let out = match name.as_str() {
            "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" | "LEN" => {
                arity(&name, &args, 1, 1)?;
                strict(&x[0], |v| format!("CHAR_LENGTH({v})"))
            }
            "OCTET_LENGTH" => {
                arity(&name, &args, 1, 1)?;
                strict(&x[0], |v| format!("BYTE_LENGTH({v})"))
            }
            "SUBSTR" | "SUBSTRING" => {
                arity(&name, &args, 2, 3)?;
                return self.substring(
                    &x[0],
                    args.exprs.get(1).copied(),
                    args.exprs.get(2).copied(),
                );
            }
            "STRPOS" | "INSTR" => {
                arity(&name, &args, 2, 2)?;
                self.position(&x[0], &x[1])
            }
            "POSITION" if n == 2 => self.position(&x[1], &x[0]),
            "LN" => {
                arity(&name, &args, 1, 1)?;
                strict(&x[0], |v| format!("LOG({v})"))
            }
            "LOG" => {
                // PostgreSQL's LOG(x) is the base-10 logarithm.
                arity(&name, &args, 1, 2)?;
                if n == 1 {
                    strict(&x[0], |v| format!("LOG10({v})"))
                } else {
                    null_propagating(
                        &[&x[0], &x[1]],
                        format!("(LOG({}) / LOG({}))", x[1].s, x[0].s),
                    )
                }
            }
            "MOD" => {
                arity(&name, &args, 2, 2)?;
                null_propagating(&[&x[0], &x[1]], format!("({} % {})", x[0].s, x[1].s))
            }
            "POWER" => {
                arity(&name, &args, 2, 2)?;
                null_propagating(&[&x[0], &x[1]], format!("POW({}, {})", x[0].s, x[1].s))
            }
            "CEILING" => {
                arity(&name, &args, 1, 1)?;
                strict(&x[0], |v| format!("CEIL({v})"))
            }
            "RAND" | "RANDOM" => Tx::nonnull("RANDOM()"),
            "IFNULL" | "NVL" => {
                arity(&name, &args, 2, 2)?;
                Tx::new(call("COALESCE", &x))
            }
            "CONCAT_WS" => {
                if n < 1 {
                    return Err(err("CONCAT_WS needs a separator"));
                }
                Tx::new(call("CONCAT_SEPARATOR", &x))
            }
            "LPAD" | "RPAD" => {
                arity(&name, &args, 2, 3)?;
                let fill = x
                    .get(2)
                    .map(|t| t.s.clone())
                    .unwrap_or_else(|| "\" \"".into());
                let f = if name == "LPAD" {
                    "PAD_LEFT"
                } else {
                    "PAD_RIGHT"
                };
                strict(&x[0], |v| format!("{f}({v}, {}, {fill})", x[1].s))
            }
            "BTRIM" => {
                arity(&name, &args, 1, 2)?;
                Tx::new(call("TRIM", &x))
            }
            "INITCAP" => {
                arity(&name, &args, 1, 1)?;
                Tx::new(call("TITLE_CASE", &x))
            }
            "NOW" | "CURRENT_TIMESTAMP" | "LOCALTIMESTAMP" | "GETDATE" | "SYSDATE" => {
                Tx::nonnull("NOW_ISO()")
            }
            "CURRENT_DATE" | "CURDATE" => Tx::nonnull("LEFT(NOW_ISO(), 10)"),
            "CURRENT_TIME" | "CURTIME" => Tx::nonnull("SUBSTRING(NOW_ISO(), 11, 12)"),
            "DATE_PART" | "DATEPART" => {
                arity(&name, &args, 2, 2)?;
                let field = match args.exprs[0] {
                    Expr::Value(v) => string_value(&v.value),
                    Expr::Identifier(id) => Some(id.value.clone()),
                    _ => None,
                }
                .ok_or_else(|| {
                    err(format!(
                        "{name}: the field is a word, as in '{name}('year', d)'"
                    ))
                })?;
                return self.extract(&field, args.exprs[1]);
            }
            "DATE_TRUNC" => {
                arity(&name, &args, 2, 3)?;
                // DATE_TRUNC('month', d) in SQL, DATE_TRUNC(d, "month") in SDBQL.
                let unit = &x[0].s;
                let zone = x.get(2).map(|t| format!(", {}", t.s)).unwrap_or_default();
                strict(&x[1], |v| format!("DATE_TRUNC({v}, LOWER({unit}){zone})"))
            }
            // Same name and meaning in SDBQL (LOWER, ROUND, COALESCE…), or
            // a function of SDBQL called by its name. SQL takes `$`, `@`, `#`
            // and quoted text in a name; SDBQL reads them as something else,
            // and `F@M()` became a function and a bind variable (fuzz find,
            // sql_translate, nightlies of December 2026).
            _ if !super::scope::is_function_name(&name) => {
                return Err(err(format!("'{name}' is not a function name in SDBQL")))
            }
            _ => Tx::new(call(&name, &x)),
        };
        Ok(out.heavy(heavy))
    }

    /// SQL counts positions from 1: SUBSTRING('hello', 2, 3) is 'ell'.
    pub fn substring(
        &mut self,
        text: &Tx,
        from: Option<&Expr>,
        length: Option<&Expr>,
    ) -> DbResult<Tx> {
        let length = match length {
            Some(e) => Some(self.expr(e)?),
            None => None,
        };
        let literal_from = match from {
            Some(Expr::Value(v)) => match &v.value {
                sqlparser::ast::Value::Number(n, _) => n.parse::<i64>().ok(),
                _ => None,
            },
            None => Some(1),
            _ => None,
        };
        let (start, length) = match literal_from {
            // Before the first character, SQL still counts the length from
            // there: SUBSTRING('hello', 0, 2) is 'h'.
            Some(n) if n < 1 => {
                let len = length.map(|l| format!("MAX([0, {} - {}])", l.s, 1 - n));
                ("0".to_string(), len)
            }
            Some(n) => ((n - 1).to_string(), length.map(|l| l.s)),
            None => {
                let from = from.map(|e| self.expr(e)).transpose()?.map(|t| t.s);
                let from = from.unwrap_or_else(|| "1".into());
                (format!("MAX([0, {from} - 1])"), length.map(|l| l.s))
            }
        };
        let tail = length.map(|l| format!(", {l}")).unwrap_or_default();
        Ok(strict(text, |v| format!("SUBSTRING({v}, {start}{tail})")))
    }

    /// POSITION(needle IN text): from 1, 0 when absent.
    pub fn position(&mut self, text: &Tx, needle: &Tx) -> Tx {
        let core = format!("(FIND_FIRST({}, {}) + 1)", text.s, needle.s);
        null_propagating(&[text, needle], core)
    }

    /// TRIM([BOTH | LEADING | TRAILING] [chars] FROM text).
    pub fn trim(
        &mut self,
        expr: &Expr,
        side: Option<&TrimWhereField>,
        what: Option<&Expr>,
        characters: Option<&[Expr]>,
    ) -> DbResult<Tx> {
        let text = self.expr(expr)?;
        let chars = match (what, characters) {
            (Some(w), _) => Some(self.expr(w)?.s),
            (None, Some([c])) => Some(self.expr(c)?.s),
            (None, Some(_)) => return Err(unsupported("TRIM with several character sets")),
            (None, None) => None,
        };
        let f = match side {
            Some(TrimWhereField::Leading) => "LTRIM",
            Some(TrimWhereField::Trailing) => "RTRIM",
            _ => "TRIM",
        };
        let chars = chars.map(|c| format!(", {c}")).unwrap_or_default();
        Ok(strict(&text, |v| format!("{f}({v}{chars})")))
    }

    /// EXTRACT(field FROM date).
    pub fn extract(&mut self, field: &str, expr: &Expr) -> DbResult<Tx> {
        let x = self.expr(expr)?;
        let field = field
            .trim_matches(|c| c == '\'' || c == '"')
            .to_ascii_uppercase();
        let f = match field.as_str() {
            "YEAR" | "YEARS" => "DATE_YEAR",
            "MONTH" | "MONTHS" => "DATE_MONTH",
            "DAY" | "DAYS" => "DATE_DAY",
            "HOUR" | "HOURS" => "DATE_HOUR",
            "MINUTE" | "MINUTES" => "DATE_MINUTE",
            "SECOND" | "SECONDS" => "DATE_SECOND",
            "MILLISECOND" | "MILLISECONDS" => "DATE_MILLISECOND",
            "DOW" | "DAYOFWEEK" => "DATE_DAYOFWEEK",
            "DOY" | "DAYOFYEAR" => "DATE_DAYOFYEAR",
            "WEEK" => "DATE_ISOWEEK",
            "QUARTER" => "DATE_QUARTER",
            "ISOYEAR" => "DATE_ISOWEEKYEAR",
            "ISODOW" => {
                // Monday 1 … Sunday 7.
                return Ok(strict(&x, |v| {
                    format!("(DATE_DAYOFWEEK({v}) == 0 ? 7 : DATE_DAYOFWEEK({v}))")
                }));
            }
            "EPOCH" => return Ok(strict(&x, |v| format!("(DATE_TIMESTAMP({v}) / 1000)"))),
            other => return Err(unsupported(format!("EXTRACT({other} FROM …)"))),
        };
        Ok(strict(&x, |v| format!("{f}({v})")))
    }

    /// `FUNC(args) OVER (PARTITION BY … ORDER BY … frame)`.
    fn window(&mut self, f: &Function, name: &str) -> DbResult<Tx> {
        if !WINDOW_FUNCTIONS.contains(&name) {
            return Err(err(format!(
                "{name} is not a window function here; those are {}",
                WINDOW_FUNCTIONS.join(", ")
            )));
        }
        let spec = match &f.over {
            Some(WindowType::WindowSpec(spec)) => spec,
            Some(WindowType::NamedWindow(w)) => {
                return Err(unsupported(format!(
                    "the named window {w}: write OVER (…) in full"
                )))
            }
            None => return Err(err("internal: window without OVER")),
        };
        if f.filter.is_some() {
            return Err(unsupported(format!("FILTER on the window function {name}")));
        }
        let args = args_of(f, name)?;
        if args.distinct {
            return Err(unsupported(format!(
                "DISTINCT in the window function {name}"
            )));
        }
        let mut texts = Vec::new();
        for e in &args.exprs {
            texts.push(self.expr(e)?.s);
        }
        if args.star || (name == "COUNT" && texts.is_empty()) {
            texts = vec!["1".to_string()];
        }
        let mut parts = Vec::new();
        if !spec.partition_by.is_empty() {
            let mut keys = Vec::new();
            for p in &spec.partition_by {
                keys.push(self.expr(p)?.s);
            }
            parts.push(format!("PARTITION BY {}", keys.join(", ")));
        }
        if !spec.order_by.is_empty() {
            let keys = self.sort_keys(&spec.order_by, &mut |t, e| t.expr(e))?;
            parts.push(format!("ORDER BY {}", keys.join(", ")));
        }
        match &spec.window_frame {
            Some(frame) => {
                let units = match frame.units {
                    WindowFrameUnits::Rows => "ROWS",
                    WindowFrameUnits::Range => "RANGE",
                    WindowFrameUnits::Groups => return Err(unsupported("GROUPS frames")),
                };
                let start = self.frame_bound(&frame.start_bound)?;
                let end = match &frame.end_bound {
                    Some(b) => self.frame_bound(b)?,
                    None => "CURRENT ROW".to_string(),
                };
                parts.push(format!("{units} BETWEEN {start} AND {end}"));
            }
            // SQL's LAST_VALUE over an ordered window stops at the current
            // row; SDBQL's reads the whole partition unless told.
            None if name == "LAST_VALUE" && !spec.order_by.is_empty() => {
                parts.push("ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW".into());
            }
            None => {}
        }
        Ok(Tx::new(format!(
            "{name}({}) OVER ({})",
            texts.join(", "),
            parts.join(" ")
        )))
    }

    fn frame_bound(&mut self, bound: &WindowFrameBound) -> DbResult<String> {
        Ok(match bound {
            WindowFrameBound::CurrentRow => "CURRENT ROW".into(),
            WindowFrameBound::Preceding(None) => "UNBOUNDED PRECEDING".into(),
            WindowFrameBound::Following(None) => "UNBOUNDED FOLLOWING".into(),
            WindowFrameBound::Preceding(Some(n)) => format!("{} PRECEDING", self.expr(n)?.s),
            WindowFrameBound::Following(Some(n)) => format!("{} FOLLOWING", self.expr(n)?.s),
        })
    }

    /// Sort keys computed by `value`.
    pub fn sort_keys(
        &mut self,
        items: &[OrderByExpr],
        value: &mut dyn FnMut(&mut Translator, &Expr) -> DbResult<Tx>,
    ) -> DbResult<Vec<String>> {
        let mut values = Vec::new();
        for item in items {
            values.push(value(self, &item.expr)?);
        }
        sort_text(items, &values)
    }
}

/// `key ASC`, `key DESC`, with NULLS FIRST / LAST. SDBQL sorts null
/// first going up and last going down; another placement adds a key
/// before.
pub(crate) fn sort_text(items: &[OrderByExpr], values: &[Tx]) -> DbResult<Vec<String>> {
    let mut keys = Vec::new();
    for (item, x) in items.iter().zip(values) {
        let desc = match &item.options.sort {
            Some(sqlparser::ast::OrderBySort::Desc) => true,
            Some(sqlparser::ast::OrderBySort::Asc) | None => false,
            Some(_) => return Err(unsupported("ORDER BY … USING")),
        };
        if let Some(nulls_first) = item.options.nulls_first {
            if nulls_first == desc {
                let dir = if nulls_first { "DESC" } else { "ASC" };
                keys.push(format!("({} == null) {dir}", x.s));
            }
        }
        keys.push(format!("{} {}", x.s, if desc { "DESC" } else { "ASC" }));
    }
    Ok(keys)
}
