//! Plan-time constant folding (audit P8).
//!
//! Replaces variable-free subtrees made of literals, bind variables, operators
//! and *known-pure* builtins with `Expression::Literal`, so a
//! `FILTER doc.name == LOWER(@q)` or `doc.x IN [1, 2, 3]` computes its
//! right-hand side once per query instead of once per row. The folded literal
//! also lets the index optimizer (`index_opt.rs`) see through `CONCAT(@a, "%")`.
//!
//! Rules:
//! - Evaluation goes through the executor's own evaluator with an empty row
//!   context, so a folded value is exactly what the row path would compute.
//! - Only builtins on [`PURE_FUNCTIONS`] fold. It is an allowlist: anything
//!   non-deterministic (`RAND`, `UUID`, `NOW`/`DATE_NOW`), context-dependent
//!   (`CURRENT_USER`, `CAN`), collection-reading (`DOCUMENT`, `FULLTEXT`, …),
//!   side-effecting or unknown (user functions) is left alone.
//! - An error while folding leaves the subtree unfolded: the query then fails
//!   (or not) at run time exactly as before — a `false ? 1/0 : 2` or
//!   `FIRST(@maybe_missing)` in a branch that never runs must not fail the
//!   query at plan time.
//! - `DATE_NOW()`/`NOW()` are **not** folded. AQL evaluates `DATE_NOW()` on
//!   every call (its docs say to bind it with `LET` to get one timestamp), and
//!   SoliDB keeps that: `LET now = DATE_NOW()` before the `FOR` is the way to
//!   compute it once.
//! - Results heavier than [`MAX_FOLDED_NODES`] / [`MAX_FOLDED_BYTES`] are not
//!   inlined, and size-amplifying builtins (`RANGE`, `REPEAT`, `PAD_*`) are
//!   not folded at all, so a never-taken branch cannot allocate at plan time.
//! - A `Range` is folded only when it is small, and never as the top node of a
//!   `FOR` source (the streaming bulk-insert path recognises `FOR i IN a..b`).
//! - Window function calls are left untouched: their extraction keys are
//!   derived from the expression text.

use serde_json::Value;

use super::helpers::to_bool;
use super::QueryExecutor;
use crate::error::{DbError, DbResult};
use crate::sdbql::ast::*;

/// Cap on the JSON nodes of a folded literal.
const MAX_FOLDED_NODES: usize = 10_000;
/// Cap on the string bytes of a folded literal.
const MAX_FOLDED_BYTES: usize = 1 << 20;
/// A literal `a..b` range folds only up to this many elements.
const MAX_FOLDED_RANGE: i64 = 10_000;

/// Builtins that are deterministic functions of their arguments alone.
///
/// Anything missing from this list is simply not folded, so the list errs on
/// the side of omission. Do not add a function whose result depends on the
/// clock, randomness, the caller, the database, or that writes anything.
#[rustfmt::skip]
pub const PURE_FUNCTIONS: &[&str] = &[
    // math
    "FLOOR", "CEIL", "CEILING", "ROUND", "ABS", "SQRT", "POW", "POWER", "LOG", "LN", "LOG10",
    "LOG2", "EXP", "SIN", "COS", "TAN", "ASIN", "ACOS", "ATAN", "ATAN2", "DEGREES", "RADIANS",
    "PI", "E", "MOD", "BIT_AND", "BIT_OR", "BIT_XOR", "BIT_NEGATE", "BIT_NOT", "BIT_SHIFT_LEFT",
    "BIT_SHIFT_RIGHT", "CLAMP", "GREATEST", "LEAST",
    "DEC_ADD", "DEC_SUB", "DEC_MUL", "DEC_DIV", "DEC_ROUND", "DEC_CMP", "DEC_SUM", "DEC_SPLIT",
    "DEC_ABS", "DEC_NEG", "DEC_MIN", "DEC_MAX", "DEC_AVG", "DEC_FORMAT", "DEC_KEY", "PERCENTILES", "SAFE_DIV", "SUM", "MIN", "MAX", "AVG", "AVERAGE", "MEDIAN", "PERCENTILE",
    "QUANTILE", "VARIANCE", "VAR_POP", "VAR_SAMP", "STDDEV", "STDDEV_POP", "STDDEV_SAMP",
    "STDDEV_POPULATION", "COUNT_DISTINCT", "COUNT_UNIQUE", "UNIQUE_COUNT",
    // strings
    "UPPER", "TO_UPPER", "TOUPPER", "LOWER", "TO_LOWER", "TOLOWER", "TRIM", "LTRIM", "RTRIM",
    "CONCAT", "CONCAT_WS", "CONCAT_SEPARATOR", "JOIN", "CONTAINS", "STARTS_WITH", "ENDS_WITH",
    "SPLIT", "SUBSTRING", "SUBSTR", "REPLACE", "SUBSTITUTE", "LEFT", "RIGHT", "CHAR_LENGTH",
    "CHARACTER_LENGTH", "BYTE_LENGTH", "FIND_FIRST", "FIND", "FIND_LAST", "RFIND", "LIKE",
    "REGEX_TEST", "REGEX_REPLACE", "REGEX_MATCHES", "REGEX_EXTRACT", "REGEX_SPLIT", "CAPITALIZE", "TITLE_CASE",
    "INITCAP", "WORD_COUNT", "TRUNCATE_TEXT", "MASK", "ENCODE_URI", "URL_ENCODE",
    "ENCODE_URI_COMPONENT", "DECODE_URI", "URL_DECODE", "DECODE_URI_COMPONENT", "SLUGIFY",
    "SNIPPET",
    "IS_EMAIL", "IS_URL", "IS_UUID", "IS_BLANK", "LEVENSHTEIN", "SIMILARITY", "FUZZY_MATCH",
    "SOUNDEX", "METAPHONE", "DOUBLE_METAPHONE", "COLOGNE", "COLOGNE_PHONETIC", "CAVERPHONE",
    "NYSIIS", "REVERSE", "NUMBER_FORMAT", "UNACCENT", "SPLIT_PART", "HUMAN_BYTES",
    "IS_IBAN", "IS_SIREN", "IS_SIRET", "LUHN",
    // arrays
    "FIRST", "LAST", "SORTED", "SORTED_DESC", "UNIQUE", "FLATTEN", "PUSH", "POP", "SLICE",
    "POSITION", "INDEX_OF", "NTH", "CONTAINS_ARRAY", "TAKE", "DROP", "CHUNK", "ZIP",
    "ZIP_OBJECT", "COUNT", "OUTERSECTION", "SYMDIFF", "LENGTH", "APPEND", "SHIFT", "UNSHIFT",
    "UNION", "UNION_DISTINCT", "INTERSECTION", "MINUS", "DIFFERENCE",
    // types and documents
    "IS_ARRAY", "IS_LIST", "IS_BOOL", "IS_BOOLEAN", "IS_NUMBER", "IS_NUMERIC", "IS_INTEGER",
    "IS_INT", "IS_STRING", "IS_NULL", "IS_OBJECT", "IS_DOCUMENT", "IS_EMPTY", "IS_DATE", "IS_KEY",
    "IS_SAME_COLLECTION", "TYPEOF", "TYPE_OF", "TYPENAME", "COALESCE", "NOT_NULL", "NULLIF",
    "TO_NUMBER", "TO_NUM", "TO_STRING", "TO_STR", "TO_BOOL", "TO_BOOLEAN", "TO_ARRAY", "TO_LIST",
    "IF", "ATTRIBUTES", "KEYS", "VALUES", "KEEP", "UNSET", "PARSE_IDENTIFIER",
    "PARSE_COLLECTION", "PARSE_KEY", "UNSET_RECURSIVE", "KEEP_RECURSIVE", "GET", "SET_PATH", "UNSET_PATH", "DEEP_MERGE",
    "DIFF", "PARSE_URL", "QUERY_STRING", "KEY_BY", "DISTINCT_BY", "COUNT_BY", "MODE", "PAIRWISE", "TRANSPOSE",
    "CBRT", "HYPOT", "GCD", "LCM",
    "ENTRIES", "FROM_ENTRIES", "HAS", "MERGE",
    "TRY_CAST", "JSON_DIFF", "JSON_PATH", "ARRAY_CHANGES_BY", "MERGE_INTERVALS",
    "NORMALIZE_UNICODE", "CASEFOLD", "REGEX_CAPTURE", "PARSE_CSV", "TO_CSV", "BUILD_URL", "TEMPLATE", "OBJECT_COMPACT", "ARRAY_INSERT_AT", "ARRAY_MOVE", "NATURAL_SORT", "TRUNCATE_WORDS",
    "PIVOT", "CROSS_TAB", "UNPIVOT", "MOVING_SUM", "WEIGHTED_PERCENTILE", "GAP_FILL",
    "COALESCE_EMPTY", "BLANK_TO_NULL", "COMPACT", "FLATTEN_OBJECT", "UNFLATTEN_OBJECT",
    "IS_IP", "IS_IPV6", "CIDR_CONTAINS", "JSON_PATCH", "MERGE_PATCH", "RENAME_KEYS",
    "UUIDV7_TIMESTAMP", "ULID_TIMESTAMP", "SEMVER_COMPARE", "SEMVER_SATISFIES",
    "NORMALIZE_PHONE", "IS_PHONE", "PHONE_COUNTRY", "SLIDING_WINDOW", "SUM_BY", "PARTITION", "TOP_K", "SESSIONIZE",
    "MOVING_AVG", "EMA", "PCT_CHANGE", "CUMULATIVE_SUM", "WIDTH_BUCKET", "HISTOGRAM",
    // json / encoding / hashing
    "JSON_PARSE", "PARSE_JSON", "JSON_STRINGIFY", "TO_JSON", "JSON_STRINGIFY_PRETTY",
    "JSON_POINTER", "MD5", "SHA256", "SHA512", "BASE64_ENCODE", "TO_BASE64", "BASE64_DECODE",
    "FROM_BASE64", "HEX_ENCODE", "TO_HEX", "HEX_DECODE", "FROM_HEX", "HMAC_SHA256",
    // dates with an explicit timestamp argument (never NOW / DATE_NOW / HUMAN_TIME)
    "DATE_YEAR", "DATE_MONTH", "DATE_DAY", "DATE_HOUR", "DATE_MINUTE", "DATE_SECOND",
    "DATE_MILLISECOND", "DATE_DAYOFWEEK", "DATE_DAYOFYEAR", "DATE_WEEK", "DATE_ISOWEEK",
    "DATE_ISOWEEKYEAR", "DATE_QUARTER", "DATE_LEAPYEAR", "DATE_COMPARE", "DATE_ISO8601",
    "DATE_TIMESTAMP", "DATE_FORMAT", "DATE_PARSE", "DATE_TRUNC", "DATE_END_OF", "DATE_SERIES", "DATE_ROUND", "DATE_DAYS_IN_MONTH",
    "DATE_ADD", "DATE_SUBTRACT", "DATE_SUB", "DATE_DIFF", "DURATION", "TIME_BUCKET",
    "DATE_OVERLAPS", "DATE_BUSINESS_DAYS", "DATE_ADD_BUSINESS_DAYS",
    // geometry (pure computations on their arguments)
    "DISTANCE", "GEO_DISTANCE", "GEO_EQUALS", "GEO_WITHIN", "GEO_POINT", "GEO_LINESTRING",
    "GEO_POLYGON", "GEO_MULTIPOINT", "GEO_MULTILINESTRING", "GEO_MULTIPOLYGON", "GEO_CONTAINS",
    "GEO_INTERSECTS", "GEO_IN_RANGE", "GEO_AREA",
    // vectors (pure maths on literal vectors)
    "VECTOR_SIMILARITY", "VECTOR_NORMALIZE", "VECTOR_DISTANCE", "VECTOR_AVG","VECTOR_CENTROID", "MMR",
    // statistics of pairs, events and series
    "CORR", "COVAR_POP", "COVAR_SAMP", "REGR_SLOPE", "REGR_INTERCEPT", "REGR_R2",
    "FUNNEL", "RETENTION", "LTTB", "TIME_WEIGHTED_AVG", "ZSCORE",
    // more geometry
    "GEO_CENTROID", "GEO_BBOX", "GEO_LENGTH", "GEO_BEARING", "GEOHASH_ENCODE", "GEOHASH_DECODE",
    // more text, validators and membership (never CRON_NEXT / CRON_MATCHES:
    // without a date they read the clock)
    "TEXT_CHUNK", "STRIP_HTML", "JARO_WINKLER", "SNAKE_CASE", "CAMEL_CASE", "KEBAB_CASE",
    "FORMAT", "NUMBER_TO_WORDS", "REGEX_COUNT", "IS_VAT", "IS_BIC", "IS_NIR", "HOLIDAYS",
    "CONTAINS_ANY", "CONTAINS_ALL", "HMAC_SHA512",
];

/// True when `name` (case-insensitively) is on [`PURE_FUNCTIONS`] and takes
/// at least one argument where a zero-argument form would read the clock
/// (`DATE_*` with no timestamp is not allowed to fold).
pub fn is_pure_function(name: &str, arg_count: usize) -> bool {
    let upper = name.to_ascii_uppercase();
    if upper.starts_with("DATE_") && arg_count == 0 {
        return false;
    }
    PURE_FUNCTIONS.contains(&upper.as_str())
}

/// True when `v` is small enough to inline into the plan.
fn within_fold_budget(v: &Value) -> bool {
    fn walk(v: &Value, nodes: &mut usize, bytes: &mut usize) -> bool {
        *nodes += 1;
        if *nodes > MAX_FOLDED_NODES {
            return false;
        }
        match v {
            Value::String(s) => {
                *bytes += s.len();
                *bytes <= MAX_FOLDED_BYTES
            }
            Value::Array(a) => a.iter().all(|x| walk(x, nodes, bytes)),
            Value::Object(o) => o.iter().all(|(k, x)| {
                *bytes += k.len();
                *bytes <= MAX_FOLDED_BYTES && walk(x, nodes, bytes)
            }),
            _ => true,
        }
    }
    let (mut nodes, mut bytes) = (0, 0);
    walk(v, &mut nodes, &mut bytes)
}

fn literal_i64(e: &Expression) -> Option<i64> {
    match e {
        Expression::Literal(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        _ => None,
    }
}

impl<'a> QueryExecutor<'a> {
    /// Fold constant subtrees of `query` in place (recursing into subqueries,
    /// CTEs and set-operation operands) using this executor's bind variables.
    /// Returns the number of subtrees replaced by a literal.
    ///
    /// Call it on a *clone* of a cached/parsed query: the folded tree bakes in
    /// the bind variables of this execution.
    pub fn fold_constants(&self, query: &mut Query) -> usize {
        self.fold_for_plan(query).unwrap_or(0)
    }

    /// [`Self::fold_constants`], failing when a `SORT expr @dir` names a
    /// direction that is missing or neither `"ASC"` nor `"DESC"`.
    pub fn fold_for_plan(&self, query: &mut Query) -> DbResult<usize> {
        self.fold_plan_details(query).map(|(folded, _)| folded)
    }

    pub(super) fn fold_plan_details(&self, query: &mut Query) -> DbResult<(usize, usize)> {
        let mut folder = Folder {
            memberships: 0,
            exec: self,
            empty: super::types::Context::default(),
            folded: 0,
            error: None,
        };
        folder.query(query);
        match folder.error {
            Some(e) => Err(e),
            None => Ok((folder.folded, folder.memberships)),
        }
    }

    /// The copy of `query` to plan and run, when its plan depends on its bind
    /// variables: a `SORT expr @dir`, or an `AND` / `OR` in a condition with
    /// a side that holds no row variable (`@show OR d.auto != true`,
    /// `LENGTH(@ids) == 0 OR d._key IN @ids`). Those are simplified as the
    /// values make them (`const_fold.rs`) before a plan is chosen, so the
    /// optional filter does not cost the index or the stored-bytes read. The
    /// parsed tree is shared by every request whatever its values (the parse
    /// cache): it is never changed, and the copy lives for this run only.
    /// `None` when nothing depends on them.
    pub(in crate::sdbql::executor) fn bound_plan_copy(
        &self,
        query: &Query,
    ) -> DbResult<Option<Query>> {
        if !plan_depends_on_binds(self, query) {
            return Ok(None);
        }
        let mut copy = query.clone();
        self.fold_for_plan(&mut copy)?;
        Ok(Some(copy))
    }
}

/// Whether some part of the plan of `query` (subqueries, CTEs and set
/// operands included) depends on the values of its bind variables: see
/// [`QueryExecutor::bound_plan_copy`].
fn plan_depends_on_binds(exec: &QueryExecutor<'_>, query: &Query) -> bool {
    let has_bound_sort = |q: &Query| {
        q.sort_clause
            .as_ref()
            .is_some_and(|s| !s.bound_directions.is_empty())
    };
    fn queries_any(q: &Query, pred: &dyn Fn(&Query) -> bool) -> bool {
        pred(q)
            || q.set_operations
                .iter()
                .any(|op| queries_any(&op.query, pred))
            || q.with_clause
                .as_ref()
                .is_some_and(|w| w.ctes.iter().any(|c| queries_any(&c.query, pred)))
            || query_any_expression(q, &mut |e| match e {
                Expression::Subquery(sub) => pred(sub),
                _ => false,
            })
    }
    queries_any(query, &has_bound_sort)
        || query_any_expression(query, &mut |e| match e {
            Expression::Ternary { condition, .. } => is_row_free(condition),
            Expression::BinaryOp {
                left,
                op: BinaryOperator::And | BinaryOperator::Or,
                right,
            } => is_row_free(left) || is_row_free(right),
            Expression::FunctionCall { name, args } => {
                matches!(name.as_str(), "POSITION" | "CONTAINS_ARRAY")
                    || (name == "CONTAINS" && args.len() == 2 && known_membership(exec, args))
            }
            Expression::BinaryOp { left, right, .. } => {
                [left.as_ref(), right.as_ref()].iter().any(|side| {
                    matches!(side, Expression::FunctionCall { name, args }
                        if name == "INDEX_OF" && args.len() == 2 && known_membership(exec, args))
                })
            }
            _ => false,
        })
}

/// Only a known array can move behind the needle. In particular,
/// preserve missing binds, non-array errors and the text form of CONTAINS.
fn known_membership(exec: &QueryExecutor<'_>, args: &[Expression]) -> bool {
    let [array, Expression::FieldAccess(..) | Expression::Variable(_), ..] = args else {
        return false;
    };
    match array {
        Expression::BindVariable(k) => exec.bind_vars.get(k).is_some_and(Value::is_array),
        Expression::Literal(Value::Array(_)) => true,
        _ => false,
    }
}

fn membership_expr(args: &mut Vec<Expression>, op: BinaryOperator) -> Expression {
    let mut operands = std::mem::take(args).into_iter();
    let right = Box::new(operands.next().unwrap());
    let left = Box::new(operands.next().unwrap());
    Expression::BinaryOp { left, op, right }
}

/// A first position is -1 or a nonnegative integer. Only comparisons
/// separating these two cases are equivalent to IN or NOT IN. In
/// particular, position > 0 excludes a match at the first element.
fn position_test(
    exec: &QueryExecutor<'_>,
    left: &mut Expression,
    op: &BinaryOperator,
    right: &mut Expression,
) -> Option<Expression> {
    use BinaryOperator::*;
    let (name, args, bound, reversed) = match (left, right) {
        (Expression::FunctionCall { name, args }, Expression::Literal(n)) => (name, args, n, false),
        (Expression::Literal(n), Expression::FunctionCall { name, args }) => (name, args, n, true),
        _ => return None,
    };
    match (name.as_str(), args.as_slice()) {
        ("INDEX_OF", [_, _]) => {}
        ("POSITION", [_, _, Expression::Literal(flag)]) if to_bool(flag) => {}
        _ => return None,
    }
    let test = match (bound.as_f64()?, op, reversed) {
        (0.0, GreaterThanOrEqual, false)
        | (0.0, LessThanOrEqual, true)
        | (-1.0, GreaterThan, false)
        | (-1.0, LessThan, true)
        | (-1.0, NotEqual, _) => In,
        (0.0, LessThan, false)
        | (0.0, GreaterThan, true)
        | (-1.0, LessThanOrEqual, false)
        | (-1.0, GreaterThanOrEqual, true)
        | (-1.0, Equal, _) => NotIn,
        _ => return None,
    };
    known_membership(exec, args).then(|| membership_expr(args, test))
}

/// An expression that reads no row variable: a literal, a bind variable, or
/// a pure function or operator of those. Folding decides whether its value is
/// known before the run.
fn is_row_free(e: &Expression) -> bool {
    !expression_any(e, &mut |x| {
        matches!(
            x,
            Expression::Variable(_) | Expression::Subquery(_) | Expression::Lambda { .. }
        )
    })
}

struct Folder<'e, 'a> {
    exec: &'e QueryExecutor<'a>,
    empty: super::types::Context,
    folded: usize,
    memberships: usize,
    /// The first `SORT … @dir` that could not be resolved.
    error: Option<DbError>,
}

impl Folder<'_, '_> {
    fn query(&mut self, q: &mut Query) {
        if let Some(with) = &mut q.with_clause {
            for cte in &mut with.ctes {
                self.query(&mut cte.query);
            }
        }
        for l in &mut q.let_clauses {
            self.expr(&mut l.expression);
        }
        // `for_clauses` and `filter_clauses` repeat the body's FORs and
        // FILTERs: fold the body, then copy them over again (cheap, the
        // subqueries are shared), rather than fold each twice, which doubled
        // the work at every level of nesting (card #1178).
        let legacy = q.body_clauses.is_empty();
        if legacy {
            for f in &mut q.for_clauses {
                self.for_clause(f);
            }
        }
        for j in &mut q.join_clauses {
            self.join(j);
        }
        if legacy {
            for f in &mut q.filter_clauses {
                self.expr(&mut f.expression);
                self.simplify_condition(&mut f.expression);
            }
        }
        if let Some(s) = &mut q.sort_clause {
            for (e, _) in &mut s.fields {
                self.expr(e);
            }
            self.resolve_sort_directions(s);
        }
        if let Some(l) = &mut q.limit_clause {
            for (_, e) in &mut l.facets {
                self.expr(e);
            }
            if let Some(e) = &mut l.page_filter {
                self.expr(e);
            }
            self.expr(&mut l.offset);
            if let Some(c) = &mut l.count {
                self.expr(c);
            }
        }
        if let Some(r) = &mut q.return_clause {
            self.expr(&mut r.expression);
        }
        if let Some(qualify) = &mut q.qualify {
            self.expr(qualify);
            self.simplify_condition(qualify);
        }
        for l in &mut q.post_limit_lets {
            self.expr(&mut l.expression);
        }
        for clause in &mut q.body_clauses {
            self.body_clause(clause);
        }
        if !legacy {
            q.for_clauses = q
                .body_clauses
                .iter()
                .filter_map(|c| match c {
                    BodyClause::For(f) => Some(f.clone()),
                    _ => None,
                })
                .collect();
            q.filter_clauses = q
                .body_clauses
                .iter()
                .filter_map(|c| match c {
                    BodyClause::Filter(f) => Some(f.clone()),
                    _ => None,
                })
                .collect();
        }
        for op in &mut q.set_operations {
            self.query(&mut op.query);
        }
        // `create_materialized_view_clause` is deliberately skipped: its query
        // is a stored definition, not something this execution runs.
    }

    fn for_clause(&mut self, f: &mut ForClause) {
        if let Some(src) = &mut f.source_expression {
            match src {
                // Keep `FOR i IN a..b` recognisable; fold only the bounds.
                Expression::Range(a, b) => {
                    self.expr(a);
                    self.expr(b);
                }
                other => {
                    self.expr(other);
                }
            }
        }
        if let Some(st) = &mut f.system_time {
            self.expr(st);
        }
        match &mut f.valid_time {
            Some(ValidTimeSpec::AsOf(e)) => {
                self.expr(e);
            }
            Some(ValidTimeSpec::Range { from, to }) => {
                self.expr(from);
                self.expr(to);
            }
            None => {}
        }
        if let Some(sample) = &mut f.sample {
            match sample {
                SampleSpec::Count(expr) | SampleSpec::Percent(expr) => {
                    self.expr(expr);
                }
            }
        }
    }

    /// `SORT expr @dir`: the direction from the bind variable, `"ASC"` or
    /// `"DESC"` in any case. Anything else is an error rather than a guess.
    fn resolve_sort_directions(&mut self, s: &mut SortClause) {
        for (position, name) in std::mem::take(&mut s.bound_directions) {
            let ascending = match self.exec.bind_vars.get(name.as_str()) {
                Some(Value::String(dir)) if dir.eq_ignore_ascii_case("asc") => Ok(true),
                Some(Value::String(dir)) if dir.eq_ignore_ascii_case("desc") => Ok(false),
                Some(other) => Err(DbError::ExecutionError(format!(
                    "SORT direction @{name} must be \"ASC\" or \"DESC\", not {}",
                    other.to_string().chars().take(60).collect::<String>()
                ))),
                None => Err(DbError::ExecutionError(format!(
                    "Bind variable '@{name}' not found. Did you forget to pass it in bindVars?"
                ))),
            };
            match ascending {
                Ok(ascending) => {
                    if let Some(field) = s.fields.get_mut(position) {
                        field.1 = ascending;
                    }
                }
                Err(e) => {
                    self.error.get_or_insert(e);
                }
            }
        }
    }

    /// A condition (FILTER, SEARCH, QUALIFY, a JOIN's ON, PRUNE) read for its
    /// truth only: an `AND` / `OR` with a side known before the run is
    /// replaced by what that side leaves. `@show OR e` is `e` when `@show` is
    /// false and `true` when it is true; `@x AND e` the reverse. Outside a
    /// condition `false OR e` is `TO_BOOL(e)`, not `e`, so only conditions
    /// are simplified.
    fn simplify_condition(&mut self, e: &mut Expression) {
        let Expression::BinaryOp { left, op, right } = e else {
            return;
        };
        let and = match op {
            BinaryOperator::And => true,
            BinaryOperator::Or => false,
            _ => return,
        };
        self.simplify_condition(left);
        self.simplify_condition(right);
        let known = |side: &Expression| -> Option<bool> {
            match side {
                Expression::Literal(v) => Some(to_bool(v)),
                Expression::BindVariable(name) => {
                    self.exec.bind_vars.get(name.as_str()).map(to_bool)
                }
                _ => None,
            }
        };
        let (known_side, other) = match (known(left), known(right)) {
            (Some(k), _) => (
                k,
                std::mem::replace(right.as_mut(), Expression::Literal(Value::Null)),
            ),
            (None, Some(k)) => (
                k,
                std::mem::replace(left.as_mut(), Expression::Literal(Value::Null)),
            ),
            (None, None) => return,
        };
        // AND with a false side, OR with a true one: the side decides.
        *e = if known_side != and {
            Expression::Literal(Value::Bool(known_side))
        } else {
            other
        };
        self.folded += 1;
    }

    fn join(&mut self, j: &mut JoinClause) {
        self.expr(&mut j.condition);
        self.simplify_condition(&mut j.condition);
        if let Some(asof) = &mut j.asof {
            self.expr(&mut asof.left_time);
            self.expr(&mut asof.right_time);
            if let Some(t) = &mut asof.tolerance {
                self.expr(t);
            }
        }
    }

    fn body_clause(&mut self, clause: &mut BodyClause) {
        match clause {
            BodyClause::For(f) => self.for_clause(f),
            BodyClause::Let(l) => {
                self.expr(&mut l.expression);
            }
            BodyClause::Filter(f) | BodyClause::Search(f) => {
                self.expr(&mut f.expression);
                self.simplify_condition(&mut f.expression);
            }
            BodyClause::Insert(i) => {
                self.expr(&mut i.document);
            }
            BodyClause::Update(u) => {
                self.expr(&mut u.selector);
                self.expr(&mut u.changes);
            }
            BodyClause::Upsert(u) => {
                self.expr(&mut u.search);
                self.expr(&mut u.insert);
                self.expr(&mut u.update);
            }
            BodyClause::Remove(r) => {
                self.expr(&mut r.selector);
            }
            BodyClause::Join(j) => self.join(j),
            BodyClause::GraphTraversal(g) => {
                self.expr(&mut g.start_vertex);
                if let Some(p) = &mut g.prune {
                    self.expr(p);
                    self.simplify_condition(p);
                }
            }
            BodyClause::ShortestPath(s) => {
                self.expr(&mut s.start_vertex);
                self.expr(&mut s.end_vertex);
            }
            BodyClause::Collect(c) => {
                for (_, e) in &mut c.group_vars {
                    self.expr(e);
                }
                for a in &mut c.aggregates {
                    if let Some(e) = &mut a.argument {
                        self.expr(e);
                    }
                    for e in &mut a.options {
                        self.expr(e);
                    }
                }
            }
            #[allow(unreachable_patterns)]
            _ => {}
        }
    }

    /// Fold `e` bottom-up. Returns true when `e` is (now) constant for the
    /// query — a literal or a bound bind variable.
    fn expr(&mut self, e: &mut Expression) -> bool {
        let exec = self.exec;
        let foldable = match e {
            Expression::Literal(_) => return true,
            // A bound bind variable is constant, but is not inlined on its
            // own: `IN @ids` is already served from the bind map.
            Expression::BindVariable(name) => return exec.bind_vars.contains_key(name.as_str()),
            Expression::Variable(_) => return false,

            Expression::FieldAccess(base, _)
            | Expression::OptionalFieldAccess(base, _)
            | Expression::ArraySpreadAccess(base, _) => self.expr(base),
            Expression::DynamicFieldAccess(a, b) | Expression::ArrayAccess(a, b) => {
                let ca = self.expr(a);
                let cb = self.expr(b);
                ca && cb
            }
            Expression::BinaryOp { left, op, right } => {
                let cl = self.expr(left);
                let cr = self.expr(right);
                if let Some(test) = position_test(exec, left, op, right) {
                    *e = test;
                    self.memberships += 1;
                    return false;
                }
                cl && cr && !matches!(op, BinaryOperator::SemanticMatch)
            }
            Expression::UnaryOp { operand, .. } => self.expr(operand),
            Expression::Object(fields) => {
                let mut all = true;
                for (_, v) in fields.iter_mut() {
                    all &= self.expr(v);
                }
                all
            }
            Expression::Array(items) => {
                let mut all = true;
                for v in items.iter_mut() {
                    all &= self.expr(v);
                }
                all
            }
            Expression::Range(a, b) => {
                let ca = self.expr(a);
                let cb = self.expr(b);
                ca && cb
                    && match (literal_i64(a), literal_i64(b)) {
                        (Some(x), Some(y)) => y
                            .checked_sub(x)
                            .and_then(i64::checked_abs)
                            .is_some_and(|n| n <= MAX_FOLDED_RANGE),
                        _ => false,
                    }
            }
            Expression::FunctionCall { name, args } => {
                let mut all = true;
                for a in args.iter_mut() {
                    all &= self.expr(a);
                }
                let boolean = matches!(name.as_str(), "POSITION" | "CONTAINS_ARRAY" | "CONTAINS")
                    && (args.len() == 2
                        || (name == "POSITION"
                            && args.len() == 3
                            && matches!(&args[2], Expression::Literal(Value::Bool(false)))));
                if !all && boolean && known_membership(exec, args) {
                    *e = membership_expr(args, BinaryOperator::In);
                    self.memberships += 1;
                    return false;
                }
                all && is_pure_function(name, args.len())
            }
            Expression::Pipeline { left, right } => {
                let cl = self.expr(left);
                // Fold the right call's *arguments* only: the call itself is
                // missing its first argument (the piped value).
                match &mut **right {
                    Expression::FunctionCall { name, args } => {
                        let mut all = true;
                        for a in args.iter_mut() {
                            all &= self.expr(a);
                        }
                        cl && all && is_pure_function(name, args.len() + 1)
                    }
                    other => {
                        self.expr(other);
                        false
                    }
                }
            }
            Expression::Ternary {
                condition,
                true_expr,
                false_expr,
            } => {
                let c = self.expr(condition);
                // Resolve the selector once, even when the chosen field is
                // row-dependent. Keep eager window extraction and mutation
                // classification intact, including in the unchosen branch.
                if c {
                    if let Some(v) = exec.resolve_ref(condition, &self.empty) {
                        let (selected, unused) = if to_bool(v) {
                            (true_expr.as_mut(), false_expr.as_ref())
                        } else {
                            (false_expr.as_mut(), true_expr.as_ref())
                        };
                        if !expression_mutates(unused)
                            && !super::contains_window_functions(unused)
                            && !expression_any(unused, &mut |e| {
                                matches!(e, Expression::Subquery(_))
                            })
                        {
                            let constant = self.expr(selected);
                            *e = std::mem::replace(selected, Expression::Literal(Value::Null));
                            self.folded += 1;
                            return constant;
                        }
                    }
                }
                let t = self.expr(true_expr);
                let f = self.expr(false_expr);
                c && t && f
            }
            Expression::Case {
                operand,
                when_clauses,
                else_clause,
            } => {
                let mut all = true;
                if let Some(o) = operand {
                    all &= self.expr(o);
                }
                for (w, t) in when_clauses.iter_mut() {
                    all &= self.expr(w);
                    all &= self.expr(t);
                }
                if let Some(x) = else_clause {
                    all &= self.expr(x);
                }
                all
            }
            Expression::TemplateString { parts } => {
                let mut all = true;
                for p in parts.iter_mut() {
                    if let TemplateStringPart::Expression(x) = p {
                        all &= self.expr(x);
                    }
                }
                all
            }
            Expression::Lambda { body, .. } => {
                // Parameters are Variables, so only parameter-free parts fold.
                self.expr(body);
                false
            }
            Expression::Subquery(q) => {
                // Shared with the parser's copy of its clause: folded in a
                // copy of its own when another holder remains.
                self.query(std::sync::Arc::make_mut(q));
                false
            }
            // Window calls (and any variant added later) are left as written.
            #[allow(unreachable_patterns)]
            _ => false,
        };

        if !foldable {
            return false;
        }
        // A bare `[literal, ...]` of bind variables etc. is worth folding; a
        // node whose children are all literals already is too. Evaluate once.
        match exec.evaluate_expr_with_context(e, &self.empty) {
            Ok(v) if within_fold_budget(&v) => {
                *e = Expression::Literal(v);
                self.folded += 1;
                true
            }
            // Error: leave it for run time, where it may never be evaluated.
            // Too large: keep the expression as written.
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_excludes_nondeterministic_and_context_functions() {
        for f in [
            "RAND",
            "RANDOM",
            "RANDOM_INT",
            "NOW",
            "DATE_NOW",
            "DATE_NOW_ISO",
            "UUID",
            "UUIDV4",
            "UUID_V7",
            "NANOID",
            "ULID",
            "RANDOM_TOKEN",
            "SAMPLE",
            "DOCUMENT",
            "COLLECTION_COUNT",
            "FULLTEXT",
            "NEAR",
            "VECTOR_SEARCH",
            "HYBRID_SEARCH",
            "SEARCH_INDEX",
            "EMBED",
            "EXTRACT",
            "LLM",
            "CLASSIFY",
            "RERANK",
            "CURRENT_USER",
            "CURRENT_ROLES",
            "CAN",
            "ROW_POLICY",
            "APPLY",
            "CALL",
            "SLEEP",
            "ARGON2_HASH",
            "ARGON2_VERIFY",
            "BCRYPT_VERIFY",
            "HUMAN_TIME",
            "CRON_NEXT",
            "CRON_MATCHES",
            "CONNECTED_COMPONENTS",
            "BETWEENNESS",
            "CLOSENESS",
            "TRIANGLE_COUNT",
            "RANGE",
            "REPEAT",
            "NEIGHBORS",
            "PAGERANK",
            "BM25",
            "CREATE_VIEW",
            "DROP_GRAPH",
            "ASSERT",
        ] {
            assert!(!is_pure_function(f, 1), "{f} must not be foldable");
        }
    }

    #[test]
    fn date_functions_without_arguments_do_not_fold() {
        assert!(is_pure_function("DATE_YEAR", 1));
        assert!(!is_pure_function("DATE_YEAR", 0));
        assert!(is_pure_function("lower", 1));
    }

    #[test]
    fn fold_budget_rejects_large_values() {
        let big = Value::Array(
            (0..(MAX_FOLDED_NODES + 1))
                .map(|i| Value::from(i as u64))
                .collect(),
        );
        assert!(!within_fold_budget(&big));
        assert!(within_fold_budget(&serde_json::json!({"a": [1, 2, "x"]})));
    }

    /// Fold `q` with `binds`: how many subtrees became literals, and the
    /// folded query as JSON.
    fn folded(q: &str, binds: Value) -> (usize, Value) {
        let dir = tempfile::TempDir::new().unwrap();
        let engine = crate::storage::StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        let binds: std::collections::HashMap<String, Value> =
            serde_json::from_value(binds).unwrap();
        let exec = QueryExecutor::with_database_and_bind_vars(&engine, "d".to_string(), binds);
        let mut query = crate::sdbql::parser::parse(q).unwrap_or_else(|e| panic!("{q}: {e}"));
        let n = exec.fold_constants(&mut query);
        (n, serde_json::to_value(&query).unwrap())
    }

    /// Whether the folded query holds `want` as a literal.
    fn holds(tree: &Value, want: &Value) -> bool {
        match tree {
            Value::Object(o) => {
                o.get("Literal").is_some_and(|v| v == want) || o.values().any(|v| holds(v, want))
            }
            Value::Array(a) => a.iter().any(|v| holds(v, want)),
            _ => false,
        }
    }

    /// Each clause folds what it holds, and the count says how many
    /// subtrees became literals (card #1188: the clause walks and the count
    /// survived the mutation pass).
    #[test]
    fn every_clause_is_folded() {
        use serde_json::json;
        let none = json!({});
        for (q, n, want) in [
            ("LET x = LOWER(\"AB\") RETURN x", 1, json!("ab")),
            ("FOR d IN c FILTER d.n == 1 + 2 + 3 RETURN d", 2, json!(6)),
            ("FOR d IN c SORT UPPER(\"s\") LIMIT 1 + 1, 2 * 2 RETURN d", 3, json!("S")),
            ("RETURN CONCAT(\"a\", \"b\")", 1, json!("ab")),
            ("FOR d IN c LIMIT 1 LET y = UPPER(\"q\") RETURN y", 1, json!("Q")),
            ("INSERT {a: UPPER(\"x\")} INTO c", 2, json!({"a": "X"})),
            ("UPDATE CONCAT(\"k\", \"1\") WITH {v: 1 + 1} IN c", 3, json!({"v": 2})),
            (
                "UPSERT {k: LOWER(\"A\")} INSERT {k: \"a\"} UPDATE {n: 2 * 3} IN c",
                5,
                json!({"n": 6}),
            ),
            ("REMOVE CONCAT(\"k\", \"2\") IN c", 1, json!("k2")),
            (
                "FOR d IN c COLLECT g = LOWER(\"G\") AGGREGATE s = SUM(1 + 1) RETURN [g, s]",
                2,
                json!("g"),
            ),
            ("FOR x IN SORTED([3, 1, 2]) RETURN x", 2, json!([1, 2, 3])),
            ("FOR i IN 1 + 1..2 + 3 RETURN i", 2, json!(5)),
            ("LET s = (FOR i IN [1, 2] RETURN i * (2 + 3)) RETURN s", 2, json!(5)),
            ("RETURN {a: 1}.a", 2, json!(1)),
            ("RETURN [1, 2][1]", 2, json!(2)),
            ("RETURN 1 == 1 ? \"y\" : \"n\"", 2, json!("y")),
            ("RETURN NOT (1 == 2)", 2, json!(true)),
            ("RETURN \"a\" |> UPPER()", 1, json!("A")),
            ("RETURN 1..3", 1, json!([1, 2, 3])),
            ("RETURN 1.0..3.0", 1, json!([1, 2, 3])),
            (
                "WITH t AS (FOR d IN c FILTER d.k == UPPER(\"w\") RETURN d) FOR x IN t RETURN x",
                1,
                json!("W"),
            ),
            (
                "FOR a IN c1 RETURN a.x UNION FOR b IN c2 FILTER b.k == LOWER(\"U\") RETURN b.y",
                1,
                json!("u"),
            ),
            (
                "FOR v IN 1..2 OUTBOUND CONCAT(\"c/\", \"1\") edges PRUNE 1 == 2 RETURN v",
                2,
                json!("c/1"),
            ),
            (
                "FOR v IN OUTBOUND SHORTEST_PATH CONCAT(\"c/\", \"1\") TO CONCAT(\"c/\", \"2\") edges RETURN v",
                2,
                json!("c/2"),
            ),
        ] {
            let (got, tree) = folded(q, none.clone());
            assert_eq!(got, n, "{q}: {tree}");
            assert!(holds(&tree, &want), "{q}: no {want} in {tree}");
        }
        // A FOR over a range keeps its range, bounds folded.
        let (_, tree) = folded("FOR i IN 1 + 1..2 + 3 RETURN i", none.clone());
        assert!(tree.to_string().contains("Range"), "{tree}");
    }

    /// A node with one part that is not constant stays as written, its
    /// constant parts folded; and the arms the first tests left: CASE, a
    /// template, a lambda's body, a LET inside the body, a JOIN (card
    /// #1188).
    #[test]
    fn a_partly_constant_node_folds_only_its_constant_parts() {
        use serde_json::json;
        let none = json!({});
        for (q, n) in [
            ("FOR d IN c RETURN {a: d.x, b: 1 + 1}", 1),
            ("FOR d IN c RETURN [d.x, 1 + 1]", 1),
            ("FOR d IN c RETURN CONCAT(d.x, UPPER(\"a\"))", 1),
            ("FOR d IN c RETURN d.x |> CONCAT(UPPER(\"a\"))", 1),
            ("FOR d IN c RETURN \"a\" |> CONCAT(d.x)", 0),
            ("FOR d IN c RETURN d.x ? 1 + 1 : 2", 1),
            ("FOR d IN c RETURN 1 == 1 ? d.x : 2", 2),
            ("FOR d IN c RETURN 1 == 1 ? 2 : d.x", 2),
            ("FOR d IN c RETURN CASE WHEN d.x THEN 1 + 1 ELSE 2 END", 1),
            ("FOR d IN c RETURN CASE WHEN 1 == 1 THEN d.x ELSE 2 END", 1),
            ("FOR d IN c RETURN CASE WHEN 1 == 1 THEN 2 ELSE d.x END", 1),
            ("FOR d IN c RETURN CASE d.x WHEN 1 THEN 2 ELSE 3 END", 0),
            ("FOR d IN c RETURN $\"x${d.x}y${1 + 1}\"", 1),
            ("FOR d IN c RETURN {a: d.x}[\"a\"]", 0),
        ] {
            let (got, tree) = folded(q, none.clone());
            assert_eq!(got, n, "{q}: {tree}");
        }
        for (q, n, want) in [
            (
                "RETURN CASE WHEN 1 == 1 THEN \"y\" ELSE \"n\" END",
                2,
                json!("y"),
            ),
            (
                "RETURN CASE 2 WHEN 1 THEN \"a\" WHEN 2 THEN \"b\" END",
                1,
                json!("b"),
            ),
            ("RETURN $\"x${1 + 1}\"", 2, json!("x2")),
            ("FOR d IN c LET x = UPPER(\"a\") RETURN x", 1, json!("A")),
            (
                "FOR u IN users JOIN orders ON u._key == CONCAT(\"o\", \"1\") RETURN u",
                2,
                json!("o1"),
            ),
        ] {
            let (got, tree) = folded(q, none.clone());
            assert_eq!(got, n, "{q}: {tree}");
            assert!(holds(&tree, &want), "{q}: no {want} in {tree}");
        }
        // (The JOIN is held twice, in the body and among the joins: each
        // copy folds.)
        // A lambda's body folds; the lambda stays one.
        let (got, tree) = folded("RETURN MAP([1, 2], x -> x * (1 + 1))", none.clone());
        assert!(got >= 1, "{tree}");
        assert!(tree.to_string().contains("Lambda"), "{tree}");
        assert!(holds(&tree, &json!(2)), "{tree}");
        // The FORs and FILTERs the query lists apart are the folded ones.
        let (_, tree) = folded(
            "FOR d IN SORTED([2, 1]) FILTER d == 1 + 1 RETURN d",
            none.clone(),
        );
        assert!(holds(&tree["for_clauses"], &json!([1, 2])), "{tree}");
        assert!(holds(&tree["filter_clauses"], &json!(2)), "{tree}");
        // A piped call counts the piped value among its arguments: a DATE_
        // function given its timestamp that way folds.
        let (got, tree) = folded("RETURN \"2024-03-01\" |> DATE_YEAR()", none.clone());
        assert_eq!(got, 1, "{tree}");
        assert!(holds(&tree, &json!(2024)), "{tree}");
        // With an argument of its own as well: the piped value is one more,
        // not one fewer (a DATE_ call without its timestamp does not fold).
        let (got, tree) = folded(
            "RETURN \"2024-03-17\" |> DATE_TRUNC(\"month\")",
            none.clone(),
        );
        assert_eq!(got, 1, "{tree}");
        // A result past the budget is not inlined.
        let commas = ",".repeat(MAX_FOLDED_NODES);
        let (got, _) = folded("RETURN SPLIT(@s, \",\")", json!({"s": commas}));
        assert_eq!(got, 0, "a result of more than the budget was inlined");
    }

    /// What must not fold: variables, impure or unknown functions, an
    /// unbound bind variable, a range too long (card #1188).
    #[test]
    fn what_is_left_as_written() {
        use serde_json::json;
        for (q, binds, n) in [
            ("RETURN RAND() + 1", json!({}), 0),
            ("RETURN DATE_NOW()", json!({}), 0),
            ("FOR d IN c RETURN d.x + 1", json!({}), 0),
            ("RETURN LOWER(@q)", json!({}), 0),
            ("RETURN LOWER(@q)", json!({"q": "AB"}), 1),
            ("RETURN 1..20000", json!({}), 0),
            ("RETURN 20000..1", json!({}), 0),
            ("RETURN NO_SUCH_FUNCTION(1)", json!({}), 0),
        ] {
            let (got, tree) = folded(q, binds.clone());
            assert_eq!(got, n, "{q} with {binds}: {tree}");
        }
        assert_eq!(literal_i64(&Expression::Literal(json!(7))), Some(7));
        assert_eq!(literal_i64(&Expression::Literal(json!(2.9))), Some(2));
        assert_eq!(literal_i64(&Expression::Literal(json!("7"))), None);
    }

    /// The budget's edges: nodes counted from the root, string and key
    /// bytes counted.
    #[test]
    fn fold_budget_edges() {
        let of = |n: usize| Value::Array((0..n).map(|i| Value::from(i as u64)).collect());
        assert!(within_fold_budget(&of(MAX_FOLDED_NODES - 1)));
        assert!(!within_fold_budget(&of(MAX_FOLDED_NODES)));
        assert!(within_fold_budget(&Value::String(
            "x".repeat(MAX_FOLDED_BYTES)
        )));
        assert!(!within_fold_budget(&Value::String(
            "x".repeat(MAX_FOLDED_BYTES + 1)
        )));
        let mut wide = serde_json::Map::new();
        wide.insert("k".repeat(MAX_FOLDED_BYTES + 1), Value::Null);
        assert!(!within_fold_budget(&Value::Object(wide)));
    }
}
