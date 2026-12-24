//! Index optimization for SDBQL executor.
//!
//! This module contains index-related optimizations:
//! - extract_indexable_condition: Extract conditions that can use indexes
//! - extract_field_path: Extract field path from expression
//! - use_index_for_condition: Try to use index for condition lookup
//!
//! Beyond `==` and ranges, a FILTER conjunct can be served by an index when it
//! is `field IN <array>` (one equality lookup per distinct key), or
//! `field LIKE "abc%"` / `STARTS_WITH(field, "abc")` (a range scan over
//! `[abc, abd)` in the order-preserving index key space). Every index read
//! returns candidates that the caller re-checks against the full FILTER, so a
//! condition only needs to select a superset of its matches.
//!
//! `FOR … OPTIONS { indexHint, forceIndexHint }` is honoured through
//! [`IndexHint`] and [`QueryExecutor::lookup_index_for_filter_hinted`].
//!
//! A stage those leave to the scan gets a second, narrower try:
//! [`QueryExecutor::try_subquery_index_stage`] serves `==` / `IN` whose value
//! comes from a reusable subquery, only where the result equals the scan's.

use std::borrow::Cow;
use std::collections::HashSet;

use crate::storage::keyspace::KsDbExt;
use crate::storage::kv::{Direction, IterMode};
use serde_json::Value;

use super::types::{Context, IndexableCondition};
use super::QueryExecutor;
use crate::error::{DbError, DbResult};
use crate::sdbql::ast::*;
use crate::storage::index::{IndexSpec, IndexType};
use crate::storage::Collection;

#[derive(Clone, Debug)]
struct PostingKeys {
    keys: Vec<Vec<Value>>,
    all: bool,
}

pub(super) const AUTO_INDEX_CAP: usize = 16;

/// Largest `IN` list turned into per-key index lookups; a longer list is
/// cheaper as a scan with the (hashed) `IN` set.
const MAX_INDEXED_IN_KEYS: usize = 10_000;

/// Index hint from `FOR … OPTIONS { indexHint: …, forceIndexHint: … }`.
///
/// `names` are tried in order; the first that can serve a FILTER conjunct is
/// used. With `force`, a FILTER that none of them can serve is an error (as in
/// AQL) instead of falling back to the optimizer's own choice.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IndexHint {
    pub names: Vec<String>,
    pub force: bool,
}

impl IndexHint {
    /// Build from the parsed `FOR` options; `None` when no hint was given.
    pub fn from_options(index_hint: Option<&[String]>, force: bool) -> Option<Self> {
        let names: Vec<String> = index_hint.unwrap_or_default().to_vec();
        if names.is_empty() {
            return None;
        }
        Some(Self { names, force })
    }

    /// The hint of `for_clause`'s `OPTIONS`, if it names an index.
    pub fn of(for_clause: &crate::sdbql::ast::ForClause) -> Option<Self> {
        let options = for_clause.options.as_ref()?;
        Self::from_options(Some(&options.index_hint), options.force_index_hint)
    }

    /// Whether the read named `used` is one this hint asked for.
    pub(super) fn served_by(&self, used: &str) -> bool {
        self.names.iter().any(|n| n == used)
    }

    /// The error a forced hint that no named index can serve raises.
    pub(super) fn unserved_error(&self, collection: &Collection) -> DbError {
        DbError::ExecutionError(format!(
            "could not use index hint to serve query: none of [{}] on '{}' can serve the \
             FILTER (forceIndexHint is set)",
            self.names.join(", "),
            collection
                .name
                .rsplit(':')
                .next()
                .unwrap_or(&collection.name)
        ))
    }

    /// For EXPLAIN: the warning when the hint was given, not forced, and
    /// the read made (`used`, `None` for a scan) is not one it names.
    pub(super) fn unserved_warning(&self, collection: &str, used: Option<&str>) -> Option<String> {
        if self.force || used.is_some_and(|u| self.served_by(u)) {
            return None;
        }
        Some(format!(
            "`{collection}`: indexHint [{}] cannot serve the FILTER; the planner's own choice \
             is used",
            self.names.join(", ")
        ))
    }
}

/// The literal prefix of a LIKE pattern: the characters before the first
/// wildcard (`%`, `_`) or escape (`\`). `None` when that prefix is empty.
pub(super) fn like_literal_prefix(pattern: &str) -> Option<String> {
    let prefix: String = pattern
        .chars()
        .take_while(|c| !matches!(c, '%' | '_' | '\\'))
        .collect();
    (!prefix.is_empty()).then_some(prefix)
}

/// The smallest string greater than every string starting with `prefix`:
/// the prefix with its last incrementable character bumped (`abc` → `abd`).
/// `None` when every character is `char::MAX`.
pub(super) fn prefix_successor(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(c) = chars.pop() {
        let mut next = c as u32 + 1;
        while next <= char::MAX as u32 {
            if let Some(n) = char::from_u32(next) {
                chars.push(n);
                return Some(chars.into_iter().collect());
            }
            next += 1; // skip the surrogate gap
        }
    }
    None
}

/// An `IN` right-hand side that per-key lookups can serve: an array of
/// bounded length. A `null` in it is served only by an index that holds
/// nulls (a non-sparse one); `index_lookup_in` checks that.
fn in_list_is_indexable(value: &Value) -> bool {
    matches!(value, Value::Array(items) if items.len() <= MAX_INDEXED_IN_KEYS)
}

/// `value` as an index lookup takes it: a float that is a whole number
/// below 2^53 (`30.0`) as the integer. An integer stays as it is: through
/// an f64, `9007199254740993` became `9007199254740992` and the lookup
/// missed it (card #1190). The key codec gives `30` and `30.0` one key.
pub(in crate::sdbql::executor) fn normalized_index_value(value: &Value) -> Value {
    match value {
        Value::Number(n) if n.is_f64() => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 => {
                Value::Number(serde_json::Number::from(f as i64))
            }
            _ => value.clone(),
        },
        _ => value.clone(),
    }
}

fn is_range_op(op: &BinaryOperator) -> bool {
    matches!(
        op,
        BinaryOperator::LessThan
            | BinaryOperator::LessThanOrEqual
            | BinaryOperator::GreaterThan
            | BinaryOperator::GreaterThanOrEqual
    )
}

/// One AND'd conjunct as the composite planner reads it.
enum CompositeTerm {
    Eq(Value),
    /// `IN` list; unlike the single-field path it may hold `null`, which a
    /// composite index stores like any other value.
    In(Vec<Value>),
    Range(BinaryOperator, Value),
    /// `!=` (one value) or `NOT IN` (several).
    Not(Vec<Value>),
}

/// A bound of a key interval: `(value, inclusive)`, `None` when open.
type IntervalBound = Option<(Value, bool)>;

/// A read of an index by key intervals: a multi-field index planned by
/// [`composite_plan`], or the interval of a single field's ranges planned by
/// [`single_field_interval`].
struct CompositePlan {
    index: crate::storage::index::Index,
    /// The values each leading field may take, distinct by index encoding.
    eq_lists: Vec<Vec<Value>>,
    /// Disjoint, ordered intervals of the field after them, from its range
    /// and `!=` / `NOT IN` conditions. `None` when that field has none (one
    /// unbounded read); empty when they leave nothing (no read at all).
    next: Option<Vec<(IntervalBound, IntervalBound)>>,
    /// The FILTER rejects every row whose index fields are all null — the
    /// rows a sparse index leaves out — so a read with nothing fixed is
    /// exact on a sparse index too.
    nulls_rejected: bool,
}

impl CompositePlan {
    fn fields_used(&self) -> usize {
        self.eq_lists.len() + usize::from(self.next.is_some())
    }
}

fn complex(v: &Value) -> bool {
    matches!(v, Value::Array(_) | Value::Object(_))
}

/// `a` against `b` in index order (the key codec's byte order).
fn key_cmp(a: &Value, b: &Value) -> std::cmp::Ordering {
    crate::storage::codec::encode_key(a).cmp(&crate::storage::codec::encode_key(b))
}

/// Does `v` lie within `(lo, hi)`?
fn within(v: &Value, lo: &IntervalBound, hi: &IntervalBound) -> bool {
    use std::cmp::Ordering::*;
    let above = match lo {
        None => true,
        Some((l, inc)) => match key_cmp(v, l) {
            Greater => true,
            Equal => *inc,
            Less => false,
        },
    };
    let below = match hi {
        None => true,
        Some((h, inc)) => match key_cmp(v, h) {
            Less => true,
            Equal => *inc,
            Greater => false,
        },
    };
    above && below
}

/// An interval no value lies in.
fn empty_interval(lo: &IntervalBound, hi: &IntervalBound) -> bool {
    match (lo, hi) {
        (Some((l, li)), Some((h, hi))) => match key_cmp(l, h) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Equal => !(*li && *hi),
            std::cmp::Ordering::Less => false,
        },
        _ => false,
    }
}

/// The tightest bounds the AND'd range conditions of `terms` put on `field`
/// — every `<`, `<=`, `>`, `>=` on it, in any order, the field on either
/// side (`composite_terms` turns `x < f` into `f > x`) — as `(lower,
/// upper)`; on a tie, the exclusive bound. `None` when no range on `field`
/// has a scalar value (an array or object is ordered by the codec as JSON
/// text, so it bounds nothing).
fn range_bounds(
    field: &str,
    terms: &[(String, CompositeTerm)],
) -> Option<(IntervalBound, IntervalBound)> {
    use std::cmp::Ordering::*;
    let mut lower: IntervalBound = None;
    let mut upper: IntervalBound = None;
    let mut any = false;
    for (f, term) in terms {
        let CompositeTerm::Range(op, v) = term else {
            continue;
        };
        if f != field || complex(v) {
            continue;
        }
        any = true;
        let inclusive = matches!(
            op,
            BinaryOperator::GreaterThanOrEqual | BinaryOperator::LessThanOrEqual
        );
        let is_lower = matches!(
            op,
            BinaryOperator::GreaterThan | BinaryOperator::GreaterThanOrEqual
        );
        // Keep the tighter of two bounds; on a tie, the exclusive one.
        let slot = if is_lower { &mut lower } else { &mut upper };
        let tighter = match slot {
            None => true,
            Some((cur, cur_inc)) => match (key_cmp(v, cur), is_lower) {
                (Greater, true) | (Less, false) => true,
                (Equal, _) => *cur_inc && !inclusive,
                _ => false,
            },
        };
        if tighter {
            *slot = Some((v.clone(), inclusive));
        }
    }
    any.then_some((lower, upper))
}

/// The intervals of the field after the fixed ones: the tightest range
/// bounds, split around every excluded value. `None` when the field has no
/// usable condition.
fn next_field_intervals(
    field: &str,
    terms: &[(String, CompositeTerm)],
) -> Option<Vec<(IntervalBound, IntervalBound)>> {
    use std::cmp::Ordering::*;
    let bounds = range_bounds(field, terms);
    let mut constrained = bounds.is_some();
    let (lower, upper) = bounds.unwrap_or((None, None));
    let mut excluded: Vec<&Value> = Vec::new();
    for (f, term) in terms {
        let CompositeTerm::Not(values) = term else {
            continue;
        };
        if f != field {
            continue;
        }
        for v in values.iter().filter(|v| !complex(v)) {
            constrained = true;
            excluded.push(v);
        }
    }
    if !constrained {
        return None;
    }
    excluded.sort_by(|a, b| key_cmp(a, b));
    excluded.dedup_by(|a, b| key_cmp(a, b) == Equal);
    let mut intervals = vec![(lower, upper)];
    if empty_interval(&intervals[0].0, &intervals[0].1) {
        return Some(Vec::new());
    }
    for x in excluded {
        let mut split = Vec::with_capacity(intervals.len() + 1);
        for (lo, hi) in intervals {
            if within(x, &lo, &hi) {
                let left = (lo, Some((x.clone(), false)));
                let right = (Some((x.clone(), false)), hi);
                for part in [left, right] {
                    if !empty_interval(&part.0, &part.1) {
                        split.push(part);
                    }
                }
            } else {
                split.push((lo, hi));
            }
        }
        intervals = split;
    }
    Some(intervals)
}

/// Every composite read [`composite_plan`] makes of `terms`, one per index,
/// in [`best_composite_plan`]'s order of preference: most fields used, then
/// the shorter index, then the later index (`max_by_key` keeps the last of
/// equals), so that the first is the one it picks.
fn composite_plans(
    collection: &Collection,
    terms: &[(String, CompositeTerm)],
) -> Vec<CompositePlan> {
    if terms.is_empty() {
        return Vec::new();
    }
    let mut plans: Vec<CompositePlan> = collection
        .readable_indexes()
        .into_iter()
        .rev()
        .filter_map(|i| composite_plan(i, terms))
        .collect();
    plans.sort_by_key(|p| {
        std::cmp::Reverse((p.fields_used(), std::cmp::Reverse(p.index.fields.len())))
    });
    plans
}

/// The composite read [`composite_plan`] makes of `terms` with the index
/// using the most fields (at least `min_fields`), the shorter index on a tie;
/// only the index named `only` when given.
fn best_composite_plan(
    collection: &Collection,
    terms: &[(String, CompositeTerm)],
    only: Option<&str>,
    min_fields: usize,
) -> Option<CompositePlan> {
    if terms.is_empty() {
        return None;
    }
    collection
        .readable_indexes()
        .into_iter()
        .filter(|i| only.is_none_or(|name| i.name == name))
        .filter_map(|i| composite_plan(i, terms))
        .filter(|p| p.fields_used() >= min_fields)
        .max_by_key(|p| (p.fields_used(), std::cmp::Reverse(p.index.fields.len())))
}

/// A loop's rows read in the order of one field, planned by
/// [`QueryExecutor::plan_sorted_read`] and walked by
/// [`Collection::index_sorted_range`]: `index` ends with the sort field,
/// `eq_values` fix every field before it, and the sort field lies within
/// `lower` / `upper`.
pub(super) struct SortedReadPlan {
    pub(super) index: crate::storage::index::Index,
    pub(super) eq_values: Vec<Value>,
    lower: IntervalBound,
    upper: IntervalBound,
}

impl SortedReadPlan {
    /// The bounds on the sort field, as the storage reads take them.
    #[allow(clippy::type_complexity)]
    pub(super) fn bounds(&self) -> (Option<(&Value, bool)>, Option<(&Value, bool)>) {
        (
            self.lower.as_ref().map(|(v, inc)| (v, *inc)),
            self.upper.as_ref().map(|(v, inc)| (v, *inc)),
        )
    }

    /// The index entries the walk covers, counted up to `bound` (more means
    /// "at least that many").
    pub(super) fn entries(&self, collection: &Collection, bound: usize) -> usize {
        let (lower, upper) = self.bounds();
        if Collection::is_primary_index(&self.index) {
            return match Collection::primary_key_range(lower, upper) {
                Some((prefix, start, end)) => {
                    collection.count_key_range(&prefix, &start, &end, bound)
                }
                None => usize::MAX,
            };
        }
        let (prefix, start, end) = Collection::index_key_range(
            &self.index.name,
            self.index.fields.len(),
            &self.eq_values,
            lower,
            upper,
        );
        collection.count_key_range(&prefix, &start, &end, bound)
    }
}

/// Whether `plan` reads the range conditions on `field` (alone, or merged
/// into an interval) — the read a walk of `field`'s index in order replaces.
fn reads_range_of(plan: &ReadPlan, field: &str) -> bool {
    match plan {
        ReadPlan::Single(cond, _, _) => cond.field == field && is_range_op(&cond.op),
        ReadPlan::Composite(p) => {
            p.eq_lists.is_empty() && p.index.fields.first().is_some_and(|f| f == field)
        }
        _ => false,
    }
}

/// The value a FILTER's comparison stands for when the row it reads is not
/// there to evaluate: non-null, a scalar, matching nothing in particular.
const PLACEHOLDER_VALUE: &str = "<value from the outer row>";

/// `filter` with the value side of each AND'd / OR'd comparison replaced by a
/// non-null placeholder when it reads a variable other than `var` — what
/// [`QueryExecutor::plan_index_read`] needs to choose an index by the shape of
/// a correlated subquery's FILTER (`rel._key == doc.owner_id`) when no outer
/// row exists to evaluate it against. An `IN` gets a one-element array.
/// Anything else is kept as it is.
pub(super) fn with_placeholder_values(filter: &Expression, var: &str) -> Expression {
    let reads_other_vars = |e: &Expression| {
        !expression_references_var(e, var)
            && expression_any(e, &mut |x| matches!(x, Expression::Variable(_)))
    };
    let placeholder = |array: bool| {
        let lit = Expression::Literal(Value::String(PLACEHOLDER_VALUE.to_string()));
        if array {
            Expression::Array(vec![lit])
        } else {
            lit
        }
    };
    match filter {
        Expression::BinaryOp {
            left,
            op: op @ (BinaryOperator::And | BinaryOperator::Or),
            right,
        } => Expression::BinaryOp {
            left: Box::new(with_placeholder_values(left, var)),
            op: op.clone(),
            right: Box::new(with_placeholder_values(right, var)),
        },
        Expression::BinaryOp { left, op, right } => {
            let list = matches!(op, BinaryOperator::In | BinaryOperator::NotIn);
            let left_is_field = expression_references_var(left, var);
            let right_is_field = expression_references_var(right, var);
            Expression::BinaryOp {
                left: Box::new(if right_is_field && !list && reads_other_vars(left) {
                    placeholder(false)
                } else {
                    (**left).clone()
                }),
                op: op.clone(),
                right: Box::new(if left_is_field && reads_other_vars(right) {
                    placeholder(list)
                } else {
                    (**right).clone()
                }),
            }
        }
        Expression::FunctionCall { name, args }
            if name.eq_ignore_ascii_case("STARTS_WITH")
                && args.len() == 2
                && reads_other_vars(&args[1]) =>
        {
            Expression::FunctionCall {
                name: name.clone(),
                args: vec![args[0].clone(), placeholder(false)],
            }
        }
        other => other.clone(),
    }
}

/// What [`QueryExecutor::lookup_index_for_filter_limited`] would read for a
/// FILTER, decided without reading anything.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum PlannedRead {
    /// Served from these indexes (names joined by ` | ` for a union).
    Index(String),
    /// Possibly served; only the read tells (a geo radius, whose null check
    /// runs on the row).
    Maybe,
    /// No index serves it: the scan does.
    Scan,
}

/// A range of index keys: `(prefix, start, end)`, the keys in
/// `[start, end)` that start with `prefix`.
pub(super) type KeyRange = (Vec<u8>, Vec<u8>, Vec<u8>);

/// The key ranges `plan` reads, as `(prefix, start, end)`, in the order
/// [`QueryExecutor::run_composite`] reads them: one per combination of the
/// fixed fields' values (the last one varying fastest) and interval of the
/// next field. `None` when the index declines one of them.
fn composite_plan_ranges(collection: &Collection, plan: &CompositePlan) -> Option<Vec<KeyRange>> {
    let unbounded = [(None, None)];
    let intervals: &[(IntervalBound, IntervalBound)] = match &plan.next {
        Some(intervals) => intervals,
        None => &unbounded,
    };
    let mut out = Vec::new();
    if plan.eq_lists.iter().any(|l| l.is_empty()) {
        return Some(out);
    }
    for combo in combinations(&plan.eq_lists) {
        for (lo, hi) in intervals {
            out.push(collection.composite_key_range(
                &plan.index,
                &combo,
                lo.as_ref().map(|(v, inc)| (v, *inc)),
                hi.as_ref().map(|(v, inc)| (v, *inc)),
                plan.nulls_rejected,
            )?);
        }
    }
    Some(out)
}

/// One way to read a FILTER's candidate rows from indexes, chosen before
/// anything is read. The rows are a superset of the matches; the FILTER is
/// re-checked on each.
enum ReadPlan {
    /// A compound index: fixed leading fields, intervals of the next one.
    Composite(CompositePlan),
    /// A single-field (or primary key) read for one condition, with the name
    /// and type EXPLAIN reports.
    Single(IndexableCondition, String, String),
    /// Exact posting lookup with an optional leading equality.
    Posting(crate::storage::index::Index, PostingKeys),
    /// The documents holding a LIKE pattern's trigrams.
    Trigram(
        crate::storage::index::Index,
        std::collections::BTreeSet<String>,
    ),
    /// An `OR` conjunct read as the union of its branches.
    Union(Vec<Expression>),
}

/// Every combination of one value from each list, in order.
fn combinations(lists: &[Vec<Value>]) -> Vec<Vec<Value>> {
    let mut out: Vec<Vec<Value>> = vec![Vec::new()];
    for list in lists {
        out = out
            .into_iter()
            .flat_map(|prefix| {
                list.iter().map(move |v| {
                    let mut next = prefix.clone();
                    next.push(v.clone());
                    next
                })
            })
            .collect();
    }
    out
}

/// Whether the AND'd `terms` reject every row whose `field` is null or
/// missing — some term on it is false for null. A sparse index has no entry
/// for such rows, so a read of it returns every match only then.
fn rejects_null(field: &str, terms: &[(String, CompositeTerm)]) -> bool {
    terms
        .iter()
        .filter(|(f, _)| f == field)
        .any(|(_, term)| match term {
            CompositeTerm::Eq(v) => !v.is_null(),
            CompositeTerm::In(items) => !items.iter().any(Value::is_null),
            CompositeTerm::Range(op, v) => !matches!(
                super::helpers::evaluate_binary_op(&Value::Null, op, v),
                Ok(Value::Bool(true))
            ),
            CompositeTerm::Not(values) => values.iter().any(Value::is_null),
        })
}

/// Plan a read of `index` from the AND'd `terms`: the longest run of leading
/// fields each fixed by an `==` or an `IN`, then the range and `!=` / `NOT
/// IN` conditions on the next field as key intervals.
///
/// `None` when the index is not a regular one, when the reads multiply out
/// past [`MAX_INDEXED_IN_KEYS`], or when the index cannot be trusted with the
/// condition. A sparse index leaves out rows whose index fields are all null,
/// so for one the plan must fix at least one field, every combination of the
/// fixed values must have a non-null value — every row it matches is then
/// indexed whatever its other fields hold, which is what lets `!=` and a
/// range that admits null be read — and the index must have several fields
/// (a single-field one is the single-field path's). A non-sparse index holds
/// every document, so none of that applies: `== null`, `IN [null]` and a
/// `!=` on its first field are read from it.
fn composite_plan(
    index: crate::storage::index::Index,
    terms: &[(String, CompositeTerm)],
) -> Option<CompositePlan> {
    if !matches!(index.index_type, IndexType::Persistent | IndexType::Hash)
        || (index.sparse && index.fields.len() < 2)
    {
        return None;
    }
    let mut eq_lists: Vec<Vec<Value>> = Vec::new();
    for field in &index.fields {
        let on_field = || terms.iter().filter(|(f, _)| f == field).map(|(_, t)| t);
        let list = if let Some(CompositeTerm::Eq(v)) =
            on_field().find(|t| matches!(t, CompositeTerm::Eq(v) if !complex(v)))
        {
            vec![v.clone()]
        } else if let Some(CompositeTerm::In(items)) =
            on_field().find(|t| matches!(t, CompositeTerm::In(items) if !items.iter().any(complex)))
        {
            let mut seen = HashSet::with_capacity(items.len());
            items
                .iter()
                .filter(|v| seen.insert(crate::storage::codec::encode_key(v)))
                .cloned()
                .collect()
        } else {
            break;
        };
        eq_lists.push(list);
    }
    if index.sparse
        && (eq_lists.is_empty() || eq_lists.iter().all(|l| l.iter().any(Value::is_null)))
    {
        return None;
    }
    let next = index
        .fields
        .get(eq_lists.len())
        .and_then(|field| next_field_intervals(field, terms));
    // Nothing fixed and nothing bounded would read the whole index.
    if eq_lists.is_empty() && next.is_none() {
        return None;
    }
    let reads = eq_lists
        .iter()
        .map(Vec::len)
        .chain(next.as_ref().map(Vec::len))
        .try_fold(1usize, |acc, n| acc.checked_mul(n.max(1)))?;
    if reads > MAX_INDEXED_IN_KEYS {
        return None;
    }
    Some(CompositePlan {
        index,
        eq_lists,
        next,
        nulls_rejected: false,
    })
}

/// The single-field `index` read over one interval: the tightest bounds the
/// FILTER's range conditions (`terms`) put on its field, merged — `f >= lo
/// AND f < hi` reads `[lo, hi)`, not everything from one bound. `None` when
/// the field is not bounded on both sides (a lone bound is the single-field
/// range read's), when the index is not a regular one, or when the read
/// would miss rows: a sparse index has no entry for a null or missing value,
/// so it serves the interval only when the FILTER rejects null. The bounds
/// rank types as SDBQL does (`null < bool < number < string`), so an
/// interval read returns every row the conditions accept whatever the types
/// stored; the FILTER is re-checked on each.
fn single_field_interval(
    index: crate::storage::index::Index,
    terms: &[(String, CompositeTerm)],
) -> Option<CompositePlan> {
    let [field] = index.fields.as_slice() else {
        return None;
    };
    if !matches!(index.index_type, IndexType::Persistent | IndexType::Hash) {
        return None;
    }
    let (lower @ Some(_), upper @ Some(_)) = range_bounds(field, terms)? else {
        return None;
    };
    let nulls_rejected = rejects_null(field, terms);
    if index.sparse && !nulls_rejected {
        return None;
    }
    let next = if empty_interval(&lower, &upper) {
        Vec::new()
    } else {
        vec![(lower, upper)]
    };
    Some(CompositePlan {
        index,
        eq_lists: Vec::new(),
        next: Some(next),
        nulls_rejected,
    })
}

/// Single-field index on `field` whose entries live in the `idx:` key space.
fn regular_index_on(collection: &Collection, field: &str) -> Option<crate::storage::index::Index> {
    collection.readable_indexes().into_iter().find(|i| {
        i.fields.len() == 1
            && i.fields[0] == field
            && !matches!(
                i.index_type,
                IndexType::Fulltext
                    | IndexType::Vector
                    | IndexType::Trigram
                    | IndexType::Multikey
                    | IndexType::NonEmpty
            )
    })
}

/// The trigram index on `field`, if there is one.
fn trigram_index_on(collection: &Collection, field: &str) -> Option<crate::storage::index::Index> {
    collection
        .readable_indexes()
        .into_iter()
        .find(|i| i.index_type == IndexType::Trigram && i.fields.len() == 1 && i.fields[0] == field)
}

/// Range scan `[prefix, successor(prefix))` over a single-field index: every
/// string value that starts with `prefix`. `None` when no such index exists.
fn index_prefix_scan(
    collection: &Collection,
    field: &str,
    prefix: &str,
    cap: usize,
) -> Option<Vec<crate::storage::Document>> {
    let index = regular_index_on(collection, field)?;
    let upper = prefix_successor(prefix)?;
    let encode = |s: &str| {
        hex::encode(crate::storage::codec::encode_key(&Value::String(
            s.to_string(),
        )))
    };
    let base = format!("{}{}:", crate::storage::collection::IDX_PREFIX, index.name);
    let lo = format!("{}{}", base, encode(prefix));
    let hi = format!("{}{}", base, encode(&upper));

    let db = &collection.db;
    let cf = collection.ks.handle(db)?;
    let mut doc_keys: Vec<Vec<u8>> = Vec::new();
    let iter = db.iterator_ks(&cf, IterMode::From(lo.as_bytes(), Direction::Forward));
    for (k, v) in iter.flatten() {
        if !k.starts_with(base.as_bytes()) || k.as_ref() >= hi.as_bytes() {
            break;
        }
        doc_keys.push(Collection::doc_key(&String::from_utf8_lossy(&v)));
        if doc_keys.len() >= cap {
            break;
        }
    }
    if doc_keys.is_empty() {
        return Some(Vec::new());
    }
    let docs = db
        .multi_get_ks(&cf, doc_keys.iter().map(|k| k.as_slice()))
        .into_iter()
        .filter_map(|r| r.ok())
        .flatten()
        .filter_map(|bytes| crate::storage::serializer::deserialize_doc(&bytes).ok())
        .collect();
    Some(docs)
}

/// Documents above which a collection is never auto-indexed: the backfill runs
/// inside the query that triggered it, so an unbounded one stalls that request
/// for as long as the scan takes. Override with `SOLIDB_AUTO_INDEX_MAX_DOCS`
/// (`0` disables the ceiling).
const AUTO_INDEX_MAX_DOCS_DEFAULT: usize = 1_000_000;

fn auto_index_max_docs() -> usize {
    match std::env::var("SOLIDB_AUTO_INDEX_MAX_DOCS") {
        Ok(v) => v.trim().parse().unwrap_or(AUTO_INDEX_MAX_DOCS_DEFAULT),
        Err(_) => AUTO_INDEX_MAX_DOCS_DEFAULT,
    }
}

fn auto_index_name(field: &str) -> String {
    format!("_auto_{field}")
}

/// An index this feature created (or would create): `_auto_{field}` over that
/// one field. A hand-made index that merely starts with `_auto_` is not one,
/// so it cannot silently consume a slot of [`AUTO_INDEX_CAP`].
fn is_auto_index(index: &crate::storage::index::Index) -> bool {
    index.fields.len() == 1 && index.name == auto_index_name(&index.fields[0])
}

pub(super) fn field_is_auto_indexable(field: &str) -> bool {
    if matches!(field, "_key" | "_id" | "_rev" | "") {
        return false;
    }
    let mut parts = field.split('.');
    parts.all(|p| {
        let mut chars = p.chars();
        match chars.next() {
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            }
            _ => false,
        }
    }) && !field.contains("..")
        && !field.starts_with('.')
        && !field.ends_with('.')
}

/// The FILTERs that directly follow a FOR — `clauses[from..]` up to the first
/// clause that is not a FILTER. Consecutive FILTERs are one conjunction, so
/// the index planner considers all of them, not just the first.
pub(super) fn leading_filters(clauses: &[BodyClause], from: usize) -> Vec<&Expression> {
    clauses
        .get(from..)
        .unwrap_or_default()
        .iter()
        .map_while(|c| match c {
            BodyClause::Filter(f) => Some(&f.expression),
            _ => None,
        })
        .collect()
}

/// `a AND b AND …` over `filters`, borrowed when there is only one. Used to
/// *choose* an index; rows are still re-checked FILTER by FILTER.
pub(super) fn conjunction<'e>(filters: &[&'e Expression]) -> Option<Cow<'e, Expression>> {
    let (first, rest) = filters.split_first()?;
    if rest.is_empty() {
        return Some(Cow::Borrowed(*first));
    }
    Some(Cow::Owned(rest.iter().fold((*first).clone(), |acc, e| {
        Expression::BinaryOp {
            left: Box::new(acc),
            op: BinaryOperator::And,
            right: Box::new((*e).clone()),
        }
    })))
}

fn collection_bare_name(cf_name: &str) -> &str {
    cf_name.rsplit(':').next().unwrap_or(cf_name)
}

impl<'a> QueryExecutor<'a> {
    pub(super) fn extract_indexable_condition(
        &self,
        expr: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> Option<IndexableCondition> {
        // STARTS_WITH(var.field, "abc") -> prefix range
        if let Expression::FunctionCall { name, args } = expr {
            if name.eq_ignore_ascii_case("STARTS_WITH") && args.len() == 2 {
                let field = self.extract_field_path(&args[0], var_name)?;
                let prefix = match self.extract_indexable_value(&args[1], var_name, ctx)? {
                    Value::String(p) if !p.is_empty() => p,
                    _ => return None,
                };
                return Some(IndexableCondition {
                    field,
                    op: BinaryOperator::Like,
                    value: Value::String(prefix),
                });
            }
            return None;
        }
        if let Expression::BinaryOp { left, op, right } = expr {
            match op {
                BinaryOperator::In => {
                    let field = self.extract_field_path(left, var_name)?;
                    let value = self.extract_indexable_value(right, var_name, ctx)?;
                    if !in_list_is_indexable(&value) {
                        return None;
                    }
                    return Some(IndexableCondition {
                        field,
                        op: BinaryOperator::In,
                        value,
                    });
                }
                BinaryOperator::Like => {
                    // The condition carries the literal *prefix*, not the
                    // pattern: the index returns every value starting with it
                    // and the FILTER re-check applies the rest of the pattern.
                    let field = self.extract_field_path(left, var_name)?;
                    let prefix = match self.extract_indexable_value(right, var_name, ctx)? {
                        Value::String(p) => like_literal_prefix(&p)?,
                        _ => return None,
                    };
                    return Some(IndexableCondition {
                        field,
                        op: BinaryOperator::Like,
                        value: Value::String(prefix),
                    });
                }
                BinaryOperator::Equal
                | BinaryOperator::LessThan
                | BinaryOperator::LessThanOrEqual
                | BinaryOperator::GreaterThan
                | BinaryOperator::GreaterThanOrEqual => {
                    // Try left = field access, right = value-side expression
                    if let Some(field) = self.extract_field_path(left, var_name) {
                        if let Some(value) = self.extract_indexable_value(right, var_name, ctx) {
                            return Some(IndexableCondition {
                                field,
                                op: op.clone(),
                                value,
                            });
                        }
                    }
                    // Try right = field access, left = value-side expression
                    if let Some(field) = self.extract_field_path(right, var_name) {
                        if let Some(value) = self.extract_indexable_value(left, var_name, ctx) {
                            let reversed_op = match op {
                                BinaryOperator::LessThan => BinaryOperator::GreaterThan,
                                BinaryOperator::LessThanOrEqual => {
                                    BinaryOperator::GreaterThanOrEqual
                                }
                                BinaryOperator::GreaterThan => BinaryOperator::LessThan,
                                BinaryOperator::GreaterThanOrEqual => {
                                    BinaryOperator::LessThanOrEqual
                                }
                                other => other.clone(),
                            };
                            return Some(IndexableCondition {
                                field,
                                op: reversed_op,
                                value,
                            });
                        }
                    }
                }
                BinaryOperator::And => {
                    if let Some(cond) = self.extract_indexable_condition(left, var_name, ctx) {
                        return Some(cond);
                    }
                    return self.extract_indexable_condition(right, var_name, ctx);
                }
                _ => {}
            }
        }
        None
    }

    /// Collect every top-level equality condition on `var_name` from an AND
    /// chain. Used to pick a composite index when multiple AND'd `field == val`
    /// terms are present (e.g. `FILTER doc.city == 'Paris' AND doc.age == 10`).
    /// Non-equality terms are skipped — they can't extend a composite-equality
    /// lookup prefix.
    pub(super) fn extract_equality_conditions(
        &self,
        expr: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> Vec<IndexableCondition> {
        let mut out = Vec::new();
        self.collect_equality_conditions(expr, var_name, ctx, &mut out);
        out
    }

    /// Every indexable conjunct of an AND chain, in order.
    pub(super) fn extract_indexable_conditions(
        &self,
        expr: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> Vec<IndexableCondition> {
        fn walk(
            exec: &QueryExecutor<'_>,
            expr: &Expression,
            var_name: &str,
            ctx: &Context,
            out: &mut Vec<IndexableCondition>,
        ) {
            if let Expression::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } = expr
            {
                walk(exec, left, var_name, ctx, out);
                walk(exec, right, var_name, ctx, out);
            } else if let Some(c) = exec.extract_indexable_condition(expr, var_name, ctx) {
                out.push(c);
            }
        }
        let mut out = Vec::new();
        walk(self, expr, var_name, ctx, &mut out);
        out
    }

    /// Conditions to try against single-field indexes, in the order the
    /// planner breaks ties between equally cheap reads: equality and `IN`,
    /// then prefix scans, then ranges, each in FILTER order.
    ///
    /// Until the planner compared costs, only a range in the FILTER's first
    /// conjunct was tried, so `status == "open" AND amount > x` always read
    /// the status. That restriction dated from when `index_range_scan`
    /// silently stopped an unlimited read at 1000 keys; the read is now
    /// bounded by the row ceiling and fails loudly past it, and a range from
    /// any conjunct is counted against the others like every candidate.
    fn ordered_index_candidates(
        &self,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> Vec<IndexableCondition> {
        let all = self.extract_indexable_conditions(filter, var_name, ctx);
        let (mut out, rest): (Vec<IndexableCondition>, Vec<IndexableCondition>) = all
            .into_iter()
            .partition(|c| matches!(c.op, BinaryOperator::Equal | BinaryOperator::In));
        let (prefixes, ranges): (Vec<_>, Vec<_>) = rest
            .into_iter()
            .filter(|c| matches!(c.op, BinaryOperator::Like) || is_range_op(&c.op))
            .partition(|c| matches!(c.op, BinaryOperator::Like));
        out.extend(prefixes);
        out.extend(ranges);
        out
    }

    fn collect_equality_conditions(
        &self,
        expr: &Expression,
        var_name: &str,
        ctx: &Context,
        out: &mut Vec<IndexableCondition>,
    ) {
        if let Expression::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } = expr
        {
            self.collect_equality_conditions(left, var_name, ctx, out);
            self.collect_equality_conditions(right, var_name, ctx, out);
            return;
        }
        if let Some(cond) = self.extract_indexable_condition(expr, var_name, ctx) {
            if matches!(cond.op, BinaryOperator::Equal) {
                out.push(cond);
            }
        }
    }

    /// Read the candidate rows of `filter` from the cheapest index read that
    /// serves it, as `(docs, index_name, index_type)` so EXPLAIN and the
    /// executor can report what was used; `None` when the FILTER is scanned.
    /// `limit` caps the number of documents fetched. Callers must only pass
    /// `Some` when the FILTER is fully satisfied by the index condition (see
    /// [`Self::filter_fully_covered_by_index`]) — a residual conjunct could
    /// otherwise reject fetched rows and silently under-fill the LIMIT.
    pub(super) fn lookup_index_for_filter_limited(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
        limit: Option<usize>,
    ) -> Option<(Vec<crate::storage::Document>, String, String)> {
        // A sharded collection's documents live in its physical shards; the
        // logical collection holds none, so an index (or `_key`) lookup here
        // would answer "no rows". Fall back to the scan, which reads the shards.
        if collection
            .get_shard_config()
            .is_some_and(|c| c.num_shards > 0)
        {
            return None;
        }

        // `FILTER d._key == x` alone names one document: there is nothing to
        // rank it against, so the candidates are not listed.
        if !matches!(
            filter,
            Expression::BinaryOp {
                op: BinaryOperator::And | BinaryOperator::Or,
                ..
            }
        ) {
            if let Some(cond) = self
                .extract_indexable_condition(filter, var_name, ctx)
                .filter(|c| c.field == "_key" && matches!(c.op, BinaryOperator::Equal))
            {
                let terms = self.composite_terms(filter, var_name, ctx);
                if let Some((name, type_str)) = self.plan_single_field(collection, &cond, &terms) {
                    if let Some(docs) = self.use_index_for_condition(collection, &cond, limit) {
                        return Some((docs, name, type_str));
                    }
                }
            }
        }

        // Every index read that could serve the FILTER, cheapest first (ties
        // in the order the planner always tried them); a read that declines
        // (a trigram too common to narrow anything) gives way to the next. A
        // geo radius, which only the rows decide, comes after the index reads,
        // or first when there is none but unions.
        let candidates = self.read_candidates(collection, filter, var_name, ctx);
        let has_index_read = candidates.iter().any(|c| !matches!(c, ReadPlan::Union(_)));
        if !has_index_read {
            if let Some(hit) =
                self.geo_lookup_for_filter(collection, filter, var_name, ctx, None, limit)
            {
                return Some(hit);
            }
        }
        // A pushed-down LIMIT means the FILTER is that one condition: there is
        // nothing to choose between.
        let ordered = if limit.is_some() {
            candidates
        } else {
            let ranked = self.rank_with_estimates(collection, candidates, var_name, ctx);
            if self.scan_beats_reads(collection, &ranked, var_name, ctx) {
                Vec::new()
            } else {
                ranked.into_iter().map(|(_, c)| c).collect()
            }
        };
        for plan in ordered {
            if let Some(hit) = self.execute_read(collection, plan, var_name, ctx, limit) {
                return Some(hit);
            }
        }
        if has_index_read {
            return self.geo_lookup_for_filter(collection, filter, var_name, ctx, None, limit);
        }
        None
    }

    /// What [`Self::lookup_index_for_filter_limited`] would read for
    /// `filter`, step by step in the same order, without reading. A step the
    /// planner cannot decide without the data (a geo radius) is
    /// [`PlannedRead::Maybe`]. `limited`: the read is given a LIMIT, so it
    /// keeps the index however much it would read without one.
    pub(super) fn plan_index_read(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
        limited: bool,
    ) -> PlannedRead {
        if collection
            .get_shard_config()
            .is_some_and(|c| c.num_shards > 0)
        {
            return PlannedRead::Scan;
        }
        let candidates = self.read_candidates(collection, filter, var_name, ctx);
        if !candidates.iter().any(|c| !matches!(c, ReadPlan::Union(_)))
            && self.geo_may_serve(collection, filter, var_name, ctx)
        {
            return PlannedRead::Maybe;
        }
        let ranked = self.rank_with_estimates(collection, candidates, var_name, ctx);
        let scan = !limited && self.scan_beats_reads(collection, &ranked, var_name, ctx);
        match ranked.into_iter().next().filter(|_| !scan) {
            Some((_, plan)) => self.read_name(collection, &plan, var_name, ctx),
            None if self.geo_may_serve(collection, filter, var_name, ctx) => PlannedRead::Maybe,
            None => PlannedRead::Scan,
        }
    }

    /// One equality-scoped ordered index can supply just the winning
    /// documents. Encoded fields are prefix-free hex, separated by '_',
    /// followed by ':' and the document key. Equal sort values therefore
    /// encounter their smallest document key first, in either direction.
    pub(super) fn latest_index_keys<'c>(
        &self,
        collection: &'c Collection,
        var: &str,
        filter: &Expression,
        spec: &WindowSpec,
        ctx: &Context,
    ) -> DbResult<Option<(Vec<String>, crate::storage::kv::KvSnapshot<'c>)>> {
        let [(sort, asc)] = spec.order_by.as_slice() else {
            return Ok(None);
        };
        let Some(sort) = plain_field_path(sort, var) else {
            return Ok(None);
        };
        let Some(mut fields) = spec
            .partition_by
            .iter()
            .map(|e| plain_field_path(e, var))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        if fields.is_empty() {
            return Ok(None);
        }
        let Expression::BinaryOp {
            left,
            op: BinaryOperator::Equal,
            right,
        } = filter
        else {
            return Ok(None);
        };
        let Some(scope) = plain_field_path(left, var) else {
            return Ok(None);
        };
        if !matches!(
            right.as_ref(),
            Expression::Literal(_) | Expression::BindVariable(_)
        ) {
            return Ok(None);
        }
        let Some(value) = self
            .resolve_ref(right, ctx)
            .filter(|v| v.is_string() || v.is_boolean())
        else {
            return Ok(None);
        };
        fields.insert(0, scope);
        fields.push(sort);
        let Some(meta) = collection.readable_index_meta() else {
            return Ok(None);
        };
        let Some(index) = meta.indexes.iter().find(|i| {
            i.codec == crate::storage::codec::CODEC_VERSION
                && matches!(i.index_type, IndexType::Persistent | IndexType::Hash)
                && i.fields == fields
        }) else {
            return Ok(None);
        };
        let (prefix, lo, hi) = Collection::index_key_range(
            &index.name,
            fields.len(),
            std::slice::from_ref(value),
            None,
            None,
        );
        let db = &collection.db;
        let Some(cf) = collection.ks.handle(db) else {
            return Ok(None);
        };
        let Some(snapshot) = collection.scan_snapshot() else {
            return Ok(None);
        };
        let iter = db.iterator_ks_bounded_at(
            &cf,
            IterMode::From(&lo, Direction::Forward),
            Some(&lo),
            Some(&hi),
            Some(&snapshot),
        );
        let mut keys = Vec::new();
        let mut prior_group = Vec::new();
        let mut prior_order = Vec::new();
        for (i, pair) in iter.enumerate() {
            if i.is_multiple_of(4096) {
                self.check_budget(keys.len())?;
            }
            let Ok((k, v)) = pair else { return Ok(None) };
            let Some(rest) = k.strip_prefix(prefix.as_slice()) else {
                break;
            };
            let Some(end) = rest.iter().position(|b| *b == b':') else {
                return Ok(None);
            };
            let Some(split) = rest[..end].iter().rposition(|b| *b == b'_') else {
                return Ok(None);
            };
            let group = &rest[..split];
            let order = &rest[split + 1..end];
            if group != prior_group {
                prior_group.clear();
                prior_group.extend_from_slice(group);
            } else if *asc || order == prior_order {
                continue;
            } else {
                keys.pop();
            }
            prior_order.clear();
            prior_order.extend_from_slice(order);
            let Ok(key) = std::str::from_utf8(&v) else {
                return Ok(None);
            };
            keys.push(key.to_owned());
        }
        self.check_budget(keys.len())?;
        keys.sort_unstable();
        Ok(Some((keys, snapshot)))
    }

    fn posting_values(
        &self,
        index: &crate::storage::index::Index,
        conjuncts: &[&Expression],
        terms: &[(String, CompositeTerm)],
        var: &str,
    ) -> Option<PostingKeys> {
        if !matches!(index.index_type, IndexType::Multikey | IndexType::NonEmpty) {
            return None;
        }
        let (last, prefix) = index.fields.split_last()?;
        let mut values = Vec::with_capacity(index.fields.len());
        for field in prefix {
            let value = terms.iter().find_map(|(name, term)| match term {
                CompositeTerm::Eq(v) if name == field && IndexType::posting_prefix_supported(v) => {
                    Some(v)
                }
                _ => None,
            })?;
            values.push(value.clone());
        }
        // Text uses substring matching and false has LENGTH 0 but is not
        // empty. Require a type guard before narrowing either predicate.
        let field = |e: &Expression| plain_field_path(e, var).as_ref() == Some(last);
        let array=conjuncts.iter().any(|e|matches!(e,Expression::FunctionCall{name,args} if name=="IS_ARRAY" && args.len()==1 && field(&args[0])));
        let safe =
            |v: &Value| !complex(v) && !v.as_f64().is_some_and(|n| n.abs() >= 9007199254740992.0);
        if array && index.index_type == IndexType::Multikey {
            for e in conjuncts {
                let (all, args) = match e {
                    Expression::FunctionCall { name, args }
                        if matches!(name.as_str(), "CONTAINS_ANY" | "CONTAINS_ALL") =>
                    {
                        (name == "CONTAINS_ALL", args)
                    }
                    Expression::BinaryOp {
                        left,
                        op: BinaryOperator::GreaterThan,
                        right,
                    } if matches!(right.as_ref(),Expression::Literal(v) if v.as_f64()==Some(0.0)) =>
                    {
                        let Expression::FunctionCall { name, args } = left.as_ref() else {
                            continue;
                        };
                        if name == "INTERSECTION_COUNT" {
                            (false, args)
                        } else if name == "LENGTH" && args.len() == 1 {
                            let Expression::FunctionCall { name, args } = &args[0] else {
                                continue;
                            };
                            if name != "INTERSECTION" {
                                continue;
                            }
                            (false, args)
                        } else {
                            continue;
                        }
                    }
                    _ => continue,
                };
                if args.len() != 2 || !field(&args[0]) {
                    continue;
                }
                let literal = |expr: &Expression| match expr {
                    Expression::Literal(v) => Some(v.clone()),
                    Expression::BindVariable(k) => self.bind_vars.get(k).cloned(),
                    _ => None,
                };
                let wanted = match &args[1] {
                    Expression::Array(items) => {
                        items.iter().map(literal).collect::<Option<Vec<_>>>()?
                    }
                    other => match literal(other)? {
                        Value::Array(a) => a,
                        _ => continue,
                    },
                };
                if wanted.is_empty()
                    || wanted.len() > MAX_INDEXED_IN_KEYS
                    || !wanted.iter().all(safe)
                {
                    continue;
                }
                let mut seen = HashSet::new();
                let keys = wanted
                    .into_iter()
                    .filter(|v| seen.insert(v.clone()))
                    .map(|v| {
                        let mut key = values.clone();
                        key.push(v);
                        key
                    })
                    .collect();
                return Some(PostingKeys { keys, all });
            }
        }
        let value = conjuncts.iter().find_map(|expr| {
            if array && index.index_type==IndexType::NonEmpty {
                if let Expression::UnaryOp{op:UnaryOperator::Not,operand}=expr {
                    if matches!(operand.as_ref(),Expression::FunctionCall{name,args} if name=="IS_EMPTY" && args.len()==1 && field(&args[0])) {return Some(Value::Bool(true))}
                }
            }
            let Expression::BinaryOp { left, op, right } = expr else {
                return None;
            };
            match (&index.index_type, op) {
                (IndexType::Multikey, BinaryOperator::In)
                    if plain_field_path(right, var).as_ref() == Some(last) =>
                {
                    let needle = match left.as_ref() {
                        Expression::Literal(v) => v,
                        Expression::BindVariable(k) => self.bind_vars.get(k)?,
                        _ => return None,
                    };
                    if complex(needle)
                        || needle
                            .as_f64()
                            .is_some_and(|n| n.abs() >= 9007199254740992.0)
                    {
                        return None;
                    }
                    Some(needle.clone())
                }
                (IndexType::NonEmpty, BinaryOperator::GreaterThan) => {
                    let Expression::FunctionCall { name, args } = left.as_ref() else {
                        return None;
                    };
                    (name == "LENGTH"
                        && args.len() == 1
                        && plain_field_path(&args[0], var).as_ref() == Some(last)
                        && matches!(right.as_ref(),Expression::Literal(v) if v.as_f64()==Some(0.0)))
                    .then_some(Value::Bool(true))
                }
                _ => None,
            }
        })?;
        values.push(value);
        Some(PostingKeys {
            keys: vec![values],
            all: false,
        })
    }

    /// The index reads that could serve `filter`, decided without reading,
    /// in the order the planner tried them before it compared costs (which
    /// now breaks ties): a compound plan using two fields or more,
    /// single-field equalities and `IN`, a compound plan on one field,
    /// single-field prefixes and ranges, a trigram read, then the union of
    /// each `OR` conjunct whose every branch an index (or a geo radius) may
    /// serve.
    fn read_candidates(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> Vec<ReadPlan> {
        let terms = self.composite_terms(filter, var_name, ctx);
        let mut out = Vec::new();
        // Every index the FILTER can read, not only the best by shape: two
        // indexes using as many fields each (`(customer_id, perimeter_id)`
        // and `(campaign_id, …)` under `customer_id == @c AND campaign_id
        // == @k`) went to the shorter one without counting, even when the
        // other read 8,000 times fewer entries. The counts decide; on a tie
        // the shape's order (the old choice) stands.
        let (compounds, prefixes): (Vec<_>, Vec<_>) = composite_plans(collection, &terms)
            .into_iter()
            .partition(|p| p.fields_used() >= 2);
        out.extend(compounds.into_iter().map(ReadPlan::Composite));
        let (equalities, others): (Vec<_>, Vec<_>) = self
            .ordered_index_candidates(filter, var_name, ctx)
            .into_iter()
            .partition(|c| matches!(c.op, BinaryOperator::Equal | BinaryOperator::In));
        let single = |cond: IndexableCondition, out: &mut Vec<ReadPlan>| {
            if let Some((name, type_str)) = self.plan_single_field(collection, &cond, &terms) {
                out.push(ReadPlan::Single(cond, name, type_str));
            }
        };
        for cond in equalities {
            single(cond, &mut out);
        }
        out.extend(prefixes.into_iter().map(ReadPlan::Composite));
        let mut intervals_listed = false;
        for cond in others {
            // Each field's ranges merged into one interval come before the
            // ranges they merge, which then never read fewer entries.
            if is_range_op(&cond.op) && !intervals_listed {
                intervals_listed = true;
                self.push_range_intervals(collection, &terms, &mut out);
            }
            single(cond, &mut out);
        }
        if let Some((index, grams)) = self.trigram_read(collection, filter, var_name, ctx) {
            out.push(ReadPlan::Trigram(index, grams));
        }
        let mut conjuncts = Vec::new();
        push_conjuncts(filter, &mut conjuncts);
        if let Some(meta) = collection.readable_index_meta() {
            for index in &meta.indexes {
                if let Some(values) = self.posting_values(index, &conjuncts, &terms, var_name) {
                    out.push(ReadPlan::Posting(index.clone(), values));
                }
            }
        }
        for conjunct in conjuncts {
            let mut branches = Vec::new();
            push_disjuncts(conjunct, &mut branches);
            if branches.len() >= 2
                && branches
                    .iter()
                    .all(|b| self.servable(collection, b, var_name, ctx))
            {
                out.push(ReadPlan::Union(branches.into_iter().cloned().collect()));
            }
        }
        out
    }

    /// For each field the FILTER bounds on both sides (in FILTER order), the
    /// read of its single-field index over the merged interval
    /// ([`single_field_interval`]), unless a compound read of that same
    /// index is already listed (a non-sparse index's, which also splits
    /// around `!=`).
    fn push_range_intervals(
        &self,
        collection: &Collection,
        terms: &[(String, CompositeTerm)],
        out: &mut Vec<ReadPlan>,
    ) {
        let indexes = collection.readable_indexes();
        let mut seen: Vec<&str> = Vec::new();
        for (field, term) in terms {
            if !matches!(term, CompositeTerm::Range(..)) || seen.contains(&field.as_str()) {
                continue;
            }
            seen.push(field);
            let on_field = || {
                indexes
                    .iter()
                    .filter(|i| i.fields.len() == 1 && i.fields[0] == *field)
            };
            let listed = out.iter().any(|c| {
                matches!(c, ReadPlan::Composite(p)
                    if on_field().any(|i| i.name == p.index.name))
            });
            if listed {
                continue;
            }
            if let Some(plan) = on_field().find_map(|i| single_field_interval(i.clone(), terms)) {
                out.push(ReadPlan::Composite(plan));
            }
        }
    }

    /// Whether some index read, or a geo radius, may serve `filter` —
    /// decided without counting or reading.
    fn servable(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> bool {
        !self
            .read_candidates(collection, filter, var_name, ctx)
            .is_empty()
            || self.geo_may_serve(collection, filter, var_name, ctx)
    }

    /// Whether reading the whole collection in order costs less than the
    /// cheapest of `ranked` (as [`Self::rank_with_estimates`] ranked them):
    /// past a quarter of the collection, fetching the matches one by one
    /// from an index loses to the scan (`FILTER d.state IN @s` matching
    /// 40 % of 300,000 rows: 547 ms through the index, 271 ms scanned).
    /// The rule of `index_trigram_candidates`, and the same floor of 1,024
    /// entries. Only for a read without a LIMIT, which may stop early.
    fn scan_beats_reads(
        &self,
        collection: &Collection,
        ranked: &[(Option<usize>, ReadPlan)],
        var_name: &str,
        ctx: &Context,
    ) -> bool {
        let Some((estimate, plan)) = ranked.first() else {
            return false;
        };
        let worthwhile = (collection.count() / 4).max(1024);
        if collection.count() <= worthwhile {
            return false;
        }
        let entries = match estimate {
            Some(estimate) => *estimate,
            None => self.estimate_read(collection, plan, worthwhile, var_name, ctx),
        };
        entries > worthwhile
    }

    /// `candidates`, cheapest first by the index entries each would read,
    /// counted without fetching a document; ties keep their order. Each
    /// candidate is counted only as far as it takes to beat the cheapest one
    /// so far, under a bound that starts at 1,024 and grows ×8 until some
    /// candidate fits — so ranking costs about one cheapest read per
    /// candidate, and a cheap read beside a large one costs no more than
    /// the cheap one. Each read comes with what it was counted at: the
    /// first one's count is exact unless every candidate passed the row
    /// ceiling, the others' are lower bounds. A lone candidate is not
    /// counted (`None`).
    fn rank_with_estimates(
        &self,
        collection: &Collection,
        candidates: Vec<ReadPlan>,
        var_name: &str,
        ctx: &Context,
    ) -> Vec<(Option<usize>, ReadPlan)> {
        if candidates.len() < 2 {
            return candidates.into_iter().map(|c| (None, c)).collect();
        }
        let cap = self.max_intermediate_rows().saturating_add(1);
        let mut bound = 1024usize.min(cap);
        let estimates = loop {
            // An estimate above what it was counted to means "at least that
            // many": never cheaper than the best before it, so it sorts after.
            let mut best = usize::MAX;
            let mut estimates = Vec::with_capacity(candidates.len());
            for candidate in &candidates {
                let upto = bound.min(best.saturating_sub(1));
                let estimate = self.estimate_read(collection, candidate, upto, var_name, ctx);
                if estimate <= upto {
                    best = estimate;
                }
                estimates.push(estimate);
            }
            if best <= bound || bound >= cap {
                break estimates;
            }
            bound = bound.saturating_mul(8).min(cap);
        };
        let mut ranked: Vec<(usize, usize, ReadPlan)> = candidates
            .into_iter()
            .enumerate()
            .map(|(i, c)| (estimates[i], i, c))
            .collect();
        ranked.sort_by_key(|(estimate, i, _)| (*estimate, *i));
        ranked
            .into_iter()
            .map(|(estimate, _, c)| (Some(estimate), c))
            .collect()
    }

    /// For EXPLAIN: the index entries counted for the read the planner
    /// chose for `filter`, when it compared two or more and that read is
    /// the one named `used` (not a later one, after the chosen read
    /// declined).
    pub(super) fn chosen_read_estimate(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
        used: &str,
    ) -> Option<usize> {
        if collection
            .get_shard_config()
            .is_some_and(|c| c.num_shards > 0)
        {
            return None;
        }
        let candidates = self.read_candidates(collection, filter, var_name, ctx);
        let (estimate, chosen) = self
            .rank_with_estimates(collection, candidates, var_name, ctx)
            .into_iter()
            .next()?;
        let estimate = estimate?;
        (self.read_name(collection, &chosen, var_name, ctx) == PlannedRead::Index(used.to_string()))
            .then_some(estimate)
    }

    /// The fewest index entries any of `candidates` would read, counted as
    /// [`Self::rank_with_estimates`] counts (each only as far as it takes to
    /// beat the cheapest so far, under a bound growing ×8 from 1,024), but
    /// for a lone candidate too. `usize::MAX` when there is none, or when
    /// every one reads past the row ceiling.
    fn cheapest_estimate(
        &self,
        collection: &Collection,
        candidates: &[ReadPlan],
        var_name: &str,
        ctx: &Context,
    ) -> usize {
        let cap = self.max_intermediate_rows().saturating_add(1);
        let mut bound = 1024usize.min(cap);
        loop {
            let mut best = usize::MAX;
            for candidate in candidates {
                let upto = bound.min(best.saturating_sub(1));
                let estimate = self.estimate_read(collection, candidate, upto, var_name, ctx);
                if estimate <= upto {
                    best = estimate;
                }
            }
            if best <= bound || bound >= cap {
                return best;
            }
            bound = bound.saturating_mul(8).min(cap);
        }
    }

    /// How `FOR … FILTER filter SORT v.sort_field LIMIT …` can read its rows
    /// in SORT order from an index, stopping at the LIMIT, decided without
    /// reading a document; `None` when it cannot (the rows are then read and
    /// sorted as usual).
    ///
    /// The index must end with `sort_field`. Either every field before it is
    /// fixed by an `==` of the FILTER (a compound index: `tenant == x SORT
    /// created`), or it is a single-field index and the FILTER bounds the
    /// field (`created >= lo AND created < hi SORT created`). Range
    /// conditions on the sort field bound the walk in both cases, so only
    /// the interval is read. The walk must hold every row the FILTER can
    /// accept: a sparse index leaves out rows whose fields are all null, so a
    /// compound one needs a non-null fixed value and a single-field one a
    /// FILTER that rejects null. The compound index fixing the most fields
    /// wins.
    ///
    /// A single-field walk replaces the FILTER's own index read, so it is
    /// taken only when no other read is cheaper: when the FILTER has another
    /// condition an index serves (`customer_id == @c AND created >= @lo`),
    /// the interval is counted against the cheapest such read and walked
    /// only if it holds no more entries. The walk reads at most the
    /// interval, and stops at the LIMIT.
    pub(super) fn plan_sorted_read(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
        sort_field: &str,
    ) -> Option<SortedReadPlan> {
        let terms = self.composite_terms(filter, var_name, ctx);
        let conditions = self.extract_equality_conditions(filter, var_name, ctx);
        let condition_value = |field: &str| {
            conditions
                .iter()
                .find(|c| c.field == field)
                .map(|c| &c.value)
        };
        let bounds = range_bounds(sort_field, &terms);
        // From the cached definitions, and only the index chosen is copied.
        let meta = collection.readable_index_meta()?;
        // `SORT d._key`: the documents themselves, in key order, when no
        // index on `_key` is defined (one that is would be read the same
        // way). Every document has a key, so the walk holds them all.
        let primary = (sort_field == "_key"
            && !meta
                .indexes
                .iter()
                .any(|i| i.fields.len() == 1 && i.fields[0] == "_key")
            && bounds.as_ref().is_none_or(|(lo, hi)| {
                lo.as_ref().is_none_or(|(v, _)| v.is_string())
                    && hi.as_ref().is_none_or(|(v, _)| v.is_string())
            }))
        .then(Collection::primary_index);
        let (index, eq_values) = meta
            .indexes
            .iter()
            .chain(primary.iter())
            .filter(|index| matches!(index.index_type, IndexType::Persistent | IndexType::Hash))
            .filter_map(|index| {
                let (last, leading) = index.fields.split_last()?;
                if last != sort_field {
                    return None;
                }
                let values: Vec<Value> = leading
                    .iter()
                    .map(|f| condition_value(f).cloned())
                    .collect::<Option<_>>()?;
                let whole = if values.is_empty() {
                    bounds.is_some() && (!index.sparse || rejects_null(sort_field, &terms))
                } else {
                    !values.iter().any(complex) && index.holds(&values)
                };
                whole.then_some((index, values))
            })
            .max_by_key(|(_, values)| values.len())?;
        let (lower, upper) = bounds.unwrap_or((None, None));
        let plan = SortedReadPlan {
            index: index.clone(),
            eq_values,
            lower,
            upper,
        };
        // A FILTER made only of ranges on the sort field has no other read
        // to compare with: every candidate would read that same range.
        let only_ranges_on_sort_field = {
            let mut conjuncts = Vec::new();
            push_conjuncts(filter, &mut conjuncts);
            conjuncts.len() == terms.len()
                && terms.iter().all(|(field, term)| {
                    field == sort_field && matches!(term, CompositeTerm::Range(..))
                })
        };
        if plan.eq_values.is_empty() && !only_ranges_on_sort_field {
            let others: Vec<ReadPlan> = self
                .read_candidates(collection, filter, var_name, ctx)
                .into_iter()
                .filter(|c| !reads_range_of(c, sort_field))
                .collect();
            if !others.is_empty() {
                // `usize::MAX`: every other read passes the row ceiling.
                let best = self.cheapest_estimate(collection, &others, var_name, ctx);
                if best != usize::MAX && plan.entries(collection, best) > best {
                    return None;
                }
            }
        }
        Some(plan)
    }

    /// The index entries `plan` would read, counted up to `bound`; more than
    /// `bound` means "at least that many".
    fn estimate_read(
        &self,
        collection: &Collection,
        plan: &ReadPlan,
        bound: usize,
        var_name: &str,
        ctx: &Context,
    ) -> usize {
        match plan {
            ReadPlan::Composite(plan) => {
                let unbounded = [(None, None)];
                let intervals: &[(IntervalBound, IntervalBound)] = match &plan.next {
                    Some(intervals) => intervals,
                    None => &unbounded,
                };
                let mut total = 0usize;
                for combo in combinations(&plan.eq_lists) {
                    for (lo, hi) in intervals {
                        let (prefix, start, end) = Collection::index_key_range(
                            &plan.index.name,
                            plan.index.fields.len(),
                            &combo,
                            lo.as_ref().map(|(v, inc)| (v, *inc)),
                            hi.as_ref().map(|(v, inc)| (v, *inc)),
                        );
                        total += collection.count_key_range(&prefix, &start, &end, bound - total);
                        if total > bound {
                            return total;
                        }
                    }
                }
                total
            }
            ReadPlan::Single(cond, name, _) => self.estimate_single(collection, cond, name, bound),
            ReadPlan::Posting(index, postings) => {
                let mut count = if postings.all { bound } else { 0 };
                for values in &postings.keys {
                    let (prefix, start, end) = Collection::index_key_range(
                        &index.name,
                        index.fields.len(),
                        values,
                        None,
                        None,
                    );
                    let n = collection.count_key_range(
                        &prefix,
                        &start,
                        &end,
                        if postings.all { count } else { bound - count },
                    );
                    count = if postings.all {
                        n
                    } else {
                        count.saturating_add(n)
                    };
                    if (postings.all && count == 0) || (!postings.all && count >= bound) {
                        break;
                    }
                }
                count
            }
            ReadPlan::Trigram(index, grams) => {
                let rarest = grams
                    .iter()
                    .map(|gram| {
                        let prefix = format!(
                            "{}{}:{}:",
                            crate::storage::collection::IDX_PREFIX,
                            index.name,
                            hex::encode(gram.as_bytes())
                        )
                        .into_bytes();
                        let mut end = prefix.clone();
                        *end.last_mut().expect("non-empty prefix") += 1;
                        collection.count_key_range(&prefix, &prefix, &end, bound)
                    })
                    .min()
                    .unwrap_or(0);
                // The read steps aside past the point where fetching that
                // many documents one by one loses to the scan (the rule of
                // `index_trigram_candidates`): never the cheapest, then.
                let cap = self.max_intermediate_rows().saturating_add(1);
                let worthwhile = (collection.count() / 4).max(1024).min(cap);
                if rarest > worthwhile {
                    bound.saturating_add(1)
                } else {
                    rarest
                }
            }
            ReadPlan::Union(branches) => {
                let mut total = 0usize;
                for branch in branches {
                    total += self
                        .read_candidates(collection, branch, var_name, ctx)
                        .iter()
                        .map(|c| self.estimate_read(collection, c, bound - total, var_name, ctx))
                        .min()
                        // A branch only a geo radius serves: unknown, so dear.
                        .unwrap_or(bound.saturating_add(1) - total);
                    if total > bound {
                        break;
                    }
                }
                total
            }
        }
    }

    /// [`Self::estimate_read`] for one single-field (or primary-key)
    /// condition, read from the index named `name`.
    fn estimate_single(
        &self,
        collection: &Collection,
        cond: &IndexableCondition,
        name: &str,
        bound: usize,
    ) -> usize {
        if cond.field == "_key" || cond.field == "_id" {
            return match &cond.value {
                Value::Array(items) => items.len(),
                _ => 1,
            };
        }
        let count =
            |eq: &[Value], lower: Option<(&Value, bool)>, upper: Option<(&Value, bool)>, bound| {
                let (prefix, start, end) = Collection::index_key_range(name, 1, eq, lower, upper);
                collection.count_key_range(&prefix, &start, &end, bound)
            };
        match &cond.op {
            BinaryOperator::Equal => count(std::slice::from_ref(&cond.value), None, None, bound),
            BinaryOperator::In => {
                let Value::Array(items) = &cond.value else {
                    return bound.saturating_add(1);
                };
                let mut total = 0usize;
                for item in items {
                    total += count(std::slice::from_ref(item), None, None, bound - total);
                    if total > bound {
                        break;
                    }
                }
                total
            }
            BinaryOperator::Like => {
                let Some(prefix) = cond.value.as_str() else {
                    return bound.saturating_add(1);
                };
                let Some(upper) = prefix_successor(prefix) else {
                    return bound.saturating_add(1);
                };
                let lower = Value::String(prefix.to_string());
                let upper = Value::String(upper);
                count(&[], Some((&lower, true)), Some((&upper, false)), bound)
            }
            BinaryOperator::GreaterThan => count(&[], Some((&cond.value, false)), None, bound),
            BinaryOperator::GreaterThanOrEqual => {
                count(&[], Some((&cond.value, true)), None, bound)
            }
            BinaryOperator::LessThan => count(&[], None, Some((&cond.value, false)), bound),
            BinaryOperator::LessThanOrEqual => count(&[], None, Some((&cond.value, true)), bound),
            _ => bound.saturating_add(1),
        }
    }

    /// Combine exact index entries before decoding documents. For ALL, start
    /// with a short posting list and probe the other lists by document key.
    /// The sample only chooses the order. It never limits the actual scan.
    fn combine_postings(
        &self,
        collection: &Collection,
        index: &crate::storage::index::Index,
        values: PostingKeys,
        cap: usize,
    ) -> Option<Vec<crate::storage::Document>> {
        let db = &collection.db;
        let cf = collection.ks.handle(db)?;
        let mut ranges = values
            .keys
            .iter()
            .map(|key| collection.composite_key_range(index, key, None, None, true))
            .collect::<Option<Vec<_>>>()?;
        if values.all {
            for bound in [128, 4096] {
                let mut best = (bound, 0);
                for (i, (prefix, lo, hi)) in ranges.iter().enumerate() {
                    self.check_budget(0).ok()?;
                    let n = collection.count_key_range(prefix, lo, hi, best.0);
                    if n == 0 {
                        best = (0, i);
                        break;
                    }
                    if n < best.0 {
                        best = (n, i);
                    }
                }
                if best.0 < bound {
                    ranges.swap(0, best.1);
                    break;
                }
            }
        }
        let snapshot = collection.scan_snapshot()?;
        let mut keys = HashSet::new();
        for (i, (prefix, lo, hi)) in ranges.iter().enumerate() {
            self.check_budget(keys.len()).ok()?;
            if values.all && i > 0 {
                if keys.is_empty() {
                    return Some(Vec::new());
                }
                // A full posting prefix ends in ':', followed by the raw document key.
                let mut kept = HashSet::new();
                let mut remaining = keys.into_iter();
                loop {
                    let batch: Vec<String> = remaining.by_ref().take(512).collect();
                    if batch.is_empty() {
                        break;
                    }
                    self.check_budget(kept.len()).ok()?;
                    let probes: Vec<_> = batch
                        .iter()
                        .map(|k| [prefix.as_slice(), k.as_bytes()].concat())
                        .collect();
                    let hits = cf.multi_get_at(&snapshot, &probes).ok()?;
                    for (key, hit) in batch.into_iter().zip(hits) {
                        if hit.is_some() {
                            kept.insert(key);
                        }
                    }
                }
                keys = kept;
                continue;
            }
            let iter = db.iterator_ks_bounded_at(
                &cf,
                IterMode::From(lo, Direction::Forward),
                Some(lo),
                Some(hi),
                Some(&snapshot),
            );
            for (j, pair) in iter.enumerate() {
                if j.is_multiple_of(4096) {
                    self.check_budget(keys.len()).ok()?;
                }
                let (k, v) = pair.ok()?;
                if !k.starts_with(prefix) {
                    break;
                }
                keys.insert(std::str::from_utf8(&v).ok()?.to_owned());
                if keys.len() >= cap {
                    return None;
                }
            }
        }
        let mut keys: Vec<_> = keys.into_iter().collect();
        keys.sort_unstable();
        let mut docs = Vec::with_capacity(keys.len());
        for batch in keys.chunks(512) {
            self.check_budget(keys.len()).ok()?;
            docs.extend(collection.get_many_at(&snapshot, batch).ok()?);
        }
        Some(docs)
    }

    /// Read `plan`, or `None` when it declines (the caller tries the next).
    fn execute_read(
        &self,
        collection: &Collection,
        plan: ReadPlan,
        var_name: &str,
        ctx: &Context,
        limit: Option<usize>,
    ) -> Option<(Vec<crate::storage::Document>, String, String)> {
        match plan {
            ReadPlan::Composite(plan) => self.run_composite(collection, plan, limit),
            ReadPlan::Single(cond, name, type_str) => {
                let docs = self.use_index_for_condition(collection, &cond, limit)?;
                Some((docs, name, type_str))
            }
            ReadPlan::Posting(index, values) => {
                let cap = self.max_intermediate_rows().saturating_add(1);
                let docs = if values.keys.len() == 1 {
                    collection.index_scan_composite(
                        &index,
                        &values.keys[0],
                        None,
                        None,
                        cap,
                        true,
                    )?
                } else {
                    self.combine_postings(collection, &index, values, cap)?
                };
                Some((docs, index.name, format!("{:?}", index.index_type)))
            }
            ReadPlan::Trigram(index, grams) => {
                let cap = self.max_intermediate_rows().saturating_add(1);
                let docs = collection.index_trigram_candidates(&index, &grams, cap)?;
                Some((docs, index.name, "Trigram".to_string()))
            }
            ReadPlan::Union(branches) => self.read_union(collection, &branches, var_name, ctx),
        }
    }

    /// What EXPLAIN calls `plan`.
    fn read_name(
        &self,
        collection: &Collection,
        plan: &ReadPlan,
        var_name: &str,
        ctx: &Context,
    ) -> PlannedRead {
        match plan {
            ReadPlan::Composite(plan) => PlannedRead::Index(plan.index.name.clone()),
            ReadPlan::Single(_, name, _) => PlannedRead::Index(name.clone()),
            ReadPlan::Trigram(index, _) | ReadPlan::Posting(index, _) => {
                PlannedRead::Index(index.name.clone())
            }
            ReadPlan::Union(branches) => {
                let mut names: Vec<String> = Vec::new();
                for branch in branches {
                    match self.plan_index_read(collection, branch, var_name, ctx, false) {
                        PlannedRead::Index(name) => {
                            if !names.contains(&name) {
                                names.push(name);
                            }
                        }
                        other => return other,
                    }
                }
                PlannedRead::Index(names.join(" | "))
            }
        }
    }

    /// The single-field index [`Self::use_index_for_condition`] would read
    /// for `cond`, as `(name, type)`, or `None` when it would decline.
    fn plan_single_field(
        &self,
        collection: &Collection,
        cond: &IndexableCondition,
        terms: &[(String, CompositeTerm)],
    ) -> Option<(String, String)> {
        if cond.field == "_key" || cond.field == "_id" {
            return matches!(cond.op, BinaryOperator::Equal | BinaryOperator::In)
                .then(|| ("primary key".to_string(), "Primary".to_string()));
        }
        let named = |index: crate::storage::index::Index| {
            let type_str = format!("{:?}", index.index_type);
            (index.name, type_str)
        };
        match &cond.op {
            BinaryOperator::Equal => {
                let index = collection.get_single_field_index_for_field(&cond.field)?;
                (!cond.value.is_null() || !index.sparse).then(|| named(index))
            }
            BinaryOperator::In => {
                let index = regular_index_on(collection, &cond.field)?;
                let has_null = matches!(&cond.value, Value::Array(items)
                    if items.iter().any(Value::is_null));
                (!has_null || !index.sparse).then(|| named(index))
            }
            BinaryOperator::Like => {
                let index = regular_index_on(collection, &cond.field)?;
                prefix_successor(cond.value.as_str()?)?;
                Some(named(index))
            }
            op if is_range_op(op) => {
                let index = collection.get_single_field_index_for_field(&cond.field)?;
                self.range_read_is_exact(collection, cond, terms)
                    .then(|| named(index))
            }
            _ => None,
        }
    }

    /// For EXPLAIN, when the FILTER is scanned: each `OR` branch that keeps
    /// its `OR` from being read as a union of indexes, with the fields an
    /// index would need. Empty when no `OR` is involved.
    pub(super) fn or_scan_reasons(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> Vec<String> {
        let mut conjuncts = Vec::new();
        push_conjuncts(filter, &mut conjuncts);
        let mut out = Vec::new();
        for conjunct in conjuncts {
            let mut branches = Vec::new();
            push_disjuncts(conjunct, &mut branches);
            if branches.len() < 2 {
                continue;
            }
            for branch in branches {
                if self.servable(collection, branch, var_name, ctx) {
                    continue;
                }
                let mut fields: Vec<String> = self
                    .composite_terms(branch, var_name, ctx)
                    .into_iter()
                    .map(|(f, _)| f)
                    .collect();
                fields.dedup();
                let hint = if fields.is_empty() {
                    "no index can serve this condition".to_string()
                } else {
                    format!(
                        "an index on {} would serve it",
                        fields
                            .iter()
                            .map(|f| format!("`{f}`"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                out.push(format!(
                    "optimizer: OR scanned, no index serves the branch `{}` ({hint})",
                    super::format_expression(branch)
                ));
            }
        }
        out
    }

    /// Whether reading the range `cond` from the single-field index on its
    /// field returns every row the FILTER (`terms`) can accept. A sparse
    /// index has no entry for a null or missing value, which `<` and `<=`
    /// (and `>=` null) accept, so it serves such a range only when another
    /// term rejects null. Anything but a range is decided elsewhere.
    fn range_read_is_exact(
        &self,
        collection: &Collection,
        cond: &IndexableCondition,
        terms: &[(String, CompositeTerm)],
    ) -> bool {
        if !is_range_op(&cond.op) {
            return true;
        }
        match collection.get_single_field_index_for_field(&cond.field) {
            Some(index) if index.sparse => rejects_null(&cond.field, terms),
            _ => true,
        }
    }

    /// The AND'd LIKE conditions of `filter` on `var`'s fields, with their
    /// pattern: `v.f LIKE p` and `LIKE(v.f, p[, case_insensitive])`. Either
    /// form matches only texts holding the trigrams of `p`'s literal runs.
    fn like_terms(
        &self,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> Vec<(String, String)> {
        let mut conjuncts = Vec::new();
        push_conjuncts(filter, &mut conjuncts);
        let mut out = Vec::new();
        for conjunct in conjuncts {
            let (field_expr, pattern_expr) = match conjunct {
                Expression::BinaryOp {
                    left,
                    op: BinaryOperator::Like,
                    right,
                } => (left.as_ref(), right.as_ref()),
                Expression::FunctionCall { name, args }
                    if name.eq_ignore_ascii_case("LIKE") && (2..=3).contains(&args.len()) =>
                {
                    (&args[0], &args[1])
                }
                _ => continue,
            };
            let Some(field) = self.extract_field_path(field_expr, var_name) else {
                continue;
            };
            if let Some(Value::String(pattern)) =
                self.extract_indexable_value(pattern_expr, var_name, ctx)
            {
                out.push((field, pattern));
            }
        }
        out
    }

    /// The first LIKE of `filter` whose field has a trigram index and whose
    /// pattern has a literal run of three characters or more: the index and
    /// those trigrams.
    fn trigram_read(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> Option<(
        crate::storage::index::Index,
        std::collections::BTreeSet<String>,
    )> {
        self.like_terms(filter, var_name, ctx)
            .into_iter()
            .find_map(|(field, pattern)| {
                let index = trigram_index_on(collection, &field)?;
                let grams = crate::storage::index::like_trigrams(&pattern);
                (!grams.is_empty()).then_some((index, grams))
            })
    }

    /// Candidates for a `LIKE "%term%"` from a trigram index: every document
    /// whose text holds the pattern's trigrams, a superset of the matches the
    /// caller's FILTER re-check keeps.
    fn lookup_trigram(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> Option<(Vec<crate::storage::Document>, String, String)> {
        let (index, grams) = self.trigram_read(collection, filter, var_name, ctx)?;
        let cap = self.max_intermediate_rows().saturating_add(1);
        let docs = collection.index_trigram_candidates(&index, &grams, cap)?;
        Some((docs, index.name, "Trigram".to_string()))
    }

    /// An `OR` conjunct served as the union of what an index returns for
    /// each of its `branches` (every one planned servable before any is
    /// read). The rows are a superset of the matches, deduplicated by key;
    /// the caller re-checks every FILTER.
    fn read_union(
        &self,
        collection: &Collection,
        branches: &[Expression],
        var_name: &str,
        ctx: &Context,
    ) -> Option<(Vec<crate::storage::Document>, String, String)> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for branch in branches {
            let (docs, name, _) =
                self.lookup_index_for_filter_limited(collection, branch, var_name, ctx, None)?;
            if !names.contains(&name) {
                names.push(name);
            }
            out.extend(docs.into_iter().filter(|d| seen.insert(d.key.clone())));
            if out.len() > self.max_intermediate_rows() {
                break; // the caller's budget check reports it
            }
        }
        Some((out, names.join(" | "), "Union".to_string()))
    }

    /// Every AND'd conjunct of `filter` the composite planner can use:
    /// `==` and ranges (as [`Self::extract_indexable_condition`] reads them,
    /// the field on either side), `IN` lists (nulls kept), `!=` and `NOT IN`.
    fn composite_terms(
        &self,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> Vec<(String, CompositeTerm)> {
        let mut conjuncts = Vec::new();
        push_conjuncts(filter, &mut conjuncts);
        let mut out = Vec::new();
        for conjunct in conjuncts {
            let Expression::BinaryOp { left, op, right } = conjunct else {
                continue;
            };
            match op {
                BinaryOperator::In | BinaryOperator::NotIn => {
                    let Some(field) = self.extract_field_path(left, var_name) else {
                        continue;
                    };
                    let Some(Value::Array(items)) =
                        self.extract_indexable_value(right, var_name, ctx)
                    else {
                        continue;
                    };
                    if items.len() > MAX_INDEXED_IN_KEYS {
                        continue;
                    }
                    let term = if matches!(op, BinaryOperator::In) {
                        CompositeTerm::In(items)
                    } else {
                        CompositeTerm::Not(items)
                    };
                    out.push((field, term));
                }
                BinaryOperator::NotEqual => {
                    let side = |f: &Expression, v: &Expression| {
                        Some((
                            self.extract_field_path(f, var_name)?,
                            self.extract_indexable_value(v, var_name, ctx)?,
                        ))
                    };
                    if let Some((field, value)) = side(left, right).or_else(|| side(right, left)) {
                        out.push((field, CompositeTerm::Not(vec![value])));
                    }
                }
                _ => {
                    let Some(c) = self.extract_indexable_condition(conjunct, var_name, ctx) else {
                        continue;
                    };
                    let term = match c.op {
                        BinaryOperator::Equal => CompositeTerm::Eq(c.value),
                        ref r if is_range_op(r) => CompositeTerm::Range(c.op, c.value),
                        _ => continue,
                    };
                    out.push((c.field, term));
                }
            }
        }
        out
    }

    /// Serve `filter` from a multi-field index (see [`composite_plan`]):
    /// one bounded read per combination of the fixed fields' values and
    /// interval of the next field.
    ///
    /// Without `only`, the index whose plan uses the most fields wins, if it
    /// uses at least `min_fields`. With `only`, that index alone is tried.
    /// The rows returned are a superset of the matches; the caller re-checks
    /// every FILTER.
    #[allow(clippy::too_many_arguments)]
    fn lookup_composite(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
        only: Option<&str>,
        min_fields: usize,
        limit: Option<usize>,
    ) -> Option<(Vec<crate::storage::Document>, String, String)> {
        let terms = self.composite_terms(filter, var_name, ctx);
        let plan = best_composite_plan(collection, &terms, only, min_fields)?;
        self.run_composite(collection, plan, limit)
    }

    /// Read a compound-index `plan`: one bounded read per combination of
    /// the fixed fields' values and interval of the next field.
    fn run_composite(
        &self,
        collection: &Collection,
        plan: CompositePlan,
        limit: Option<usize>,
    ) -> Option<(Vec<crate::storage::Document>, String, String)> {
        let cap = limit
            .or(self.scan_cap())
            .unwrap_or(usize::MAX)
            .min(self.max_intermediate_rows().saturating_add(1));
        let unbounded = [(None, None)];
        let intervals: &[(IntervalBound, IntervalBound)] = match &plan.next {
            Some(intervals) => intervals,
            None => &unbounded,
        };
        let snapshot = collection.scan_snapshot()?;
        let mut out = Vec::new();
        // Odometer over the IN lists: one read per combination and interval.
        let mut at = vec![0usize; plan.eq_lists.len()];
        if plan.eq_lists.iter().all(|l| !l.is_empty()) {
            'combos: loop {
                let combo: Vec<Value> = plan
                    .eq_lists
                    .iter()
                    .zip(&at)
                    .map(|(l, &i)| l[i].clone())
                    .collect();
                for (lo, hi) in intervals {
                    self.check_budget(out.len()).ok()?;
                    let range = collection.composite_key_range(
                        &plan.index,
                        &combo,
                        lo.as_ref().map(|(v, inc)| (v, *inc)),
                        hi.as_ref().map(|(v, inc)| (v, *inc)),
                        plan.nulls_rejected,
                    )?;
                    out.extend(collection.index_scan_range_at(
                        &snapshot,
                        range,
                        cap - out.len(),
                    )?);
                    if out.len() >= cap {
                        break 'combos; // the caller's budget check reports an overflow
                    }
                }
                let mut d = at.len();
                while d > 0 {
                    d -= 1;
                    at[d] += 1;
                    if at[d] < plan.eq_lists[d].len() {
                        break;
                    }
                    at[d] = 0;
                }
                if at.iter().all(|&i| i == 0) {
                    break;
                }
            }
        }
        let type_str = format!("{:?}", plan.index.index_type);
        Some((out, plan.index.name, type_str))
    }

    /// The key ranges of the compound index
    /// [`Self::lookup_index_for_filter_limited`] would read for `filter`, in
    /// the order it reads them, as `(prefix, start, end)`; `None` when its
    /// first choice is anything else, or declines. For a caller that reads
    /// the candidates' stored bytes itself and re-checks the FILTER on each.
    ///
    /// `whole` is a caller that reads every match (a COLLECT folded into
    /// the read): it declines, as the lookup does, when the scan costs
    /// less. A caller that keeps a few rows as it streams (SORT + LIMIT)
    /// reads the index whatever its size, for memory's sake.
    pub(super) fn composite_read_ranges(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
        whole: bool,
    ) -> Option<Vec<KeyRange>> {
        if collection
            .get_shard_config()
            .is_some_and(|c| c.num_shards > 0)
        {
            return None;
        }
        let candidates = self.read_candidates(collection, filter, var_name, ctx);
        let ranked = self.rank_with_estimates(collection, candidates, var_name, ctx);
        if whole && self.scan_beats_reads(collection, &ranked, var_name, ctx) {
            return None;
        }
        let Some((_, ReadPlan::Composite(plan))) = ranked.into_iter().next() else {
            return None;
        };
        composite_plan_ranges(collection, &plan)
    }

    /// The key ranges a hint naming the compound index `name` reads for
    /// `filter`, in the order it reads them: what
    /// [`Self::lookup_with_hint`] runs for that index. `None` when it would
    /// not serve the FILTER.
    pub(super) fn hinted_composite_read(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
        name: &str,
    ) -> Option<Vec<KeyRange>> {
        if collection
            .get_shard_config()
            .is_some_and(|c| c.num_shards > 0)
        {
            return None;
        }
        let terms = self.composite_terms(filter, var_name, ctx);
        let plan = best_composite_plan(collection, &terms, Some(name), 1)?;
        composite_plan_ranges(collection, &plan)
    }

    /// The entries of the single-field index
    /// [`Self::lookup_index_for_filter_limited`] would read for `filter`,
    /// as `(prefix, start, end)`, when its first choice is a range read
    /// upwards (`>`, `>=`) on such an index; `None` for any other read. For a
    /// caller that reads the candidates' stored bytes itself and re-checks
    /// the FILTER on each.
    pub(super) fn single_range_read(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> Option<KeyRange> {
        if collection
            .get_shard_config()
            .is_some_and(|c| c.num_shards > 0)
        {
            return None;
        }
        let candidates = self.read_candidates(collection, filter, var_name, ctx);
        let ranked = self.rank_with_estimates(collection, candidates, var_name, ctx);
        if self.scan_beats_reads(collection, &ranked, var_name, ctx) {
            return None;
        }
        let Some((_, ReadPlan::Single(cond, name, _))) = ranked.into_iter().next() else {
            return None;
        };
        // `<` and `<=` are read from the bound down: another order of rows,
        // left to the read that walks it.
        let inclusive = match cond.op {
            BinaryOperator::GreaterThan => false,
            BinaryOperator::GreaterThanOrEqual => true,
            _ => return None,
        };
        if cond.field == "_key" || cond.field == "_id" {
            return None;
        }
        let index = collection.get_single_field_index_for_field(&cond.field)?;
        if index.name != name {
            return None;
        }
        let value = normalized_index_value(&cond.value);
        Some(Collection::single_field_key_range(
            &index.name,
            &value,
            inclusive,
        ))
    }

    /// [`Self::lookup_index_for_filter_limited`] honouring an index hint.
    ///
    /// The hinted indexes are tried first, in order. When none can serve the
    /// FILTER, a forced hint is an error; otherwise the optimizer's own choice
    /// applies.
    pub(super) fn lookup_index_for_filter_hinted(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
        limit: Option<usize>,
        hint: Option<&IndexHint>,
    ) -> DbResult<Option<(Vec<crate::storage::Document>, String, String)>> {
        let Some(hint) = hint.filter(|h| !h.names.is_empty()) else {
            return Ok(
                self.lookup_index_for_filter_limited(collection, filter, var_name, ctx, limit)
            );
        };
        if let Some(hit) = self.lookup_with_hint(collection, filter, var_name, ctx, limit, hint) {
            return Ok(Some(hit));
        }
        if hint.force {
            return Err(hint.unserved_error(collection));
        }
        Ok(self.lookup_index_for_filter_limited(collection, filter, var_name, ctx, limit))
    }

    /// [`Self::lookup_index_for_filter_hinted`], planned without reading:
    /// the first hinted index that would serve `filter`, else the
    /// planner's choice, else (forced) the error the run raises.
    pub(super) fn plan_index_read_hinted(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
        hint: Option<&IndexHint>,
        limited: bool,
    ) -> DbResult<PlannedRead> {
        let Some(hint) = hint.filter(|h| !h.names.is_empty()) else {
            return Ok(self.plan_index_read(collection, filter, var_name, ctx, limited));
        };
        if let Some(read) = self.plan_with_hint(collection, filter, var_name, ctx, hint) {
            return Ok(read);
        }
        if hint.force {
            return Err(hint.unserved_error(collection));
        }
        Ok(self.plan_index_read(collection, filter, var_name, ctx, limited))
    }

    /// [`Self::lookup_with_hint`], planned: each hinted index in turn, by
    /// the rules its read applies.
    fn plan_with_hint(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
        hint: &IndexHint,
    ) -> Option<PlannedRead> {
        let indexes = collection.readable_indexes();
        let candidates = self.ordered_index_candidates(filter, var_name, ctx);
        let terms = self.composite_terms(filter, var_name, ctx);
        for name in &hint.names {
            let Some(index) = indexes.iter().find(|i| i.name == *name) else {
                // Not a regular index: a geo one, which only the rows decide.
                if collection
                    .readable_geo_indexes()
                    .iter()
                    .any(|g| g.name == *name)
                    && self.geo_may_serve(collection, filter, var_name, ctx)
                {
                    return Some(PlannedRead::Maybe);
                }
                continue;
            };
            let serves = if matches!(index.index_type, IndexType::Multikey | IndexType::NonEmpty) {
                let mut conjuncts = Vec::new();
                push_conjuncts(filter, &mut conjuncts);
                self.posting_values(index, &conjuncts, &terms, var_name)
                    .is_some()
            } else if index.index_type == IndexType::Trigram {
                self.trigram_read(collection, filter, var_name, ctx)
                    .filter(|(trigram, _)| trigram.name == *name)
                    .is_some_and(|(trigram, grams)| {
                        // The read steps aside past this; counting up to it
                        // says whether it would.
                        let cap = self.max_intermediate_rows().saturating_add(1);
                        let worthwhile = (collection.count() / 4).max(1024).min(cap);
                        let plan = ReadPlan::Trigram(trigram, grams);
                        self.estimate_read(collection, &plan, worthwhile, var_name, ctx)
                            <= worthwhile
                    })
            } else if index.fields.len() == 1 {
                candidates.iter().any(|c| {
                    c.field == index.fields[0]
                        && self.plan_single_field(collection, c, &terms).is_some()
                })
            } else {
                best_composite_plan(collection, &terms, Some(name), 1).is_some()
            };
            if serves {
                return Some(PlannedRead::Index(name.clone()));
            }
        }
        None
    }

    fn lookup_with_hint(
        &self,
        collection: &Collection,
        filter: &Expression,
        var_name: &str,
        ctx: &Context,
        limit: Option<usize>,
        hint: &IndexHint,
    ) -> Option<(Vec<crate::storage::Document>, String, String)> {
        let indexes = collection.readable_indexes();
        let candidates = self.ordered_index_candidates(filter, var_name, ctx);
        let terms = self.composite_terms(filter, var_name, ctx);
        for name in &hint.names {
            if let Some(index) = indexes.iter().find(|i| i.name == *name) {
                let type_str = format!("{:?}", index.index_type);
                if matches!(index.index_type, IndexType::Multikey | IndexType::NonEmpty) {
                    let mut conjuncts = Vec::new();
                    push_conjuncts(filter, &mut conjuncts);
                    if let Some(values) = self.posting_values(index, &conjuncts, &terms, var_name) {
                        return self.execute_read(
                            collection,
                            ReadPlan::Posting(index.clone(), values),
                            var_name,
                            ctx,
                            limit,
                        );
                    }
                } else if index.index_type == IndexType::Trigram {
                    if let Some(hit) = self
                        .lookup_trigram(collection, filter, var_name, ctx)
                        .filter(|(_, used, _)| used == name)
                    {
                        return Some(hit);
                    }
                } else if index.fields.len() == 1 {
                    let mut interval_tried = false;
                    for cond in candidates.iter().filter(|c| {
                        c.field == index.fields[0]
                            && self.range_read_is_exact(collection, c, &terms)
                    }) {
                        // The field's ranges as one interval, before any
                        // one of them alone.
                        if is_range_op(&cond.op) && !interval_tried {
                            interval_tried = true;
                            if let Some(hit) = single_field_interval(index.clone(), &terms)
                                .and_then(|plan| self.run_composite(collection, plan, limit))
                            {
                                return Some(hit);
                            }
                        }
                        if let Some(docs) = self.use_index_for_condition(collection, cond, limit) {
                            return Some((docs, index.name.clone(), type_str));
                        }
                    }
                } else if let Some(hit) =
                    self.lookup_composite(collection, filter, var_name, ctx, Some(name), 1, limit)
                {
                    return Some(hit);
                }
            } else if let Some(hit) =
                self.geo_lookup_for_filter(collection, filter, var_name, ctx, Some(name), limit)
            {
                return Some(hit);
            }
        }
        None
    }

    /// True when the FILTER expression is exactly one indexable comparison —
    /// i.e. the index lookup returns precisely the rows the FILTER accepts,
    /// so a LIMIT can be pushed into the lookup. AND/OR trees are excluded:
    /// only one conjunct feeds the index and the rest re-filter afterwards.
    pub(super) fn filter_fully_covered_by_index(
        &self,
        expr: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> bool {
        match expr {
            Expression::BinaryOp { op, .. } => {
                matches!(
                    op,
                    BinaryOperator::Equal
                        | BinaryOperator::LessThan
                        | BinaryOperator::LessThanOrEqual
                        | BinaryOperator::GreaterThan
                        | BinaryOperator::GreaterThanOrEqual
                        | BinaryOperator::In
                ) && self
                    .extract_indexable_condition(expr, var_name, ctx)
                    .is_some()
            }
            _ => false,
        }
    }

    /// Split a JOIN condition into an equi-join term `var.field == key_expr`
    /// where `key_expr` does not reference `var` (it is evaluated against the
    /// left row instead). Returns the field path on `var`, the key expression
    /// for the other side, and whether the term is the *entire* condition —
    /// when it was pulled out of an AND, the remaining conjuncts must be
    /// re-checked per matched pair.
    pub(super) fn extract_equi_join_term<'e>(
        &self,
        condition: &'e Expression,
        var_name: &str,
    ) -> Option<(String, &'e Expression, bool)> {
        match condition {
            Expression::BinaryOp {
                left,
                op: BinaryOperator::Equal,
                right,
            } => {
                if let Some(field) = self.extract_field_path(left, var_name) {
                    if !expression_references_var(right, var_name) {
                        return Some((field, right.as_ref(), true));
                    }
                }
                if let Some(field) = self.extract_field_path(right, var_name) {
                    if !expression_references_var(left, var_name) {
                        return Some((field, left.as_ref(), true));
                    }
                }
                None
            }
            Expression::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => self
                .extract_equi_join_term(left, var_name)
                .or_else(|| self.extract_equi_join_term(right, var_name))
                .map(|(field, expr, _)| (field, expr, false)),
            _ => None,
        }
    }

    /// Extract a concrete value from the non-field side of a comparison.
    ///
    /// Accepts literals, bind variables, and any expression that can be
    /// evaluated against `ctx` without referencing `var_name` (the FOR-loop
    /// variable being filtered). This is what allows correlated subqueries
    /// like `FILTER rel._key == doc.organisation_id` to use an index lookup:
    /// `doc.organisation_id` evaluates fine against the parent context, and
    /// the result is fed to the index path.
    pub(super) fn extract_indexable_value(
        &self,
        expr: &Expression,
        var_name: &str,
        ctx: &Context,
    ) -> Option<Value> {
        match expr {
            Expression::Literal(v) => Some(v.clone()),
            Expression::BindVariable(name) => self.bind_vars.get(name).cloned(),
            _ => {
                // Don't evaluate expressions that reference the FOR variable
                // (those depend on the row being filtered, not on parent state).
                if expression_references_var(expr, var_name) {
                    return None;
                }
                self.evaluate_expr_with_context(expr, ctx).ok()
            }
        }
    }

    /// Extract field path from an expression
    #[allow(clippy::only_used_in_recursion)]
    pub(super) fn extract_field_path(&self, expr: &Expression, var_name: &str) -> Option<String> {
        match expr {
            Expression::FieldAccess(base, field) => {
                if let Expression::Variable(name) = base.as_ref() {
                    if name == var_name {
                        return Some(field.clone());
                    }
                }
                if let Some(base_path) = self.extract_field_path(base, var_name) {
                    return Some(format!("{}.{}", base_path, field));
                }
                None
            }
            _ => None,
        }
    }

    /// Extract a vector (array of f32) from a JSON value
    /// The query of a vector search: an array of numbers, or a text
    /// embedded with the index's own provider and model (card #1003).
    pub(super) fn query_vector_of(
        &self,
        value: &Value,
        collection: &str,
        index: &str,
        context: &str,
    ) -> DbResult<Vec<f32>> {
        let Some(text) = value.as_str() else {
            return Self::extract_vector_arg(value, context);
        };
        let config = self
            .get_collection(collection)?
            .get_all_vector_index_configs()
            .into_iter()
            .find(|c| c.name == index)
            .ok_or_else(|| {
                DbError::ExecutionError(format!("{context}: no vector index '{index}'"))
            })?;
        let db = self.database.as_deref().unwrap_or("_system");
        crate::storage::collection::vector::embed_query_text(self.storage, db, &config, text)
    }

    /// A query vector; or, for a multivector index (card #1005), a list of
    /// them, given end to end.
    pub(super) fn extract_vector_arg(value: &Value, context: &str) -> DbResult<Vec<f32>> {
        match value {
            Value::Array(arr) if arr.first().is_some_and(Value::is_array) => {
                let mut out = Vec::new();
                for row in arr {
                    out.extend(Self::extract_vector_arg(row, context)?);
                }
                Ok(out)
            }
            Value::Array(arr) => arr
                .iter()
                .map(|v| {
                    v.as_f64().map(|f| f as f32).ok_or_else(|| {
                        DbError::ExecutionError(format!("{} must be an array of numbers", context))
                    })
                })
                .collect(),
            _ => Err(DbError::ExecutionError(format!(
                "{} must be an array",
                context
            ))),
        }
    }

    /// Use index for a condition lookup. `limit` caps the number of fetched
    /// documents (LIMIT pushdown); pass `None` for the full result.
    pub(super) fn use_index_for_condition(
        &self,
        collection: &Collection,
        condition: &IndexableCondition,
        limit: Option<usize>,
    ) -> Option<Vec<crate::storage::Document>> {
        // Fast-path: `_key` is the primary key, served by a direct RocksDB get()
        // instead of a full prefix scan + in-memory filter.
        // `_id` is `"<collection>/<key>"`, so `_id == x` / `_id IN [..]` is a
        // primary-key lookup on the part after the collection prefix.
        if condition.field == "_id" {
            return self.id_fast_path(collection, condition);
        }
        if condition.field == "_key" {
            return self.key_fast_path(collection, condition);
        }

        // Normalize the value for index lookup
        // If it's a float that's actually an integer (e.g., 30.0), convert to integer
        // This handles the case where SDBQL parses "30" as 30.0 but data has integer 30
        let normalized_value = normalized_index_value(&condition.value);

        match condition.op {
            BinaryOperator::Equal => {
                if let Some(k) = limit {
                    // Same normalized-then-original two-try as the unlimited path
                    if let Some(docs) =
                        collection.index_lookup_eq_limit(&condition.field, &normalized_value, k)
                    {
                        if !docs.is_empty() {
                            return Some(docs);
                        }
                    }
                    return collection.index_lookup_eq_limit(&condition.field, &condition.value, k);
                }
                // Try with normalized value first
                if let Some(docs) = collection.index_lookup_eq(&condition.field, &normalized_value)
                {
                    if !docs.is_empty() {
                        return Some(docs);
                    }
                }
                // Fall back to original value
                collection.index_lookup_eq(&condition.field, &condition.value)
            }
            // A range read is bounded by the row ceiling, one past it, so the
            // budget check that follows rejects an oversized range instead of
            // the scan quietly stopping short.
            BinaryOperator::GreaterThan => collection.index_lookup_gt(
                &condition.field,
                &normalized_value,
                limit.or(self.scan_cap()),
            ),
            BinaryOperator::GreaterThanOrEqual => collection.index_lookup_gte(
                &condition.field,
                &normalized_value,
                limit.or(self.scan_cap()),
            ),
            BinaryOperator::LessThan => collection.index_lookup_lt(
                &condition.field,
                &normalized_value,
                limit.or(self.scan_cap()),
            ),
            BinaryOperator::LessThanOrEqual => collection.index_lookup_lte(
                &condition.field,
                &normalized_value,
                limit.or(self.scan_cap()),
            ),
            BinaryOperator::In => self.index_lookup_in(collection, condition, limit),
            BinaryOperator::Like => {
                let prefix = condition.value.as_str()?;
                let cap = limit.unwrap_or(self.max_intermediate_rows().saturating_add(1));
                index_prefix_scan(collection, &condition.field, prefix, cap)
            }
            _ => None,
        }
    }

    /// `field IN [k1, k2, …]`: one equality lookup per distinct key. Keys are
    /// deduplicated by their index encoding (numbers compare as f64 there,
    /// like `==`), so each matching document is returned once.
    fn index_lookup_in(
        &self,
        collection: &Collection,
        condition: &IndexableCondition,
        limit: Option<usize>,
    ) -> Option<Vec<crate::storage::Document>> {
        let Value::Array(items) = &condition.value else {
            return None;
        };
        // Establish that an index exists before claiming the lookup, so an
        // empty list does not report an index it never touched. A sparse
        // index holds no null entries, so a list with null needs the scan.
        let index = regular_index_on(collection, &condition.field)?;
        if index.sparse && items.iter().any(Value::is_null) {
            return None;
        }
        let mut seen: HashSet<Vec<u8>> = HashSet::with_capacity(items.len());
        let mut out = Vec::new();
        for item in items {
            if !seen.insert(crate::storage::codec::encode_key(item)) {
                continue;
            }
            let docs = match limit {
                Some(k) => {
                    let remaining = k.saturating_sub(out.len());
                    if remaining == 0 {
                        break;
                    }
                    collection.index_lookup_eq_limit(&condition.field, item, remaining)?
                }
                None => collection.index_lookup_eq(&condition.field, item)?,
            };
            out.extend(docs);
            if out.len() > self.max_intermediate_rows() {
                break; // the caller's budget check reports it
            }
        }
        Some(out)
    }

    /// Primary-key point-lookup for `doc._key == <expr>`.
    /// Returns `Some(Vec)` for equality (treated as an indexed lookup so the
    /// scan path is skipped) and `None` for non-equality ops so range filters
    /// fall through to the scan path.
    fn id_fast_path(
        &self,
        collection: &Collection,
        condition: &IndexableCondition,
    ) -> Option<Vec<crate::storage::Document>> {
        // Ask `Document` for the prefix rather than assuming its format: the
        // stored collection name can carry the database.
        let probe =
            crate::storage::Document::with_key(&collection.name, "\u{0}".into(), Value::Null);
        let prefix = probe.id.strip_suffix('\u{0}')?.to_string();
        let to_key = |v: &Value| {
            v.as_str()?
                .strip_prefix(prefix.as_str())
                .map(str::to_string)
        };

        let keys = match (&condition.op, &condition.value) {
            // An `_id` of another collection, or a non-string, matches nothing.
            (BinaryOperator::Equal, v) => {
                Value::Array(to_key(v).map(Value::String).into_iter().collect())
            }
            (BinaryOperator::In, Value::Array(ids)) => {
                Value::Array(ids.iter().filter_map(to_key).map(Value::String).collect())
            }
            _ => return None,
        };
        self.key_fast_path(
            collection,
            &IndexableCondition {
                field: "_key".to_string(),
                op: BinaryOperator::In,
                value: keys,
            },
        )
    }

    fn key_fast_path(
        &self,
        collection: &Collection,
        condition: &IndexableCondition,
    ) -> Option<Vec<crate::storage::Document>> {
        // In a transaction, a document it has written reads as staged
        // (and one it deleted as missing).
        let get = |key: &str| match self.staged_in_transaction(collection, key) {
            Some(staged) => Ok(staged),
            None => match collection.get(key) {
                Ok(doc) => Ok(Some(doc)),
                Err(DbError::DocumentNotFound(_)) => Ok(None),
                Err(e) => Err(e),
            },
        };
        if let (BinaryOperator::In, Value::Array(keys)) = (&condition.op, &condition.value) {
            let mut seen: HashSet<&str> = HashSet::with_capacity(keys.len());
            let mut out = Vec::new();
            for key in keys.iter().filter_map(Value::as_str) {
                if !seen.insert(key) {
                    continue;
                }
                match get(key) {
                    Ok(Some(doc)) => out.push(doc),
                    Ok(None) => {}
                    Err(_) => return None,
                }
            }
            return Some(out);
        }
        if !matches!(condition.op, BinaryOperator::Equal) {
            return None;
        }
        // `_key` is always a string at insert time; a non-string literal
        // cannot match any document.
        let Some(key) = condition.value.as_str() else {
            return Some(Vec::new());
        };
        match get(key) {
            Ok(Some(doc)) => Some(vec![doc]),
            Ok(None) => Some(Vec::new()),
            Err(_) => None,
        }
    }

    /// The rows of `FOR v IN c FILTER v._key == x` (or `_id`, or `IN` a
    /// list), read by key for each outer row: what the stored documents and
    /// the executor's transaction say together. `None` when the FILTER is
    /// anything else, which is left to the scan.
    pub(super) fn rows_by_key(
        &self,
        for_clause: &crate::sdbql::ast::ForClause,
        filter: &Expression,
        rows: &[Context],
        scan_limit: Option<usize>,
    ) -> DbResult<Option<Vec<Context>>> {
        let Ok(collection) = self.get_collection(&for_clause.collection) else {
            return Ok(None);
        };
        // A sharded collection's documents are in its shards.
        if collection
            .get_shard_config()
            .is_some_and(|c| c.num_shards > 0)
        {
            return Ok(None);
        }
        let mut out = Vec::new();
        for ctx in rows {
            let Some(condition) = self
                .extract_indexable_condition(filter, &for_clause.variable, ctx)
                .filter(|c| {
                    (c.field == "_key" || c.field == "_id")
                        && matches!(c.op, BinaryOperator::Equal | BinaryOperator::In)
                })
            else {
                return Ok(None);
            };
            let Some(docs) = self.use_index_for_condition(&collection, &condition, None) else {
                return Ok(None);
            };
            for doc in docs.into_iter().take(scan_limit.unwrap_or(usize::MAX)) {
                let mut row = ctx.clone();
                row.insert(for_clause.variable.clone(), doc.into_value());
                out.push(row);
            }
            self.check_budget(out.len())?;
        }
        Ok(Some(out))
    }

    /// What the executor's transaction has staged for `key` of `collection`:
    /// `Some(None)` when it deleted it, `None` when it did not write it (or
    /// there is no transaction).
    pub(super) fn staged_in_transaction(
        &self,
        collection: &Collection,
        key: &str,
    ) -> Option<Option<crate::storage::Document>> {
        let writer = self.tx_writer.as_ref()?;
        let tx = writer.tx.read().ok()?;
        if tx.operations.is_empty() {
            return None;
        }
        let staged = collection.tx_staged_document(&tx, key);
        if let (Some(reads), Some(Some(_))) = (&self.document_reads, &staged) {
            reads.add(1);
        }
        staged
    }

    /// Whether the executor's transaction has staged a write to `collection`
    /// (a name of the executor's database). Its scans then read through
    /// [`Self::overlay_staged`], and every path that reads an index or the
    /// stored bytes instead steps aside, as for a row policy: the staged
    /// documents are in neither.
    pub(super) fn tx_wrote(&self, collection: &str) -> bool {
        let Some(writer) = self.tx_writer.as_ref() else {
            return false;
        };
        let Ok(tx) = writer.tx.read() else {
            return false;
        };
        let db = self.database.as_deref().unwrap_or("");
        tx.operations
            .iter()
            .any(|op| op.collection() == collection && op.database() == db)
    }

    /// How many documents the executor's transaction has added to
    /// `collection`, net of those it deleted.
    pub(super) fn tx_count_delta(&self, collection: &str) -> i64 {
        let Some(writer) = self.tx_writer.as_ref() else {
            return 0;
        };
        let Ok(tx) = writer.tx.read() else {
            return 0;
        };
        let db = self.database.as_deref().unwrap_or("");
        tx.operations
            .iter()
            .filter(|op| op.collection() == collection && op.database() == db)
            .map(|op| match op {
                crate::transaction::Operation::Insert { .. } => 1,
                crate::transaction::Operation::Delete { .. } => -1,
                _ => 0,
            })
            .sum()
    }

    /// `docs`, a scan of `collection` in key order, as the executor's
    /// transaction sees it: without the documents it deleted, with those it
    /// updated as staged, and with those it inserted at their place in key
    /// order.
    pub(super) fn overlay_staged(&self, collection: &Collection, docs: Vec<Value>) -> Vec<Value> {
        let Some(writer) = self.tx_writer.as_ref() else {
            return docs;
        };
        let Ok(tx) = writer.tx.read() else {
            return docs;
        };
        let mut staged = collection.tx_staged_documents(&tx);
        if staged.is_empty() {
            return docs;
        }
        if let Some(reads) = &self.document_reads {
            reads.add(staged.values().flatten().count() as u64);
        }
        let mut out = Vec::with_capacity(docs.len() + staged.len());
        let mut pending = staged
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .peekable();
        for doc in docs {
            let key = doc.get("_key").and_then(Value::as_str).unwrap_or("");
            // Staged keys that sort before this document and were not stored.
            while let Some(next) = pending.next_if(|k| k.as_str() < key) {
                if let Some(Some(new)) = staged.remove(&next) {
                    out.push(new);
                }
            }
            if pending.next_if(|k| k.as_str() == key).is_some() {
                if let Some(Some(new)) = staged.remove(key) {
                    out.push(new);
                }
            } else {
                out.push(doc);
            }
        }
        for key in pending {
            if let Some(Some(new)) = staged.remove(&key) {
                out.push(new);
            }
        }
        out
    }

    /// Whether this FILTER miss is allowed to create `_auto_{field}`.
    /// Does not create. EXPLAIN uses the same predicate.
    ///
    /// Cheap checks first: this runs on the FILTER path of every query against
    /// a collection, so the storage reads must sit behind the in-memory ones.
    /// The opt-in flag comes next: it is off by default, so it ends nearly
    /// every call, and it is read once per query (a correlated subquery calls
    /// this once per run). Then the shard config, the document count, and the
    /// index list, borrowed from the cached snapshot (`get_all_indexes` would
    /// clone every definition).
    pub(super) fn would_auto_index(
        &self,
        collection: &Collection,
        field: &str,
        value: Option<&Value>,
    ) -> bool {
        if value.is_some_and(Value::is_null) {
            return false;
        }
        if !field_is_auto_indexable(field) {
            return false;
        }
        // Creating an index is a write, and the query routes that reach here
        // are classified Read (`/cursor`, `/sql`, `/nl`, `/explain`, the
        // driver's Query op, ...). Absence of a principal is *not* permission:
        // an executor built without one — internal refreshes, jobs, stream
        // tasks — does not auto-index either.
        match &self.principal {
            Some(p) if p.can_write || p.can_admin => {}
            _ => return false,
        }
        if crate::storage::is_protected_collection(&collection.name)
            || collection_bare_name(&collection.name).starts_with('_')
        {
            return false;
        }
        if !self.auto_index_enabled(collection) {
            return false;
        }
        if collection
            .get_shard_config()
            .is_some_and(|c| c.num_shards > 0)
        {
            return false;
        }
        let max_docs = auto_index_max_docs();
        if max_docs > 0 && collection.count() > max_docs {
            return false;
        }
        let meta = collection.index_meta();
        let indexes = meta.as_deref().map_or(&[][..], |m| m.indexes.as_slice());
        // One being built covers its field too.
        // A trigram index does not answer `==`, so it does not cover the field.
        if indexes
            .iter()
            .any(|i| i.fields.len() == 1 && i.fields[0] == field && !i.index_type.is_posting())
        {
            return false;
        }
        indexes.iter().filter(|i| is_auto_index(i)).count() < AUTO_INDEX_CAP
    }

    /// Create a persistent `_auto_{field}` index when allowed. `true` only if
    /// `create_index` succeeded and the index can actually serve a lookup — a
    /// failed backfill must not look ready.
    pub(super) fn maybe_auto_index(
        &self,
        collection: &Collection,
        field: &str,
        value: Option<&Value>,
    ) -> bool {
        if !self.would_auto_index(collection, field, value) {
            return false;
        }
        let name = auto_index_name(field);
        let spec = IndexSpec::Regular {
            name: name.clone(),
            fields: vec![field.to_string()],
            index_type: IndexType::Persistent,
            unique: false,
            sparse: true,
        };
        match collection.create_index(
            name.clone(),
            vec![field.to_string()],
            IndexType::Persistent,
            false,
        ) {
            Ok(stats) if stats.indexed_documents == 0 => {
                // No document carries the field — a misspelled or absent name.
                // Keeping the index would burn one of the 16 slots and add
                // write amplification to every later insert for a lookup that
                // can never match.
                if let Err(e) = collection.drop_index(&name) {
                    tracing::warn!(
                        collection = %collection.name,
                        field,
                        error = %e,
                        "could not drop the empty auto-index"
                    );
                }
                false
            }
            Ok(_) => {
                self.propagate_auto_index(collection, &spec);
                true
            }
            Err(e) => {
                tracing::warn!(
                    collection = %collection.name,
                    field,
                    error = %e,
                    "auto-index create failed; falling back to scan"
                );
                false
            }
        }
    }

    fn propagate_auto_index(&self, collection: &Collection, spec: &IndexSpec) {
        let Some(db) = self.database.as_deref() else {
            return;
        };
        if let Some(repl) = self.replication {
            let payload = serde_json::to_vec(spec).ok();
            let target = collection_bare_name(&collection.name).to_string();
            repl.append(crate::sync::log::LogEntry::new_op(
                db,
                target,
                crate::sync::protocol::Operation::CreateIndex,
                spec.name().to_string(),
                payload,
            ));
        }
    }
}

/// A FILTER conjunct the subquery pass can serve: `v.f == S`, `S == v.f` or
/// `v.f IN S`, where `S` holds a subquery and does not read `v`, and `f` has
/// an index that answers exactly what the scan's `==` does.
struct SubqueryKeyTerm<'e> {
    field: String,
    in_list: bool,
    /// `S`, borrowed from the FILTER the re-check evaluates, so planner and
    /// re-check share one memo entry. A copy (what [`conjunction`] makes of
    /// two FILTERs) is a new node address, hence a new entry and a second
    /// run of the subquery on every run of the stage.
    value: &'e Expression,
}

/// A FOR stage served by [`QueryExecutor::try_subquery_index_stage`].
pub(super) struct SubqueryIndexStage {
    /// The stage's rows, every leading FILTER applied.
    pub rows: Vec<Context>,
    pub index_name: String,
    pub index_type: String,
    /// Documents read from the index, before the FILTER re-check.
    pub docs_read: usize,
}

/// `filter`'s AND chain, in order, borrowed.
/// The branches of an `OR` chain, in order; any other expression is one
/// branch.
fn push_disjuncts<'e>(expr: &'e Expression, out: &mut Vec<&'e Expression>) {
    match expr {
        Expression::BinaryOp {
            left,
            op: BinaryOperator::Or,
            right,
        } => {
            push_disjuncts(left, out);
            push_disjuncts(right, out);
        }
        other => out.push(other),
    }
}

pub(super) fn push_conjuncts<'e>(filter: &'e Expression, out: &mut Vec<&'e Expression>) {
    match filter {
        Expression::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            push_conjuncts(left, out);
            push_conjuncts(right, out);
        }
        other => out.push(other),
    }
}

/// `v.a.b` as the path `a.b`: a chain of plain field accesses on `var`, no
/// segment holding a dot. The index splits its field on dots, so a `"a.b"`
/// segment would be read there as `a` then `b`.
fn plain_field_path(expr: &Expression, var: &str) -> Option<String> {
    let mut segments = Vec::new();
    let mut cur = expr;
    loop {
        match cur {
            Expression::FieldAccess(base, field) if !field.contains('.') => {
                segments.push(field.as_str());
                cur = base;
            }
            Expression::Variable(name) if name == var && !segments.is_empty() => break,
            _ => return None,
        }
    }
    segments.reverse();
    Some(segments.join("."))
}

/// A key for which an index lookup returns every document the scan's `==`
/// accepts. Not null: null is never indexed. Not a numeric zero: `encode_key`
/// keeps `-0.0` apart from `0`, which `==` equates. Not an array or object:
/// those are encoded as JSON text, where `1` and `1.0` differ. Every other
/// number is encoded as its f64, so `2` and `2.0` share a key.
fn exact_index_key(value: &Value) -> bool {
    match value {
        Value::Null | Value::Array(_) | Value::Object(_) => false,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::Bool(_) | Value::String(_) => true,
    }
}

/// Whether the first single-field index on `field` (the one the equality
/// lookup reads) is exact. Bloom and Cuckoo answer a definite miss from a
/// filter of `value.to_string()`, where `2` and `2.0` differ, and that filter
/// is filled only when the index is built, so a miss can be wrong; the other
/// types do not serve `==`.
fn exactly_indexed(indexes: &[crate::storage::index::Index], field: &str) -> bool {
    if matches!(field, "_key" | "_id") {
        return true;
    }
    indexes
        .iter()
        .find(|i| i.fields.len() == 1 && i.fields[0] == field && !i.index_type.is_posting())
        .is_some_and(|i| matches!(i.index_type, IndexType::Persistent | IndexType::Hash))
}

impl QueryExecutor<'_> {
    /// Subquery-valued equality and `IN` served by an index: a second pass, tried
    /// only after the planner above has given the stage to the scan.
    ///
    /// The planner never evaluates a subquery (`expression_references_var`
    /// counts every subquery as reading the loop variable), so
    /// `FOR m IN comments FILTER m.card_id IN (FOR c IN cards ... RETURN c._key)`
    /// scanned all 2,022 comments where its hoisted `LET ids = (...)` form read 8
    /// from the index on `card_id`. A subquery the memo can reuse, and that does
    /// not read the loop variable, has one value for the whole stage row, so it
    /// can be a lookup key like a `LET` variable.
    ///
    /// This pass only ever replaces a scan, and returns what the scan returns,
    /// order included: each row's documents are sorted by `_key`, the scan's
    /// `doc:<key>` order, and no LIMIT is pushed into the lookup (which would keep
    /// different rows than the scan without a SORT). So it is limited to what an
    /// index answers exactly as the scan's comparison does: `==` and `IN` (a range
    /// read misses documents whose field is null or missing, and returns index
    /// order), on `_key`, `_id` or a single-field Persistent or Hash index, with
    /// keys [`exact_index_key`] accepts. Servability is decided from the AST and
    /// the index list before anything is evaluated, so a stage that will scan
    /// never runs the subquery here. Every row of the stage is served, or none.
    pub(super) fn try_subquery_index_stage(
        &self,
        for_clause: &ForClause,
        filters: &[&Expression],
        rows: &[Context],
        scan_limit: Option<usize>,
    ) -> DbResult<Option<SubqueryIndexStage>> {
        let name = &for_clause.collection;
        // Writing queries keep reading per row, so the planner never runs a
        // subquery that could write. A pushed-down scan limit applies before
        // the FILTER, which no lookup can reproduce.
        if !self.caches.reuse_enabled()
            || filters.is_empty()
            || rows.is_empty()
            || scan_limit.is_some()
            || name.is_empty()
            || for_clause.source_expression.is_some()
            || for_clause
                .source_variable
                .as_ref()
                .is_some_and(|s| s != name)
            || for_clause.system_time.is_some()
            || for_clause.valid_time.is_some()
        {
            return Ok(None);
        }
        // A LET-bound array of that name is iterated, not the collection; a
        // row policy, a columnar layout or shards all change what the scan
        // reads.
        if rows.iter().any(|r| r.contains_key(name))
            || self.row_policy_applies(name)
            || self.tx_wrote(name)
        {
            return Ok(None);
        }
        if let Some(database) = self
            .database
            .as_deref()
            .and_then(|db| self.storage.get_database(db).ok())
        {
            if self.is_columnar(&database, name) {
                return Ok(None);
            }
        }
        let Ok(collection) = self.get_collection(name) else {
            return Ok(None);
        };
        if collection
            .get_shard_config()
            .is_some_and(|c| c.num_shards > 0)
        {
            return Ok(None);
        }

        let var = for_clause.variable.as_str();
        let meta = collection.readable_index_meta();
        let indexes = meta.as_deref().map_or(&[][..], |m| m.indexes.as_slice());
        let mut parts = Vec::new();
        for filter in filters {
            push_conjuncts(filter, &mut parts);
        }
        let mut terms: Vec<SubqueryKeyTerm<'_>> = parts
            .into_iter()
            .filter_map(|part| self.subquery_key_term(part, var))
            .filter(|t| exactly_indexed(indexes, &t.field))
            .collect();
        if terms.is_empty() {
            return Ok(None);
        }
        // `==` first: one key, where an `IN` list is a lookup per key.
        terms.sort_by_key(|t| t.in_list);

        let mut new_rows = Vec::new();
        let mut used: Option<&str> = None;
        let mut docs_read = 0;
        for ctx in rows {
            let Some((field, mut docs)) = self.serve_subquery_key_row(&collection, &terms, ctx)
            else {
                return Ok(None);
            };
            used.get_or_insert(field);
            docs.sort_by(|a, b| a.key.cmp(&b.key));
            docs.dedup_by(|a, b| a.key == b.key);
            docs_read += docs.len();
            for doc in docs {
                let mut new_ctx = ctx.clone();
                new_ctx.insert(for_clause.variable.clone(), doc.into_value());
                new_rows.push(new_ctx);
                if new_rows.len() % super::execution::BUDGET_CHECK_INTERVAL == 0 {
                    self.check_budget(new_rows.len())?;
                }
            }
        }
        new_rows.retain(|ctx| filters.iter().all(|f| self.filter_row(f, ctx)));
        // Reported as the planner reports a single-field lookup.
        let (index_name, index_type) = used
            .and_then(|field| {
                indexes
                    .iter()
                    .find(|i| i.fields.len() == 1 && i.fields[0] == field)
            })
            .map(|i| (i.name.clone(), format!("{:?}", i.index_type)))
            .unwrap_or_default();
        Ok(Some(SubqueryIndexStage {
            rows: new_rows,
            index_name,
            index_type,
            docs_read,
        }))
    }

    /// `part` as a [`SubqueryKeyTerm`], from the AST alone.
    fn subquery_key_term<'e>(
        &self,
        part: &'e Expression,
        var: &str,
    ) -> Option<SubqueryKeyTerm<'e>> {
        let Expression::BinaryOp { left, op, right } = part else {
            return None;
        };
        let (field, value, in_list) = match op {
            BinaryOperator::Equal => match plain_field_path(left, var) {
                Some(field) => (field, right.as_ref(), false),
                None => (plain_field_path(right, var)?, left.as_ref(), false),
            },
            BinaryOperator::In => (plain_field_path(left, var)?, right.as_ref(), true),
            _ => return None,
        };
        let holds_subquery = expression_any(value, &mut |e| matches!(e, Expression::Subquery(_)));
        // Evaluated once per stage row where the scan evaluates it per
        // document: it must give the same value each time.
        if !holds_subquery
            || expression_any(value, &mut super::subquery_memo::is_nondeterministic)
            || self.value_reads_var(value, var)
        {
            return None;
        }
        Some(SubqueryKeyTerm {
            field,
            in_list,
            value,
        })
    }

    /// Whether `expr` may read `var`: a reference outside any subquery, or a
    /// subquery that the memo's analysis says may read it (or cannot tell).
    pub(super) fn value_reads_var(&self, expr: &Expression, var: &str) -> bool {
        match expr {
            Expression::Variable(name) => name == var,
            Expression::Subquery(q) => self.subquery_may_read(q, var),
            other => {
                let mut reads = false;
                other.for_each_child(&mut |child| {
                    reads = reads || self.value_reads_var(child, var);
                });
                reads
            }
        }
    }

    /// The documents for one stage row from the first term that can serve
    /// it, and that term's field. A bare subquery's rows come from the memo,
    /// shared; a value that is unusable or fails to evaluate passes to the
    /// next term.
    fn serve_subquery_key_row<'t>(
        &self,
        collection: &Collection,
        terms: &'t [SubqueryKeyTerm<'_>],
        ctx: &Context,
    ) -> Option<(&'t str, Vec<crate::storage::Document>)> {
        for term in terms {
            let value = match term.value {
                Expression::Subquery(q) => self.planner_subquery_rows(q, ctx),
                other => self
                    .evaluate_expr_with_context(other, ctx)
                    .ok()
                    .map(std::sync::Arc::new),
            };
            let Some(value) = value else {
                continue;
            };
            let usable = if term.in_list {
                matches!(&*value, Value::Array(items)
                    if items.len() <= MAX_INDEXED_IN_KEYS && items.iter().all(exact_index_key))
            } else {
                exact_index_key(&value)
            };
            if !usable {
                continue;
            }
            // The one copy of a memoised list, made only for a list about to
            // be read key by key, which costs more than copying it.
            let condition = IndexableCondition {
                field: term.field.clone(),
                op: if term.in_list {
                    BinaryOperator::In
                } else {
                    BinaryOperator::Equal
                },
                value: std::sync::Arc::unwrap_or_clone(value),
            };
            if let Some(docs) = self.use_index_for_condition(collection, &condition, None) {
                return Some((term.field.as_str(), docs));
            }
        }
        None
    }
}

/// Returns true if `expr` references `var_name` anywhere (conservative: lambda
/// parameter shadowing is ignored, which only ever produces false positives — at
/// worst, we forgo the index optimization and fall back to a scan).
pub(super) fn expression_references_var(expr: &Expression, var_name: &str) -> bool {
    match expr {
        Expression::Variable(name) => name == var_name,
        Expression::BindVariable(_) | Expression::Literal(_) => false,
        Expression::FieldAccess(base, _) | Expression::OptionalFieldAccess(base, _) => {
            expression_references_var(base, var_name)
        }
        Expression::DynamicFieldAccess(base, key) => {
            expression_references_var(base, var_name) || expression_references_var(key, var_name)
        }
        Expression::ArrayAccess(base, idx) => {
            expression_references_var(base, var_name) || expression_references_var(idx, var_name)
        }
        Expression::ArraySpreadAccess(base, _) => expression_references_var(base, var_name),
        Expression::BinaryOp { left, right, .. } => {
            expression_references_var(left, var_name) || expression_references_var(right, var_name)
        }
        Expression::UnaryOp { operand, .. } => expression_references_var(operand, var_name),
        Expression::Object(fields) => fields
            .iter()
            .any(|(_, e)| expression_references_var(e, var_name)),
        Expression::Array(items) => items.iter().any(|e| expression_references_var(e, var_name)),
        Expression::Range(a, b) => {
            expression_references_var(a, var_name) || expression_references_var(b, var_name)
        }
        Expression::FunctionCall { args, .. } => {
            args.iter().any(|e| expression_references_var(e, var_name))
        }
        Expression::Subquery(_) => {
            // Conservative: assume any subquery may correlate on var_name.
            true
        }
        Expression::Ternary {
            condition,
            true_expr,
            false_expr,
        } => {
            expression_references_var(condition, var_name)
                || expression_references_var(true_expr, var_name)
                || expression_references_var(false_expr, var_name)
        }
        Expression::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expression_references_var(e, var_name))
                || when_clauses.iter().any(|(c, r)| {
                    expression_references_var(c, var_name) || expression_references_var(r, var_name)
                })
                || else_clause
                    .as_deref()
                    .is_some_and(|e| expression_references_var(e, var_name))
        }
        Expression::Pipeline { left, right } => {
            expression_references_var(left, var_name) || expression_references_var(right, var_name)
        }
        Expression::Lambda { body, .. } => expression_references_var(body, var_name),
        Expression::ArrayComparison {
            quantifier,
            left,
            right,
            ..
        } => {
            expression_references_var(left, var_name)
                || expression_references_var(right, var_name)
                || matches!(quantifier, crate::sdbql::ast::ArrayQuantifier::AtLeast(n)
                    if expression_references_var(n, var_name))
        }
        Expression::ArrayInline {
            base,
            filter,
            limit,
            projection,
            ..
        } => {
            expression_references_var(base, var_name)
                || filter
                    .as_deref()
                    .is_some_and(|e| expression_references_var(e, var_name))
                || limit.as_ref().is_some_and(|(o, c)| {
                    expression_references_var(o, var_name) || expression_references_var(c, var_name)
                })
                || projection
                    .as_deref()
                    .is_some_and(|e| expression_references_var(e, var_name))
        }
        Expression::WindowFunctionCall {
            arguments,
            over_clause,
            ..
        } => {
            arguments
                .iter()
                .any(|e| expression_references_var(e, var_name))
                || over_clause
                    .partition_by
                    .iter()
                    .any(|e| expression_references_var(e, var_name))
                || over_clause
                    .order_by
                    .iter()
                    .any(|(e, _)| expression_references_var(e, var_name))
        }
        Expression::TemplateString { parts } => parts.iter().any(|p| match p {
            TemplateStringPart::Expression(e) => expression_references_var(e, var_name),
            TemplateStringPart::Literal(_) => false,
        }),
    }
}

#[cfg(test)]
mod optimizer_helper_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn like_prefix_stops_at_wildcards_and_escapes() {
        assert_eq!(like_literal_prefix("abc%"), Some("abc".to_string()));
        assert_eq!(like_literal_prefix("ab_c%"), Some("ab".to_string()));
        assert_eq!(like_literal_prefix("ab\\%c"), Some("ab".to_string()));
        assert_eq!(like_literal_prefix("exact"), Some("exact".to_string()));
        assert_eq!(like_literal_prefix("%abc"), None);
        assert_eq!(like_literal_prefix(""), None);
    }

    #[test]
    fn prefix_successor_bounds_every_extension() {
        assert_eq!(prefix_successor("abc").as_deref(), Some("abd"));
        assert_eq!(prefix_successor("a\u{10FFFF}").as_deref(), Some("b"));
        // U+D7FF is followed by the surrogate gap; the next scalar is U+E000.
        assert_eq!(prefix_successor("\u{D7FF}").as_deref(), Some("\u{E000}"));
        assert_eq!(prefix_successor("\u{10FFFF}"), None);
        let upper = prefix_successor("User1").unwrap();
        for s in ["User1", "User1\u{10FFFF}z", "User19"] {
            assert!(s >= "User1" && s < upper.as_str(), "{s}");
        }
        assert!("User2" >= upper.as_str());
    }

    #[test]
    fn in_lists_of_too_many_keys_are_not_indexed() {
        assert!(in_list_is_indexable(&json!([1, "a"])));
        assert!(in_list_is_indexable(&json!([])));
        // Kept: only a non-sparse index serves the null (`index_lookup_in`).
        assert!(in_list_is_indexable(&json!([1, null])));
        assert!(!in_list_is_indexable(&json!({"a": 1})));
        let long: Vec<Value> = (0..=MAX_INDEXED_IN_KEYS).map(|i| json!(i)).collect();
        assert!(!in_list_is_indexable(&Value::Array(long)));
    }

    #[test]
    fn index_hint_from_options() {
        assert_eq!(IndexHint::from_options(None, true), None);
        assert_eq!(IndexHint::from_options(Some(&[][..]), false), None);
        let names = vec!["a".to_string()];
        assert_eq!(
            IndexHint::from_options(Some(names.as_slice()), true),
            Some(IndexHint {
                names: names.clone(),
                force: true
            })
        );
    }
}

#[cfg(test)]
mod planning_tests {
    use super::*;
    use crate::storage::StorageEngine;
    use serde_json::json;

    /// `plan_index_read` must say what `lookup_index_for_filter_limited`
    /// reads, for every shape: the union relies on a branch it plans as
    /// `Scan` really being unserved, or it would skip a union it could serve.
    #[test]
    fn plan_matches_the_lookup() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
        engine.create_database("p".to_string()).unwrap();
        let db = engine.get_database("p").unwrap();
        db.create_collection("c".to_string(), None).unwrap();
        let c = db.get_collection("c").unwrap();
        for i in 0..60i64 {
            let mut doc = json!({"a": i % 5, "b": i % 7, "s": format!("s{}", i % 4), "o": i % 3});
            if i % 6 != 0 {
                doc["n"] = json!(i % 4);
            }
            c.insert(doc).unwrap();
        }
        c.create_index("ia".into(), vec!["a".into()], IndexType::Hash, false)
            .unwrap();
        c.create_index("is".into(), vec!["s".into()], IndexType::Persistent, false)
            .unwrap();
        c.create_index(
            "ibo".into(),
            vec!["b".into(), "o".into()],
            IndexType::Persistent,
            false,
        )
        .unwrap();
        c.create_index("in".into(), vec!["n".into()], IndexType::Persistent, false)
            .unwrap();
        let exec = QueryExecutor::with_database(&engine, "p".to_string());

        for filter in [
            "d.a == 1",
            "d.a IN [1, 2]",
            "d.a IN [1, null]",
            "d.a == null",
            "d.s LIKE \"s1%\"",
            "d.s LIKE \"%1\"",
            "d.b == 2",
            "d.b == 2 AND d.o != 1",
            "d.b IN [1, 2] AND d.o <= 1",
            "d.n <= 2",
            "d.n <= 2 AND d.n >= 1",
            "1 < d.n AND d.n <= 3 AND d.a == 4",
            "d.n > 3 AND d.n < 1",
            "d.s >= \"s1\" AND d.s < \"s3\"",
            "d.n > 1",
            "d.o == 1",
            "d._key == \"x\"",
            "d._key > \"x\"",
            "d.a == 1 OR d.b == 3",
            "d.a == 1 OR d.o == 2",
            "d.o == 1 AND (d.a == 1 OR d.s == \"s2\")",
            "(d.a == 1 OR d.o == 2) AND (d.b == 1 OR d.s == \"s1\")",
            "d.a > 2",
        ] {
            let q = crate::sdbql::parse(&format!("FOR d IN c FILTER {filter} RETURN d")).unwrap();
            let Some(BodyClause::Filter(f)) = q.body_clauses.get(1) else {
                panic!("no filter in {filter}");
            };
            let ctx = Context::default();
            let read = exec.lookup_index_for_filter_limited(&c, &f.expression, "d", &ctx, None);
            let plan = exec.plan_index_read(&c, &f.expression, "d", &ctx, false);
            match (&plan, &read) {
                (PlannedRead::Index(name), Some((_, used, _))) => {
                    assert_eq!(name, used, "{filter}")
                }
                (PlannedRead::Scan, None) => {}
                other => panic!("{filter}: plan and read disagree: {other:?}"),
            }
        }
    }
}
