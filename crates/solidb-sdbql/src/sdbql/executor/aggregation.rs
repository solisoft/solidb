//! Aggregation functions for SDBQL executor.
//!
//! This module contains aggregation logic:
//! - AggregateAccumulator: streaming COUNT/SUM/AVG/MIN/MAX/... for COLLECT groups
//! - try_columnar_aggregation: Optimized columnar aggregation path

use std::borrow::Cow;
use std::collections::HashMap;

use serde_json::Value;

use super::builtins::approx::{Hll, QuantileSketch};
use super::builtins::array::as_int;
use super::builtins::math::{median_of, percentile_of, Moments};
use super::builtins::stats::{float_or_null, Bivariate, Comoments, Shape};
use super::builtins::vector::Centroid;
use super::datum::Datum;
use super::distribution::{Distribution, Spread};
use super::exact_sum::ExactSum;
use super::helpers::{hash_f64, hash_str};
use super::membership::Positions;
use super::types::Context;
use super::{compare_values, hash_value, QueryExecutor};
use crate::error::{DbError, DbResult};
use crate::sdbql::ast::*;
use crate::storage::AggregateOp;

impl<'a> QueryExecutor<'a> {
    pub(super) fn try_columnar_aggregation(
        &self,
        query: &Query,
        _initial_bindings: &Context,
    ) -> DbResult<Option<Vec<Value>>> {
        // Must have a database context
        let db_name = match &self.database {
            Some(name) => name,
            None => return Ok(None),
        };

        // Get database to check if collection is columnar
        let database = match self.storage.get_database(db_name) {
            Ok(db) => db,
            Err(_) => return Ok(None),
        };

        // Check pattern: FOR clause on collection, COLLECT with AGGREGATE, RETURN
        if query.body_clauses.len() != 2 {
            return Ok(None);
        }

        // First clause must be FOR on a collection
        // The parser writes `FOR c IN cols` with `source_variable` set to
        // `cols` too (a bare name may be a variable): it is the collection
        // unless a variable of that name is bound. Requiring no
        // `source_variable` at all left this path unreachable from any query
        // (card #1188): every columnar COLLECT AGGREGATE read the rows.
        let for_clause = match &query.body_clauses[0] {
            BodyClause::For(fc)
                if fc.source_expression.is_none()
                    && fc
                        .source_variable
                        .as_ref()
                        .is_none_or(|v| v == &fc.collection)
                    && !_initial_bindings.contains_key(&fc.collection) =>
            {
                fc
            }
            _ => return Ok(None),
        };

        // Second clause must be COLLECT with AGGREGATE. Checked before the
        // columnar lookup, which is a storage read, so the common shapes
        // never pay for it.
        let collect_clause = match &query.body_clauses[1] {
            BodyClause::Collect(cc) if !cc.aggregates.is_empty() => cc,
            _ => return Ok(None),
        };

        // Check if collection is columnar
        let collection_name = &for_clause.collection;
        if !self.is_columnar(&database, collection_name) {
            return Ok(None);
        }

        // Must have a return clause
        if query.return_clause.is_none() {
            return Ok(None);
        }

        // Only the ungrouped, plain-AGGREGATE shape is answered from the
        // column store. INTO and WITH COUNT INTO need the rows themselves,
        // and grouping went through storage's string group keys (numbers
        // came back as floats, strings that looked like numbers came back as
        // numbers); the row path reads columnar collections too and gets
        // those right.
        if !collect_clause.group_vars.is_empty()
            || collect_clause.grouping != Grouping::None
            || collect_clause.into_var.is_some()
            || collect_clause.count_var.is_some()
            || for_clause.system_time.is_some()
            || for_clause.valid_time.is_some()
            // Under a row policy the rows are read, for the policy to see.
            || self.row_policy_applies(collection_name)
        {
            return Ok(None);
        }

        // A transaction that tracks its reads compares the collection's
        // write generation at commit.
        self.note_columnar_read(&database, collection_name)?;

        // Load columnar collection
        let columnar = match self.open_columnar(collection_name, db_name, &database) {
            Ok(c) => c,
            Err(_) => return Ok(None),
        };
        let meta = match columnar.metadata() {
            Ok(m) => m,
            Err(_) => return Ok(None),
        };

        let mut result_obj: serde_json::Map<String, Value> = serde_json::Map::new();

        for agg in &collect_clause.aggregates {
            // Unknown names fall through to the row path, which reports them.
            let Some(kind) = AggKind::resolve(&agg.function, agg.argument.is_some()) else {
                return Ok(None);
            };

            let field = match &agg.argument {
                Some(Expression::FieldAccess(base, field)) => match base.as_ref() {
                    Expression::Variable(var) if var == &for_clause.variable => Some(field),
                    _ => return Ok(None),
                },
                None => None,
                // A bare variable is the whole document, not a column.
                Some(_) => return Ok(None),
            };
            let column = field.and_then(|f| meta.columns.iter().find(|c| &c.name == f));

            // Each storage operation is used only where its result is the
            // one the row path would produce for the same data.
            use crate::storage::columnar::ColumnType;
            let op = match (kind, field, column) {
                (AggKind::CountRows, _, _) => {
                    result_obj.insert(agg.variable.clone(), Value::Number(meta.row_count.into()));
                    continue;
                }
                // Storage counts stored cells; with no nulls that is the
                // non-null count.
                (AggKind::CountNonNull, Some(_), Some(c)) if !c.nullable => AggregateOp::Count,
                // Storage sums exactly, an integer total staying one, as the
                // row path does (card #1229).
                (AggKind::Sum, Some(_), _) => AggregateOp::Sum,
                (AggKind::Avg, Some(_), _) => AggregateOp::Avg,
                // Storage compares as f64 and returns a float: identical only
                // for a float column.
                (AggKind::Min, Some(_), Some(c)) if c.data_type == ColumnType::Float64 => {
                    AggregateOp::Min
                }
                (AggKind::Max, Some(_), Some(c)) if c.data_type == ColumnType::Float64 => {
                    AggregateOp::Max
                }
                (AggKind::CountDistinct, Some(_), Some(c))
                    if !c.nullable && c.data_type != ColumnType::Json =>
                {
                    AggregateOp::CountDistinct
                }
                _ => return Ok(None),
            };
            let field = field.expect("every columnar op above has a field");
            match columnar.aggregate(field, op) {
                Ok(value) => {
                    result_obj.insert(agg.variable.clone(), value);
                }
                Err(_) => return Ok(None),
            }
        }

        // Run the single aggregate row through the query's RETURN clause.
        let return_expr = &query
            .return_clause
            .as_ref()
            .expect("checked above")
            .expression;

        let mut ctx: Context = _initial_bindings.clone();
        for (k, v) in result_obj {
            ctx.insert(k, v);
        }
        Ok(Some(vec![
            self.evaluate_expr_with_context(return_expr, &ctx)?
        ]))
    }
}

/// An `AGGREGATE` function, resolved from its name.
///
/// This is the one table of aggregate names. The row path (`COLLECT`) and
/// the columnar fast path both resolve through it, so a name cannot mean one
/// thing on one storage layout and another thing on the other — which is how
/// `LENGTH` used to be a distinct count on rows and a row count on columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AggKind {
    /// `COUNT()`, `LENGTH(...)` — every row.
    CountRows,
    /// `COUNT(expr)` — rows whose value is not null.
    CountNonNull,
    Sum,
    Avg,
    Min,
    Max,
    /// `COUNT_DISTINCT(expr)` — number of distinct values (null included).
    CountDistinct,
    /// `UNIQUE(expr)` — the distinct values, in first-seen order.
    Unique,
    /// `SORTED_UNIQUE(expr)` — the distinct values, sorted.
    SortedUnique,
    /// `COLLECT_LIST(expr)` / `PUSH(expr)` — every value.
    List,
    Variance {
        sample: bool,
    },
    Stddev {
        sample: bool,
    },
    Median,
    /// `MAD`, `SKEWNESS`, `KURTOSIS`: a statistic of all the group's
    /// numbers, kept as `MEDIAN` keeps them.
    Shape(Shape),
    /// `PERCENTILE(expr, p[, method])` — the function of that name over
    /// the group's numbers.
    Percentile,
    /// `APPROX_COUNT_DISTINCT(expr)` — the estimate the function of that
    /// name gives for the group's values, null among them.
    ApproxDistinct,
    BitAnd,
    BitOr,
    BitXor,
    /// `ARG_MIN(value, by)` / `MIN_BY`: `value` of the row with the
    /// smallest `by` (null `by` skipped, the earliest row of a tie).
    ArgMin,
    /// `ARG_MAX(value, by)` / `MAX_BY`: as [`Self::ArgMin`], the largest.
    ArgMax,
    /// `COUNT_IF(cond)`: rows whose `cond` is truthy.
    CountIf,
    /// `SUM_IF(expr, cond)` and its kin: the aggregate over the rows whose
    /// `cond` is truthy, the others not seen at all.
    SumIf,
    LastNonNull,
    ArgMinIf,
    ArgMaxIf,
    WeightedAvgIf,
    ObjectAggIf,
    ListIf,

    AvgIf,
    MinIf,
    MaxIf,
    CountDistinctIf,
    ApproxDistinctIf,
    PercentileIf,
    PercentilesIf,
    ApproxPercentilesIf,
    /// `ANY_VALUE(expr)`: the first value that is not null.
    AnyValue,
    /// `FIRST(expr)` / `LAST(expr)`: the value of the group's first or last
    /// row, null included.
    First,
    Last,
    /// `BOOL_AND(expr)` / `BOOL_OR(expr)`: truthiness of the values that
    /// are not null; null for a group without one.
    BoolAnd,
    BoolOr,
    /// `STRING_AGG(expr[, separator[, distinct]])`: the values that are not
    /// null, as text, in the order of the rows.
    StringAgg,
    /// `DEC_SUM(expr)`: the exact sum of decimals given as text (card
    /// #1139); a value that is not one fails the query.
    DecSum,
    /// `DEC_SUM_IF(expr, cond)`: `DEC_SUM` over the rows whose `cond` is
    /// truthy.
    DecSumIf,
    /// `DEC_MIN(expr)` / `DEC_MAX(expr)`: the value (as given) whose decimal
    /// is the smallest or largest — `"9.00"` is less than `"100.00"`, which
    /// MIN on the text does not see.
    DecMin,
    DecMax,
    /// `DEC_AVG(expr[, scale[, mode]])`: the exact average of decimals.
    DecAvg,
    /// `PERCENTILES(expr, [r1, r2, …][, method])`: several percentiles of
    /// the group's numbers, from one sort.
    Percentiles,
    /// `OBJECT_AGG(key, value)`: `{ [key]: value }` over the group's rows;
    /// a null key is skipped, a repeated key keeps the latest row's value.
    ObjectAgg,
    /// One exact sum per distinct key with a numeric contribution.
    SumByKey,
    /// `APPROX_PERCENTILE(x, p)` / `APPROX_PERCENTILES(x, [p, …])` (card
    /// #1142): from a bounded sketch, within 1 %, in O(1) memory per group.
    ApproxPercentile {
        many: bool,
    },
    /// `CORR(y, x)`, `COVAR_POP`, `COVAR_SAMP`, `REGR_SLOPE`,
    /// `REGR_INTERCEPT`, `REGR_R2`: a statistic of the rows where both are
    /// numbers, `y` the dependent one as in SQL.
    Bivariate(Bivariate),
    /// `VECTOR_AVG(expr)`: the mean of the group's vectors, dimension by
    /// dimension; a value that is not a vector, or vectors of several
    /// dimensions, fail the query.
    VectorAvg,
}

impl AggKind {
    pub(super) fn resolve(function: &str, has_argument: bool) -> Option<Self> {
        Some(match function.to_ascii_uppercase().as_str() {
            "COUNT" if !has_argument => Self::CountRows,
            "COUNT" => Self::CountNonNull,
            // AQL: LENGTH counts rows, like COUNT().
            "LENGTH" => Self::CountRows,
            "SUM" => Self::Sum,
            "AVG" | "AVERAGE" => Self::Avg,
            "MIN" | "MINIMUM" => Self::Min,
            "MAX" | "MAXIMUM" => Self::Max,
            "COUNT_DISTINCT" | "COUNT_UNIQUE" => Self::CountDistinct,
            "UNIQUE" => Self::Unique,
            "SORTED_UNIQUE" => Self::SortedUnique,
            "COLLECT_LIST" | "COLLECT" | "PUSH" | "ARRAY_AGG" => Self::List,
            "VARIANCE" | "VARIANCE_POPULATION" | "VAR_POP" => Self::Variance { sample: false },
            "VARIANCE_SAMPLE" | "VAR_SAMP" => Self::Variance { sample: true },
            "STDDEV" | "STDDEV_POPULATION" | "STDDEV_POP" => Self::Stddev { sample: false },
            "STDDEV_SAMPLE" | "STDDEV_SAMP" => Self::Stddev { sample: true },
            "MEDIAN" => Self::Median,
            "PERCENTILE" | "QUANTILE" => Self::Percentile,
            "APPROX_COUNT_DISTINCT" => Self::ApproxDistinct,
            "BIT_AND" => Self::BitAnd,
            "BIT_OR" => Self::BitOr,
            "BIT_XOR" => Self::BitXor,
            // (Without its argument, the mean of nothing: null, as `AVG()`.)
            "VECTOR_AVG" => Self::VectorAvg,
            // The functions below need an argument; without one they are
            // unknown, which the parser reports first.
            _ if !has_argument => return None,
            "ARG_MIN" | "MIN_BY" => Self::ArgMin,
            "ARG_MAX" | "MAX_BY" => Self::ArgMax,
            "COUNT_IF" => Self::CountIf,
            "SUM_IF" => Self::SumIf,
            "AVG_IF" | "AVERAGE_IF" => Self::AvgIf,
            "MIN_IF" => Self::MinIf,
            "MAX_IF" => Self::MaxIf,
            "COUNT_DISTINCT_IF" => Self::CountDistinctIf,
            "APPROX_COUNT_DISTINCT_IF" => Self::ApproxDistinctIf,
            "PERCENTILE_IF" => Self::PercentileIf,
            "PERCENTILES_IF" => Self::PercentilesIf,
            "APPROX_PERCENTILES_IF" => Self::ApproxPercentilesIf,
            "ANY_VALUE" | "FIRST_NON_NULL" => Self::AnyValue,
            "LAST_NON_NULL" => Self::LastNonNull,
            "SUM_PRODUCT" => Self::Bivariate(Bivariate::SumProduct),
            "GEOMETRIC_MEAN" => Self::Shape(Shape::GeometricMean),
            "HARMONIC_MEAN" => Self::Shape(Shape::HarmonicMean),
            "ARG_MIN_IF" => Self::ArgMinIf,
            "ARG_MAX_IF" => Self::ArgMaxIf,
            "WEIGHTED_AVG_IF" => Self::WeightedAvgIf,
            "OBJECT_AGG_IF" => Self::ObjectAggIf,
            "ARRAY_AGG_IF" => Self::ListIf,

            "FIRST" => Self::First,
            "LAST" => Self::Last,
            "BOOL_AND" | "EVERY" => Self::BoolAnd,
            "BOOL_OR" => Self::BoolOr,
            "STRING_AGG" | "GROUP_CONCAT" => Self::StringAgg,
            "DEC_SUM" => Self::DecSum,
            "DEC_SUM_IF" => Self::DecSumIf,
            "DEC_MIN" => Self::DecMin,
            "DEC_MAX" => Self::DecMax,
            "DEC_AVG" => Self::DecAvg,
            "PERCENTILES" => Self::Percentiles,
            "OBJECT_AGG" => Self::ObjectAgg,
            "SUM_BY_KEY" | "TOP_SUM_BY" => Self::SumByKey,
            "APPROX_PERCENTILE" => Self::ApproxPercentile { many: false },
            "APPROX_PERCENTILES" => Self::ApproxPercentile { many: true },
            "CORR" => Self::Bivariate(Bivariate::Corr),
            "COVAR_POP" => Self::Bivariate(Bivariate::CovarPop),
            "COVAR_SAMP" => Self::Bivariate(Bivariate::CovarSamp),
            "REGR_SLOPE" => Self::Bivariate(Bivariate::Slope),
            "REGR_INTERCEPT" => Self::Bivariate(Bivariate::Intercept),
            "REGR_R2" => Self::Bivariate(Bivariate::R2),
            "WEIGHTED_AVG" => Self::Bivariate(Bivariate::WeightedAvg),
            "MAD" => Self::Shape(Shape::Mad),
            "SKEWNESS" => Self::Shape(Shape::Skewness),
            "KURTOSIS" => Self::Shape(Shape::Kurtosis),
            _ => return None,
        })
    }

    /// Whether the result depends on which row came first, beyond the
    /// choice between equal extremes that MIN and MAX make: a path that
    /// folds rows in another order than the scan's (the column blocks,
    /// by series then time) must leave these to the ordinary one.
    pub fn follows_row_order(self) -> bool {
        matches!(
            self,
            Self::ArgMin
                | Self::ArgMax
                | Self::AnyValue
                | Self::LastNonNull
                | Self::ArgMinIf
                | Self::ArgMaxIf
                | Self::ListIf
                | Self::ObjectAggIf
                | Self::First
                | Self::Last
                | Self::StringAgg
                | Self::ObjectAgg
                | Self::SumByKey
        )
    }
}

/// Which row [`AggregateAccumulator::Pick`] keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Pick {
    /// The earliest row's value, null included.
    First,
    /// The latest row's value, null included.
    Last,
    /// The earliest value that is not null.
    Any,
    LastNonNull,
}

/// The two values of a pair argument (see [`AggKind::takes_a_pair`]).
fn pair_of(value: Datum<'_>) -> Option<(Value, Value)> {
    match value.into_value() {
        Value::Array(mut items) if items.len() == 2 => {
            let second = items.pop()?;
            let first = items.pop()?;
            Some((first, second))
        }
        _ => None,
    }
}

/// Independent, ordered groups in a single COLLECT. Only fixed-size
/// accumulators are admitted. Each new group consumes one retained row.
#[derive(Default)]
pub(super) struct GroupMetrics {
    pub(super) needs_serial: bool,
    index: Positions,
    keys: Vec<Value>,
    metrics: Vec<(String, AggregateAccumulator)>,
    rows: Vec<Vec<AggregateAccumulator>>,
}
impl GroupMetrics {
    pub(super) fn slot(&mut self, key: Datum<'_>) -> (&mut Vec<AggregateAccumulator>, bool) {
        self.needs_serial |= key.ambiguous_key();
        let i = self.index.distinct_position(&self.keys, &key);
        let new = i == self.keys.len();
        if new {
            self.keys.push(key.into_value());
            self.rows
                .push(self.metrics.iter().map(|(_, a)| a.duplicate()).collect());
        }
        (&mut self.rows[i], new)
    }
    fn duplicate(&self) -> Self {
        Self {
            needs_serial: self.needs_serial,
            index: self.index.clone(),
            keys: self.keys.clone(),
            metrics: self
                .metrics
                .iter()
                .map(|(k, a)| (k.clone(), a.duplicate()))
                .collect(),
            rows: self
                .rows
                .iter()
                .map(|row| row.iter().map(AggregateAccumulator::duplicate).collect())
                .collect(),
        }
    }
    fn finish(self) -> Value {
        Value::Array(
            self.keys
                .into_iter()
                .zip(self.rows)
                .map(|(key, row)| {
                    let mut obj = serde_json::Map::new();
                    obj.insert("key".into(), key);
                    for ((name, _), acc) in self.metrics.iter().zip(row) {
                        obj.insert(name.clone(), acc.finish(&[]));
                    }
                    Value::Object(obj)
                })
                .collect(),
        )
    }
}

/// Retain a key only on its first numeric contribution. Keep input order
/// (including the first representation of equal keys) like UNIQUE. Partial
/// sums over arbitrary partitions cannot preserve that choice in general.
#[derive(Default, Clone)]
pub(super) struct KeyedSums {
    index: Positions,
    keys: Vec<Value>,
    sums: Vec<ExactSum>,
    /// A large float may equal two distinct integers. Remember even a
    /// contribution whose key matched an earlier representative. Composite
    /// keys may contain such a float at any depth.
    pub(super) needs_serial: bool,
}

impl KeyedSums {
    fn slot(&mut self, key: Datum<'_>) -> (&mut ExactSum, bool) {
        let i = self.index.distinct_position(&self.keys, &key);
        let new = i == self.keys.len();
        if new {
            self.keys.push(key.into_value());
            self.sums.push(ExactSum::default());
        }
        (&mut self.sums[i], new)
    }

    pub(super) fn add(&mut self, key: Datum<'_>, n: &serde_json::Number) -> bool {
        self.needs_serial |= key.ambiguous_key();
        let (sum, new) = self.slot(key);
        sum.add_number(n);
        new
    }

    fn finish(self, options: &[Value]) -> Value {
        let pairs = self.keys.into_iter().zip(self.sums).map(|(key, sum)| {
            let amount = sum.integer().unwrap_or_else(|| float_value(sum.value()));
            (key, amount)
        });
        fn entry((key, amount): (Value, Value)) -> Value {
            Value::Object(
                [("key".into(), key), ("amount".into(), amount)]
                    .into_iter()
                    .collect(),
            )
        }
        let Some(k) = options.first().and_then(Value::as_u64) else {
            return Value::Array(pairs.map(entry).collect());
        };
        // Rank final sums only. A later credit can change the leader.
        let mut totals: Vec<_> = pairs.enumerate().collect();
        let k = usize::try_from(k).unwrap_or(usize::MAX);
        let cmp = |a: &(usize, (Value, Value)), b: &(usize, (Value, Value))| {
            compare_values(&b.1 .1, &a.1 .1).then(a.0.cmp(&b.0))
        };
        if k < totals.len() {
            totals.select_nth_unstable_by(k, cmp);
            totals.truncate(k);
        }
        totals.sort_unstable_by(cmp);
        Value::Array(totals.into_iter().map(|(_, pair)| entry(pair)).collect())
    }
}

/// Keep the first occurrence of each distinct value. Probe a stored
/// string in place, allocating it only if the group needs to retain it.
#[derive(Default)]
pub(super) struct DistinctValues {
    index: Positions,
    items: Vec<Value>,
    /// Distinct values counted and not held ([`Slice::Counted`]): none of
    /// them is among `items`, or will be.
    counted: usize,
}

impl DistinctValues {
    /// Returns whether `v` was new (and is now held). Copied only then.
    fn insert(&mut self, v: Datum<'_>) -> bool {
        if self.index.insert_distinct(&self.items, &v) {
            self.items.push(v.into_value());
            true
        } else {
            false
        }
    }

    pub(super) fn insert_owned(&mut self, value: Value) -> bool {
        self.insert(Datum::Val(Cow::Owned(value)))
    }

    /// Transfer the retained values and report how many were duplicates.
    fn merge(&mut self, other: Self) -> usize {
        self.counted += other.counted;
        let mut released = 0;
        for value in other.items {
            if !self.insert_owned(value) {
                released += 1;
            }
        }
        released
    }

    fn duplicate(&self) -> Self {
        Self {
            index: self.index.clone(),
            items: self.items.clone(),
            counted: self.counted,
        }
    }
}

/// The values of one column for rows that go to one group together.
pub(super) enum Slice<'a> {
    Int(&'a [i64]),
    Float(&'a [f64]),
    /// Values that are not numbers, none of them null: only counted.
    Other,
    /// Numbers known by their exact sum (the state a `SUM` of them would
    /// hold) and their extremes.
    Total {
        sum: &'a ExactSum,
        min: Option<serde_json::Number>,
        max: Option<serde_json::Number>,
    },
    /// Integers and floats, each as a float, with whether it is an integer.
    Mixed(&'a [f64], &'a [bool]),
    /// As `Total`, for `rows` of the rows pushed: the others hold null.
    TotalOf {
        rows: usize,
        sum: &'a ExactSum,
        min: Option<serde_json::Number>,
        max: Option<serde_json::Number>,
    },
    /// As `Other`, for that many of the rows pushed: the others hold null.
    OtherOf(usize),
    /// The distinct values of the rows pushed, null among them if a row
    /// holds it: what `COUNT_DISTINCT` keeps.
    Each(&'a [Value]),
    /// The bits of the integers among the rows pushed, combined as the
    /// aggregate combines them (`None`: no integer), and whether a row
    /// holds a number that is not one: what `BIT_AND` and its kin keep.
    Bits {
        acc: Option<i64>,
        invalid: bool,
    },
    /// How many distinct values the rows pushed hold, null among them if
    /// a row holds it, for a group that is pushed whole and once: nothing
    /// else of it is folded, before or after.
    Counted(usize),
    /// The estimate of the distinct values of the rows pushed, null among
    /// them if a row holds it: what `APPROX_COUNT_DISTINCT` keeps.
    Sketch(&'a Hll),
    /// `rows` numbers (the other rows pushed hold null) known by their
    /// exact sum and the exact sum of their squares: what the variance
    /// family keeps.
    Moments {
        rows: usize,
        sum: &'a ExactSum,
        squares: &'a ExactSum,
    },
}

/// `x` as the number a document holds: an integer when `int`.
fn number_of(x: f64, int: bool) -> Option<serde_json::Number> {
    if int {
        Some(serde_json::Number::from(x as i64))
    } else {
        serde_json::Number::from_f64(x)
    }
}

fn histogram_edges(value: &Value) -> DbResult<Vec<f64>> {
    let boundaries = value
        .as_array()
        .filter(|a| (2..=1025).contains(&a.len()))
        .and_then(|a| a.iter().map(Value::as_f64).collect::<Option<Vec<_>>>());
    boundaries
        .filter(|a| a.windows(2).all(|p| p[0] < p[1]))
        .ok_or_else(|| {
            DbError::ExecutionError(
                "HISTOGRAM expects 2 to 1025 strictly increasing numeric edges".into(),
            )
        })
}

/// Running state of one `AGGREGATE` function inside one `COLLECT` group.
///
/// `COLLECT` used to keep every row of every group alive until the end of the
/// clause and then compute each aggregate over that list, so `COLLECT
/// AGGREGATE total = SUM(doc.amount)` over 5M rows held 5M cloned contexts —
/// the intermediate row ceiling counted them once, memory paid for them twice.
/// Folding each row in as it arrives keeps the clause at O(groups) for every
/// function except those whose output is (or needs) the values themselves:
/// `COLLECT_LIST`, `UNIQUE`, `SORTED_UNIQUE`, `COUNT_DISTINCT`, `MEDIAN`.
///
/// `SUM` and `AVG` add exactly ([`ExactSum`]) and round once, so their result
/// does not depend on the order the rows arrive in — which is what lets a
/// scan read on several threads ([`Self::merge`]) give the answer of one.
pub(super) enum AggregateAccumulator {
    // Explicit boundaries permit one pass with no retained observations.
    Histogram {
        edges: Vec<f64>,
        counts: Vec<u64>,
    },
    CountRows(i64),
    CountNonNull(i64),
    Sum(ExactSum),
    ByGroup(Box<GroupMetrics>),
    ByKey(Box<KeyedSums>),
    Distribution(Box<Distribution>),
    Avg {
        sum: ExactSum,
        count: i64,
    },
    /// The extreme so far, and the ordinal of the row it came from: of equal
    /// extremes the earliest row's is kept, which a merge of partial results
    /// read out of order can still tell.
    Min(Option<(Value, u64)>),
    Max(Option<(Value, u64)>),
    CountDistinct(DistinctValues),
    Unique {
        values: DistinctValues,
        sorted: bool,
    },
    List(Vec<Value>),
    Stats {
        acc: Moments,
        sample: bool,
        sqrt: bool,
    },
    Median(Vec<f64>),
    Shape(Shape, Vec<f64>),
    Percentile(Vec<f64>),
    ApproxDistinct(Hll),
    /// Null values are skipped; any other non-integer makes the result null.
    Bits {
        kind: AggKind,
        acc: Option<i64>,
        invalid: bool,
    },
    /// `ARG_MIN` / `ARG_MAX`: the extreme `by` so far, the value of its row
    /// and the row's ordinal (of equal `by`, the earliest row's).
    ArgBest {
        best: Option<(Value, Value, u64)>,
        max: bool,
    },
    /// A conditional aggregate: `inner` folds the rows whose condition is
    /// truthy. `COUNT_IF(cond)` (`count_only`) takes the condition as its
    /// argument; the others a pair, the value and the condition.
    If {
        inner: Box<AggregateAccumulator>,
        count_only: bool,
    },
    /// `FIRST`, `LAST`, `ANY_VALUE`: a value and its row's ordinal.
    Pick {
        kept: Option<(Value, u64)>,
        pick: Pick,
    },
    /// `BOOL_AND` (`all`) / `BOOL_OR`.
    Bool {
        acc: Option<bool>,
        all: bool,
    },
    /// `STRING_AGG`: each value as text with its row's ordinal, put in row
    /// order when the aggregate finishes (so partial results merge).
    Strings(Vec<(u64, String)>),
    /// `ARRAY_AGG` / `COLLECT_LIST` / `STRING_AGG` with `ORDER BY … [LIMIT
    /// n]` (card #1136): each row's sort keys, ordinal and value, cut back
    /// to the first `n` in that order whenever it holds twice as many (so a
    /// group keeps O(n), not its rows). Equal keys keep the rows' order.
    Ordered {
        items: Vec<(Vec<Value>, u64, Value)>,
        desc: Vec<bool>,
        limit: Option<usize>,
        strings: bool,
    },
    /// `DEC_SUM`: the sum so far, and why a value could not be added (the
    /// first such value), which fails the query when it finishes.
    DecSum {
        sum: rust_decimal::Decimal,
        bad: Option<String>,
    },
    /// `DEC_MIN` / `DEC_MAX`: the extreme decimal so far, the value it was
    /// read from and its row's ordinal (of equal decimals, the earliest
    /// row's); why a value could not be read, as `DecSum`.
    DecBest {
        best: Option<(rust_decimal::Decimal, Value, u64)>,
        max: bool,
        bad: Option<String>,
    },
    /// `DEC_AVG`: the exact sum, how many values, the most digits after
    /// the point any of them had (the average keeps at least as many).
    DecAvg {
        sum: rust_decimal::Decimal,
        count: i64,
        digits: u32,
        bad: Option<String>,
    },
    /// `PERCENTILES`: the numbers, as `Percentile`.
    Percentiles(Vec<f64>),
    /// `OBJECT_AGG`: per key, the ordinal of its first row (the key's
    /// place), and the latest row's ordinal and value.
    Object(HashMap<String, (u64, u64, Value)>),
    /// `APPROX_PERCENTILE` / `APPROX_PERCENTILES`: the group's sketch.
    Quantiles {
        sketch: QuantileSketch,
        many: bool,
    },
    /// `CORR` and its kin: exact sums of the pairs, their squares and
    /// their products, so the result does not depend on the rows' order.
    Pairs {
        acc: Comoments,
        what: Bivariate,
    },
    /// `VECTOR_AVG`: exact sums per dimension.
    Vectors(Centroid),
}

/// What a shard sends of an accumulator whose state merges exactly
/// (card #899): the others are not sent, and their query reads the rows.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub enum AccState {
    CountRows(i64),
    CountNonNull(i64),
    Sum(ExactSum),
    Avg {
        sum: ExactSum,
        count: i64,
    },
    Min(Option<(Value, u64)>),
    Max(Option<(Value, u64)>),
    // Appended: bincode and serde tell variants by position.
    ArgBest {
        best: Option<(Value, Value, u64)>,
        max: bool,
    },
    If {
        inner: Box<AccState>,
        count_only: bool,
    },
    Pick {
        kept: Option<(Value, u64)>,
        pick: Pick,
    },
    Bool {
        acc: Option<bool>,
        all: bool,
    },
    // The sum as its text: exact, and the same on every node.
    DecSum {
        sum: String,
        bad: Option<String>,
    },
    // Appended (decimals as text, as DecSum).
    DecBest {
        best: Option<(String, Value, u64)>,
        max: bool,
        bad: Option<String>,
    },
    DecAvg {
        sum: String,
        count: i64,
        digits: u32,
        bad: Option<String>,
    },
    // Appended (card #1142).
    Quantiles {
        sketch: QuantileSketch,
        many: bool,
    },
}

impl AggregateAccumulator {
    /// Whether an aggregate of `kind` can be computed on each shard and
    /// merged ([`AccState`]).
    pub(super) fn sent_by_shards(kind: AggKind) -> bool {
        matches!(
            kind,
            AggKind::CountRows
                | AggKind::CountNonNull
                | AggKind::Sum
                | AggKind::Avg
                | AggKind::Min
                | AggKind::Max
                | AggKind::ArgMin
                | AggKind::ArgMax
                | AggKind::CountIf
                | AggKind::SumIf
                | AggKind::AvgIf
                | AggKind::MinIf
                | AggKind::MaxIf
                | AggKind::AnyValue
                | AggKind::First
                | AggKind::Last
                | AggKind::BoolAnd
                | AggKind::BoolOr
                | AggKind::DecSum
                | AggKind::DecSumIf
                | AggKind::DecMin
                | AggKind::DecMax
                | AggKind::DecAvg
                | AggKind::ApproxPercentile { .. }
        )
    }

    /// The state a shard sends; `None` for a kind that is not sent.
    pub(super) fn to_state(&self) -> Option<AccState> {
        Some(match self {
            Self::CountRows(n) => AccState::CountRows(*n),
            Self::CountNonNull(n) => AccState::CountNonNull(*n),
            Self::Sum(sum) => AccState::Sum(sum.clone()),
            Self::Avg { sum, count } => AccState::Avg {
                sum: sum.clone(),
                count: *count,
            },
            Self::Min(best) => AccState::Min(best.clone()),
            Self::Max(best) => AccState::Max(best.clone()),
            Self::ArgBest { best, max } => AccState::ArgBest {
                best: best.clone(),
                max: *max,
            },
            Self::If { inner, count_only } => AccState::If {
                inner: Box::new(inner.to_state()?),
                count_only: *count_only,
            },
            Self::Pick { kept, pick } => AccState::Pick {
                kept: kept.clone(),
                pick: *pick,
            },
            Self::Bool { acc, all } => AccState::Bool {
                acc: *acc,
                all: *all,
            },
            Self::DecSum { sum, bad } => AccState::DecSum {
                sum: sum.to_string(),
                bad: bad.clone(),
            },
            Self::DecBest { best, max, bad } => AccState::DecBest {
                best: best
                    .as_ref()
                    .map(|(d, v, at)| (d.to_string(), v.clone(), *at)),
                max: *max,
                bad: bad.clone(),
            },
            Self::DecAvg {
                sum,
                count,
                digits,
                bad,
            } => AccState::DecAvg {
                sum: sum.to_string(),
                count: *count,
                digits: *digits,
                bad: bad.clone(),
            },
            Self::Quantiles { sketch, many } => AccState::Quantiles {
                sketch: sketch.clone(),
                many: *many,
            },
            _ => return None,
        })
    }

    /// The accumulator a shard's state stands for.
    pub(super) fn from_state(state: AccState) -> Self {
        match state {
            AccState::CountRows(n) => Self::CountRows(n),
            AccState::CountNonNull(n) => Self::CountNonNull(n),
            AccState::Sum(sum) => Self::Sum(sum),
            AccState::Avg { sum, count } => Self::Avg { sum, count },
            AccState::Min(best) => Self::Min(best),
            AccState::Max(best) => Self::Max(best),
            AccState::ArgBest { best, max } => Self::ArgBest { best, max },
            AccState::If { inner, count_only } => Self::If {
                inner: Box::new(Self::from_state(*inner)),
                count_only,
            },
            AccState::Pick { kept, pick } => Self::Pick { kept, pick },
            AccState::Bool { acc, all } => Self::Bool { acc, all },
            AccState::DecSum { sum, bad } => match sum.parse() {
                Ok(sum) => Self::DecSum { sum, bad },
                Err(_) => Self::DecSum {
                    sum: rust_decimal::Decimal::ZERO,
                    bad: Some(format!("DEC_SUM: a shard sent '{sum}', not a decimal")),
                },
            },
            AccState::DecBest { best, max, mut bad } => {
                let best = best.and_then(|(d, v, at)| match d.parse() {
                    Ok(d) => Some((d, v, at)),
                    Err(_) => {
                        bad = Some(format!(
                            "DEC_MIN/DEC_MAX: a shard sent '{d}', not a decimal"
                        ));
                        None
                    }
                });
                Self::DecBest { best, max, bad }
            }
            AccState::DecAvg {
                sum,
                count,
                digits,
                bad,
            } => match sum.parse() {
                Ok(sum) => Self::DecAvg {
                    sum,
                    count,
                    digits,
                    bad,
                },
                Err(_) => Self::DecAvg {
                    sum: rust_decimal::Decimal::ZERO,
                    count,
                    digits,
                    bad: Some(format!("DEC_AVG: a shard sent '{sum}', not a decimal")),
                },
            },
            AccState::Quantiles { sketch, many } => Self::Quantiles { sketch, many },
        }
    }

    /// The accumulator of one aggregate of a COLLECT: [`Self::new`], or an
    /// ordered list when the call has an `ORDER BY` (card #1136).
    pub(super) fn for_expr(
        agg: &crate::sdbql::ast::AggregateExpr,
        ex: &super::QueryExecutor<'_>,
    ) -> DbResult<Self> {
        if matches!(agg.function.as_str(), "AGGREGATE_BY" | "AGGREGATE_EACH") {
            let invalid = || DbError::ExecutionError("Invalid AGGREGATE_BY metric".into());
            let mut groups = GroupMetrics::default();
            for option in &agg.options {
                let Expression::Literal(Value::Array(spec)) = option else {
                    return Err(invalid());
                };
                let [Value::String(field), Value::String(name), Value::Bool(has_arg)] =
                    spec.as_slice()
                else {
                    return Err(invalid());
                };
                if !matches!(
                    name.as_str(),
                    "COUNT" | "COUNT_IF" | "SUM" | "AVG" | "MIN" | "MAX"
                ) {
                    return Err(invalid());
                }
                groups
                    .metrics
                    .push((field.clone(), Self::new(name, *has_arg)?));
            }
            return Ok(Self::ByGroup(Box::new(groups)));
        }
        if agg.function == "FACET" {
            return Ok(Self::Distribution(Box::new(Distribution::Facet(
                HashMap::new(),
            ))));
        }
        if agg.function == "SPREAD_SUM" {
            let options = agg
                .options
                .iter()
                .map(|e| ex.evaluate_expr_with_context(e, &Context::default()))
                .collect::<DbResult<Vec<_>>>()?;
            // Only explicit object specifications opt into multi-metric
            // output. A scalar field containing a non-number still skips.
            let fields = match &agg.argument {
                Some(Expression::Array(parts)) => match parts.get(2) {
                    Some(Expression::Object(obj)) => obj.iter().map(|(k, _)| k.clone()).collect(),
                    Some(Expression::Literal(Value::Object(obj))) => obj.keys().cloned().collect(),
                    _ => Vec::new(),
                },
                Some(Expression::Literal(Value::Array(parts))) => parts
                    .get(2)
                    .and_then(Value::as_object)
                    .map(|obj| obj.keys().cloned().collect())
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            return Ok(Self::Distribution(Box::new(Distribution::Spread(
                Spread::new(&options, fields)?,
                HashMap::new(),
            ))));
        }
        if agg.function == "HISTOGRAM" {
            let [bounds] = agg.options.as_slice() else {
                return Err(DbError::ExecutionError(
                    "HISTOGRAM needs explicit bucket edges".into(),
                ));
            };
            let v = ex.evaluate_expr_with_context(bounds, &super::types::Context::default())?;
            let edges = histogram_edges(&v)?;
            return Ok(Self::Histogram {
                counts: vec![0; edges.len() - 1],
                edges,
            });
        }
        if agg.order.is_empty() {
            return Self::new(&agg.function, agg.argument.is_some());
        }
        Ok(Self::Ordered {
            items: Vec::new(),
            desc: agg.order.clone(),
            limit: agg.limit.map(|n| n as usize),
            strings: matches!(
                agg.function.to_ascii_uppercase().as_str(),
                "STRING_AGG" | "GROUP_CONCAT"
            ),
        })
    }

    /// `items` in their order (keys, then the row's), cut to `limit`.
    fn order_items(
        items: &mut Vec<(Vec<Value>, u64, Value)>,
        desc: &[bool],
        limit: Option<usize>,
        finish: bool,
    ) {
        let by = |a: &(Vec<Value>, u64, Value), b: &(Vec<Value>, u64, Value)| {
            for (i, d) in desc.iter().enumerate() {
                let x = a.0.get(i).unwrap_or(&Value::Null);
                let y = b.0.get(i).unwrap_or(&Value::Null);
                let ord = compare_values(x, y);
                let ord = if *d { ord.reverse() } else { ord };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            a.1.cmp(&b.1)
        };
        // Intermediate reductions only need the survivors. The ordinal is
        // part of the order, including when parallel partitions merge.
        if let Some(n) = limit.filter(|&n| n < items.len()) {
            items.select_nth_unstable_by(n, by);
            items.truncate(n);
        }
        if finish {
            items.sort_unstable_by(by);
        }
    }

    pub(super) fn new(function: &str, has_argument: bool) -> DbResult<Self> {
        let kind = AggKind::resolve(function, has_argument).ok_or_else(|| {
            DbError::ExecutionError(format!("Unknown aggregate function: {}", function))
        })?;
        Ok(Self::of_kind(kind))
    }

    pub(super) fn of_kind(kind: AggKind) -> Self {
        match kind {
            AggKind::CountRows => Self::CountRows(0),
            AggKind::CountNonNull => Self::CountNonNull(0),
            AggKind::Sum => Self::Sum(ExactSum::default()),
            AggKind::SumByKey => Self::ByKey(Box::default()),
            AggKind::Avg => Self::Avg {
                sum: ExactSum::default(),
                count: 0,
            },
            AggKind::Min => Self::Min(None),
            AggKind::Max => Self::Max(None),
            AggKind::CountDistinct => Self::CountDistinct(DistinctValues::default()),
            AggKind::Unique => Self::Unique {
                values: DistinctValues::default(),
                sorted: false,
            },
            AggKind::SortedUnique => Self::Unique {
                values: DistinctValues::default(),
                sorted: true,
            },
            AggKind::List => Self::List(Vec::new()),
            AggKind::Variance { sample } => Self::Stats {
                acc: Moments::default(),
                sample,
                sqrt: false,
            },
            AggKind::Stddev { sample } => Self::Stats {
                acc: Moments::default(),
                sample,
                sqrt: true,
            },
            AggKind::Median => Self::Median(Vec::new()),
            AggKind::Shape(what) => Self::Shape(what, Vec::new()),
            AggKind::Percentile => Self::Percentile(Vec::new()),
            AggKind::ApproxDistinct => Self::ApproxDistinct(Hll::default()),
            AggKind::BitAnd | AggKind::BitOr | AggKind::BitXor => Self::Bits {
                kind,
                acc: None,
                invalid: false,
            },
            AggKind::ArgMin => Self::ArgBest {
                best: None,
                max: false,
            },
            AggKind::ArgMax => Self::ArgBest {
                best: None,
                max: true,
            },
            AggKind::CountIf => Self::conditional(AggKind::CountRows, true),
            AggKind::SumIf => Self::conditional(AggKind::Sum, false),
            AggKind::AvgIf => Self::conditional(AggKind::Avg, false),
            AggKind::MinIf => Self::conditional(AggKind::Min, false),
            AggKind::MaxIf => Self::conditional(AggKind::Max, false),
            AggKind::CountDistinctIf => Self::conditional(AggKind::CountDistinct, false),
            AggKind::ApproxDistinctIf => Self::conditional(AggKind::ApproxDistinct, false),
            AggKind::PercentileIf => Self::conditional(AggKind::Percentile, false),
            AggKind::PercentilesIf => Self::conditional(AggKind::Percentiles, false),
            AggKind::ApproxPercentilesIf => {
                Self::conditional(AggKind::ApproxPercentile { many: true }, false)
            }
            AggKind::ArgMinIf => Self::conditional(AggKind::ArgMin, false),
            AggKind::ArgMaxIf => Self::conditional(AggKind::ArgMax, false),
            AggKind::WeightedAvgIf => {
                Self::conditional(AggKind::Bivariate(Bivariate::WeightedAvg), false)
            }
            AggKind::ObjectAggIf => Self::conditional(AggKind::ObjectAgg, false),
            AggKind::ListIf => Self::conditional(AggKind::List, false),
            AggKind::LastNonNull => Self::Pick {
                kept: None,
                pick: Pick::LastNonNull,
            },
            AggKind::AnyValue => Self::Pick {
                kept: None,
                pick: Pick::Any,
            },
            AggKind::First => Self::Pick {
                kept: None,
                pick: Pick::First,
            },
            AggKind::Last => Self::Pick {
                kept: None,
                pick: Pick::Last,
            },
            AggKind::BoolAnd => Self::Bool {
                acc: None,
                all: true,
            },
            AggKind::DecSum => Self::DecSum {
                sum: rust_decimal::Decimal::ZERO,
                bad: None,
            },
            AggKind::BoolOr => Self::Bool {
                acc: None,
                all: false,
            },
            AggKind::StringAgg => Self::Strings(Vec::new()),
            AggKind::DecSumIf => Self::conditional(AggKind::DecSum, false),
            AggKind::DecMin | AggKind::DecMax => Self::DecBest {
                best: None,
                max: kind == AggKind::DecMax,
                bad: None,
            },
            AggKind::DecAvg => Self::DecAvg {
                sum: rust_decimal::Decimal::ZERO,
                count: 0,
                digits: 0,
                bad: None,
            },
            AggKind::Percentiles => Self::Percentiles(Vec::new()),
            AggKind::ObjectAgg => Self::Object(HashMap::new()),
            AggKind::ApproxPercentile { many } => Self::Quantiles {
                sketch: QuantileSketch::default(),
                many,
            },
            AggKind::Bivariate(what) => Self::Pairs {
                acc: Comoments::default(),
                what,
            },
            AggKind::VectorAvg => Self::Vectors(Centroid::default()),
        }
    }

    fn conditional(inner: AggKind, count_only: bool) -> Self {
        Self::If {
            inner: Box::new(Self::of_kind(inner)),
            count_only,
        }
    }

    /// Fold one row in. `value` is `None` when the aggregate has no argument,
    /// in which case only the row counts have anything to count. A borrowed
    /// value is copied only when it is kept (a new extreme, a list item, a
    /// distinct value not seen before).
    ///
    /// Returns whether the value was retained (as opposed to reduced), so the
    /// caller can budget the memory this clause is holding on to. `ordinal`
    /// is the row's position in the input, increasing.
    #[inline]
    pub(super) fn push(&mut self, value: Option<Datum<'_>>, ordinal: u64) -> bool {
        match self {
            Self::CountRows(n) => {
                *n += 1;
                false
            }
            Self::CountNonNull(n) => {
                if matches!(value, Some(ref v) if !v.is_null()) {
                    *n += 1;
                }
                false
            }
            Self::Sum(sum) => {
                if let Some(n) = value.as_ref().and_then(Datum::as_number) {
                    sum.add_number(n);
                }
                false
            }
            Self::Distribution(_) => unreachable!("folded with a bucket budget"),
            Self::ByGroup(groups) => {
                let Some((key, Value::Array(inputs))) = value.and_then(pair_of) else {
                    return false;
                };
                let (row, new) = groups.slot(Datum::of(Cow::Owned(key)));
                for (acc, input) in row.iter_mut().zip(inputs) {
                    acc.push(Some(Datum::of(Cow::Owned(input))), ordinal);
                }
                new
            }
            Self::ByKey(sums) => match value.and_then(pair_of) {
                Some((key, Value::Number(n))) => sums.add(Datum::of(Cow::Owned(key)), &n),
                _ => false,
            },
            Self::Avg { sum, count } => {
                if let Some(n) = value.as_ref().and_then(Datum::as_f64) {
                    sum.add(n);
                    *count += 1;
                }
                false
            }
            // AQL order via compare_values; null is skipped and the first of
            // equal extremes is kept.
            Self::Min(best) => {
                if let Some(val) = value.filter(|v| !v.is_null()) {
                    if best
                        .as_ref()
                        .is_none_or(|(b, _)| val.cmp_value(b) == std::cmp::Ordering::Less)
                    {
                        *best = Some((val.into_value(), ordinal));
                    }
                }
                false
            }
            Self::Max(best) => {
                if let Some(val) = value.filter(|v| !v.is_null()) {
                    if best
                        .as_ref()
                        .is_none_or(|(b, _)| val.cmp_value(b) == std::cmp::Ordering::Greater)
                    {
                        *best = Some((val.into_value(), ordinal));
                    }
                }
                false
            }
            Self::CountDistinct(values) | Self::Unique { values, .. } => match value {
                Some(v) => values.insert(v),
                None => false,
            },
            Self::List(list) => match value {
                Some(v) => {
                    list.push(v.into_value());
                    true
                }
                None => false,
            },
            Self::Stats { acc, .. } => {
                if let Some(n) = value.as_ref().and_then(Datum::as_f64) {
                    acc.push(n);
                }
                false
            }
            Self::Histogram { edges, counts } => {
                if let Some(v) = value.as_ref().and_then(Datum::as_f64) {
                    if v >= edges[0] && v <= edges[counts.len()] {
                        let i = edges.partition_point(|e| *e <= v) - 1;
                        let last = counts.len() - 1;
                        counts[i.min(last)] += 1;
                    }
                }
                false
            }
            Self::Median(nums) | Self::Percentile(nums) | Self::Shape(_, nums) => {
                match value.as_ref().and_then(Datum::as_f64) {
                    Some(n) => {
                        nums.push(n);
                        true
                    }
                    None => false,
                }
            }
            Self::ApproxDistinct(sketch) => {
                match value {
                    Some(Datum::Num(n)) => sketch.add(hash_f64(n.as_f64().unwrap_or(0.0))),
                    Some(Datum::Str(s)) => sketch.add(hash_str(s)),
                    Some(v) => sketch.add(hash_value(&v.into_cow())),
                    None => {}
                }
                false
            }
            Self::Bits { kind, acc, invalid } => {
                match &value {
                    None => {}
                    Some(v) if v.is_null() => {}
                    Some(v) => match v.as_value().as_deref().and_then(as_int) {
                        Some(n) => *acc = Some(bit_combine(*kind, *acc, n)),
                        None => *invalid = true,
                    },
                }
                false
            }
            Self::ArgBest { best, max } => {
                let Some((value, by)) = value.and_then(pair_of) else {
                    return false;
                };
                if by.is_null() {
                    return false;
                }
                let wanted = if *max {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Less
                };
                if best
                    .as_ref()
                    .is_none_or(|(b, _, _)| compare_values(&by, b) == wanted)
                {
                    *best = Some((by, value, ordinal));
                }
                false
            }
            Self::If { inner, count_only } => {
                if *count_only {
                    if value.as_ref().is_some_and(Datum::truthy) {
                        return inner.push(None, ordinal);
                    }
                    return false;
                }
                match value.and_then(pair_of) {
                    Some((value, cond)) if super::to_bool(&cond) => {
                        inner.push(Some(Datum::of(Cow::Owned(value))), ordinal)
                    }
                    _ => false,
                }
            }
            Self::Pick { kept, pick } => {
                let Some(value) = value else {
                    return false;
                };
                let take = match pick {
                    Pick::Any | Pick::LastNonNull if value.is_null() => false,
                    Pick::First | Pick::Any => kept.as_ref().is_none_or(|(_, at)| ordinal < *at),
                    Pick::Last | Pick::LastNonNull => {
                        kept.as_ref().is_none_or(|(_, at)| ordinal > *at)
                    }
                };
                if take {
                    *kept = Some((value.into_value(), ordinal));
                }
                false
            }
            Self::Bool { acc, all } => {
                if let Some(value) = value.filter(|v| !v.is_null()) {
                    let t = value.truthy();
                    *acc = Some(match *acc {
                        None => t,
                        Some(a) if *all => a && t,
                        Some(a) => a || t,
                    });
                }
                false
            }
            Self::Ordered {
                items,
                desc,
                limit,
                strings,
            } => {
                // `[value, [keys…]]`, as the parser builds the argument.
                let Some(Value::Array(mut pair)) = value.map(Datum::into_value) else {
                    return false;
                };
                if pair.len() != 2 {
                    return false;
                }
                let keys = match pair.pop() {
                    Some(Value::Array(keys)) => keys,
                    _ => Vec::new(),
                };
                let v = pair.pop().unwrap_or(Value::Null);
                if *strings && v.is_null() {
                    return false;
                }
                items.push((keys, ordinal, v));
                if let Some(n) = *limit {
                    if items.len() >= n.saturating_mul(2).saturating_add(64) {
                        Self::order_items(items, desc, Some(n), false);
                    }
                }
                true
            }
            Self::DecSum { sum, bad } => {
                if bad.is_some() {
                    return false;
                }
                if let Some(v) = value.filter(|v| !v.is_null()) {
                    match datum_decimal("DEC_SUM", &v) {
                        Ok(Some(d)) => match sum.checked_add(d) {
                            Some(total) => *sum = total,
                            None => {
                                *bad = Some(
                                    "DEC_SUM: the sum needs more than 28 significant digits"
                                        .to_string(),
                                )
                            }
                        },
                        Ok(None) => {}
                        Err(why) => *bad = Some(why),
                    }
                }
                false
            }
            Self::Strings(items) => match value.filter(|v| !v.is_null()) {
                Some(v) => {
                    items.push((ordinal, super::builtins::string::stringify(&v.into_cow())));
                    true
                }
                None => false,
            },
            Self::DecBest { best, max, bad } => {
                let name = if *max { "DEC_MAX" } else { "DEC_MIN" };
                if bad.is_some() {
                    return false;
                }
                let Some(v) = value.filter(|v| !v.is_null()) else {
                    return false;
                };
                match datum_decimal(name, &v) {
                    Ok(Some(d)) => {
                        // The value is copied only when it is the new best.
                        if best
                            .as_ref()
                            .is_none_or(|(b, _, _)| super::builtins::decimal::better(*max, d, *b))
                        {
                            *best = Some((d, v.into_value(), ordinal));
                        }
                    }
                    Ok(None) => {}
                    Err(why) => *bad = Some(why),
                }
                false
            }
            Self::DecAvg {
                sum,
                count,
                digits,
                bad,
            } => {
                if bad.is_some() {
                    return false;
                }
                if let Some(v) = value.filter(|v| !v.is_null()) {
                    match datum_decimal("DEC_AVG", &v) {
                        Ok(Some(d)) => match sum.checked_add(d) {
                            Some(total) => {
                                *sum = total;
                                *count += 1;
                                *digits = (*digits).max(d.scale());
                            }
                            None => *bad = Some(too_many_digits("DEC_AVG")),
                        },
                        Ok(None) => {}
                        Err(why) => *bad = Some(why),
                    }
                }
                false
            }
            Self::Percentiles(nums) => match value.as_ref().and_then(Datum::as_f64) {
                Some(n) => {
                    nums.push(n);
                    true
                }
                None => false,
            },
            Self::Quantiles { sketch, .. } => {
                if let Some(n) = value.as_ref().and_then(Datum::as_f64) {
                    sketch.add(n);
                }
                false
            }
            Self::Object(entries) => {
                let Some((key, value)) = value.and_then(pair_of) else {
                    return false;
                };
                if key.is_null() {
                    return false;
                }
                let key = match key {
                    Value::String(s) => s,
                    other => super::builtins::string::stringify(&other),
                };
                match entries.get_mut(&key) {
                    Some(entry) => {
                        if ordinal >= entry.1 {
                            entry.1 = ordinal;
                            entry.2 = value;
                        }
                        false
                    }
                    None => {
                        entries.insert(key, (ordinal, ordinal, value));
                        true
                    }
                }
            }
            Self::Pairs { acc, .. } => {
                if let Some((y, x)) = value.and_then(pair_of) {
                    if let (Some(y), Some(x)) = (y.as_f64(), x.as_f64()) {
                        acc.push(y, x);
                    }
                }
                false
            }
            Self::Vectors(centroid) => {
                match value {
                    None | Some(Datum::Null) => {}
                    Some(Datum::Val(vector)) => centroid.push(&vector),
                    // Not an array: said once the group is folded.
                    Some(_) => centroid.push(&Value::Null),
                }
                false
            }
        }
    }

    /// Whether [`Self::push_slice`] folds this kind.
    pub(super) fn takes_slices(kind: AggKind) -> bool {
        matches!(
            kind,
            AggKind::CountRows
                | AggKind::CountNonNull
                | AggKind::Sum
                | AggKind::Avg
                | AggKind::Min
                | AggKind::Max
        )
    }

    /// Whether what this aggregate retains is bare numbers (a median, a
    /// percentile), not values.
    pub(super) fn holds_numbers(&self) -> bool {
        matches!(
            self,
            Self::Median(_) | Self::Percentile(_) | Self::Percentiles(_) | Self::Shape(..)
        )
    }

    /// The numbers a median or a percentile holds.
    pub(super) fn numbers_mut(&mut self) -> Option<&mut Vec<f64>> {
        match self {
            Self::Median(nums)
            | Self::Percentile(nums)
            | Self::Percentiles(nums)
            | Self::Shape(_, nums) => Some(nums),
            _ => None,
        }
    }

    /// What this median or percentile is over `nums`, the numbers another
    /// aggregate of the same argument holds (reordered): what
    /// [`Self::finish`] answers when it holds them itself.
    pub(super) fn finish_over(&self, nums: &mut [f64], options: &[Value]) -> Value {
        match self {
            Self::Median(_) => Self::median(nums),
            Self::Shape(what, _) => float_or_null(what.of(nums)),
            Self::Percentile(_) => Self::percentile(nums, options),
            Self::Percentiles(_) => Self::percentiles(nums, options),
            _ => Value::Null,
        }
    }

    /// `PERCENTILES`: the ranks are the first option, the method the second.
    fn percentiles(nums: &mut [f64], options: &[Value]) -> Value {
        let interpolate = options
            .get(1)
            .and_then(Value::as_str)
            .is_some_and(|method| method.eq_ignore_ascii_case("interpolation"));
        super::builtins::math::percentiles_of(
            nums,
            options.first().unwrap_or(&Value::Null),
            interpolate,
        )
    }

    /// Check what follows an aggregate's argument, once per query: a
    /// `DEC_AVG` scale out of range is an error, not a null average.
    pub(super) fn check_options(function: &str, options: &[Value]) -> DbResult<()> {
        match function.to_ascii_uppercase().as_str() {
            "TOP_SUM_BY" if !matches!(options,[k] if k.as_u64().is_some_and(|n|n>0)) => {
                return Err(DbError::ExecutionError(
                    "TOP_SUM_BY requires a positive integer limit".into(),
                ))
            }
            "SPREAD_SUM" => {
                Spread::new(options, Vec::new())?;
            }
            "HISTOGRAM" => {
                histogram_edges(options.first().unwrap_or(&Value::Null))?;
            }
            "DEC_AVG" => {
                super::builtins::decimal::avg_rounding("DEC_AVG", options.first(), options.get(1))?;
            }
            "APPROX_PERCENTILE"
                if !options
                    .first()
                    .and_then(Value::as_f64)
                    .is_some_and(|p| (0.0..=100.0).contains(&p)) =>
            {
                return Err(DbError::ExecutionError(
                    "APPROX_PERCENTILE: the rank is a number from 0 to 100".to_string(),
                ));
            }
            "PERCENTILES" | "APPROX_PERCENTILES" | "PERCENTILES_IF" | "APPROX_PERCENTILES_IF"
                if !options.first().is_some_and(Value::is_array) =>
            {
                return Err(DbError::ExecutionError(
                    "PERCENTILES: the ranks are an array of numbers from 0 to 100, like \
                     [50, 95, 99]"
                        .to_string(),
                ));
            }
            _ => {}
        }
        Ok(())
    }

    fn median(nums: &mut [f64]) -> Value {
        median_of(nums).map(float_value).unwrap_or(Value::Null)
    }

    /// As the function: a rank that is not a number from 0 to 100 is null.
    fn percentile(nums: &mut [f64], options: &[Value]) -> Value {
        let interpolate = options
            .get(1)
            .and_then(Value::as_str)
            .is_some_and(|method| method.eq_ignore_ascii_case("interpolation"));
        options
            .first()
            .and_then(Value::as_f64)
            .filter(|p| (0.0..=100.0).contains(p))
            .and_then(|p| percentile_of(nums, p, interpolate))
            .map(float_value)
            .unwrap_or(Value::Null)
    }

    /// Whether [`Self::push_slice`] folds this kind from a
    /// [`Slice::Moments`], and from nothing else.
    pub(super) fn takes_moments(kind: AggKind) -> bool {
        matches!(kind, AggKind::Variance { .. } | AggKind::Stddev { .. })
    }

    /// Whether [`Self::push_slice`] folds this kind from the group's
    /// numbers as a [`Slice::Float`], and from nothing else.
    pub(super) fn takes_numbers(kind: AggKind) -> bool {
        matches!(
            kind,
            AggKind::Median | AggKind::Percentile | AggKind::Percentiles | AggKind::Shape(_)
        )
    }

    /// Whether this kind folds bits ([`Slice::Bits`]).
    pub(super) fn takes_bits(kind: AggKind) -> bool {
        matches!(kind, AggKind::BitAnd | AggKind::BitOr | AggKind::BitXor)
    }

    /// One step of a bit aggregate of `kind`: `acc` with `n`.
    pub(super) fn bits(kind: AggKind, acc: Option<i64>, n: i64) -> i64 {
        bit_combine(kind, acc, n)
    }

    /// The kinds that take, of a group met in column arrays, something
    /// kept for them alone — distinct values, squares, the numbers, a
    /// sketch, bits — and not what [`Self::takes_slices`] kinds read.
    pub(super) fn takes_its_own(kind: AggKind) -> bool {
        Self::takes_moments(kind)
            || Self::takes_numbers(kind)
            || Self::takes_bits(kind)
            || matches!(kind, AggKind::CountDistinct | AggKind::ApproxDistinct)
    }

    /// Fold `rows` rows at once: what [`Self::push`] does with each of
    /// `values` in turn (none of them null, unless the slice says how many
    /// of the rows hold a value; `None` for an aggregate without an
    /// argument). Only for the kinds [`Self::takes_slices`] names.
    /// `ordinal` is the first row's: of equal extremes met in other rows,
    /// which is kept may differ from one row at a time. Returns how many
    /// values are now retained, as [`Self::push`] says of one.
    pub(super) fn push_slice(
        &mut self,
        rows: usize,
        values: Option<&Slice<'_>>,
        ordinal: u64,
    ) -> usize {
        let mut retained = 0;
        match self {
            Self::CountRows(n) => *n += rows as i64,
            Self::CountNonNull(n) => match values {
                Some(Slice::TotalOf { rows, .. }) | Some(Slice::OtherOf(rows)) => {
                    *n += *rows as i64
                }
                Some(_) => *n += rows as i64,
                None => {}
            },
            Self::Sum(sum) => match values {
                Some(Slice::Int(xs)) => sum.add_i64_slice(xs),
                Some(Slice::Float(xs)) => sum.add_slice(xs),
                Some(Slice::Total { sum: total, .. }) | Some(Slice::TotalOf { sum: total, .. }) => {
                    sum.merge(total)
                }
                Some(Slice::Mixed(xs, ints)) => {
                    for (x, int) in xs.iter().zip(*ints) {
                        if *int {
                            sum.add_i64(*x as i64);
                        } else {
                            sum.add(*x);
                        }
                    }
                }
                Some(Slice::Other)
                | Some(Slice::OtherOf(_))
                | Some(Slice::Each(_))
                | Some(Slice::Moments { .. })
                | Some(Slice::Sketch(_))
                | Some(Slice::Counted(_))
                | Some(Slice::Bits { .. })
                | None => {}
            },
            Self::Avg { sum, count } => match values {
                Some(Slice::Int(xs)) => {
                    sum.add_i64_slice(xs);
                    *count += xs.len() as i64;
                }
                Some(Slice::Float(xs)) => {
                    sum.add_slice(xs);
                    *count += xs.len() as i64;
                }
                // The same bits as adding each value as a float; whether
                // they were integers does not show in an average.
                Some(Slice::Total { sum: total, .. }) => {
                    sum.merge(total);
                    *count += rows as i64;
                }
                Some(Slice::TotalOf {
                    rows, sum: total, ..
                }) => {
                    sum.merge(total);
                    *count += *rows as i64;
                }
                Some(Slice::Mixed(xs, _)) => {
                    sum.add_slice(xs);
                    *count += xs.len() as i64;
                }
                Some(Slice::Other)
                | Some(Slice::OtherOf(_))
                | Some(Slice::Each(_))
                | Some(Slice::Moments { .. })
                | Some(Slice::Sketch(_))
                | Some(Slice::Counted(_))
                | Some(Slice::Bits { .. })
                | None => {}
            },
            Self::Min(_) | Self::Max(_) => {
                let least = matches!(self, Self::Min(_));
                let extreme = match values {
                    Some(Slice::Int(xs)) => if least {
                        xs.iter().min()
                    } else {
                        xs.iter().max()
                    }
                    .map(|x| serde_json::Number::from(*x)),
                    Some(Slice::Float(xs)) => xs
                        .iter()
                        .copied()
                        .reduce(|a, b| if (b < a) == least && b != a { b } else { a })
                        .and_then(serde_json::Number::from_f64),
                    Some(Slice::Total { min, max, .. }) | Some(Slice::TotalOf { min, max, .. }) => {
                        if least {
                            min.clone()
                        } else {
                            max.clone()
                        }
                    }
                    Some(Slice::Mixed(xs, ints)) => (0..xs.len())
                        .reduce(|a, b| {
                            if (xs[b] < xs[a]) == least && xs[b] != xs[a] {
                                b
                            } else {
                                a
                            }
                        })
                        .and_then(|at| number_of(xs[at], ints[at])),
                    Some(Slice::Other)
                    | Some(Slice::OtherOf(_))
                    | Some(Slice::Each(_))
                    | Some(Slice::Moments { .. })
                    | Some(Slice::Sketch(_))
                    | Some(Slice::Counted(_))
                    | Some(Slice::Bits { .. })
                    | None => None,
                };
                if let Some(extreme) = extreme {
                    self.push(Some(Datum::Num(extreme)), ordinal);
                }
            }
            Self::CountDistinct(distinct) if matches!(values, Some(Slice::Counted(_))) => {
                if let Some(Slice::Counted(more)) = values {
                    distinct.counted += more;
                }
            }
            Self::CountDistinct(_) => {
                if let Some(Slice::Each(values)) = values {
                    for value in *values {
                        if self.push(Some(Datum::of(Cow::Borrowed(value))), ordinal) {
                            retained += 1;
                        }
                    }
                }
            }
            Self::Stats { acc, .. } => {
                if let Some(Slice::Moments { rows, sum, squares }) = values {
                    acc.add(*rows as u64, sum, squares);
                }
            }
            Self::Median(nums)
            | Self::Percentile(nums)
            | Self::Percentiles(nums)
            | Self::Shape(_, nums) => {
                if let Some(Slice::Float(xs)) = values {
                    nums.extend_from_slice(xs);
                    retained = xs.len();
                }
            }
            Self::ApproxDistinct(sketch) => {
                if let Some(Slice::Sketch(theirs)) = values {
                    sketch.merge(theirs);
                }
            }
            Self::Bits { kind, acc, invalid } => {
                if let Some(Slice::Bits {
                    acc: theirs,
                    invalid: bad,
                }) = values
                {
                    if let Some(n) = theirs {
                        *acc = Some(bit_combine(*kind, *acc, *n));
                    }
                    *invalid |= bad;
                }
            }
            _ => debug_assert!(false, "push_slice on an aggregate that takes rows"),
        }
        retained
    }

    /// A second accumulator holding the same partial result. `ROLLUP` and
    /// `CUBE` merge copies of each detail group into every super-group, and
    /// the detail group itself stays.
    pub(super) fn duplicate(&self) -> Self {
        match self {
            Self::CountRows(n) => Self::CountRows(*n),
            Self::CountNonNull(n) => Self::CountNonNull(*n),
            Self::Sum(sum) => Self::Sum(sum.clone()),
            Self::Distribution(d) => Self::Distribution(d.clone()),
            Self::ByGroup(g) => Self::ByGroup(Box::new(g.duplicate())),
            Self::ByKey(sums) => Self::ByKey(sums.clone()),
            Self::Avg { sum, count } => Self::Avg {
                sum: sum.clone(),
                count: *count,
            },
            Self::Min(v) => Self::Min(v.clone()),
            Self::Max(v) => Self::Max(v.clone()),
            Self::CountDistinct(values) => Self::CountDistinct(values.duplicate()),
            Self::Unique { values, sorted } => Self::Unique {
                values: values.duplicate(),
                sorted: *sorted,
            },
            Self::List(list) => Self::List(list.clone()),
            Self::Stats { acc, sample, sqrt } => Self::Stats {
                acc: acc.clone(),
                sample: *sample,
                sqrt: *sqrt,
            },
            Self::Median(nums) => Self::Median(nums.clone()),
            Self::Histogram { edges, counts } => Self::Histogram {
                edges: edges.clone(),
                counts: counts.clone(),
            },
            Self::Shape(what, nums) => Self::Shape(*what, nums.clone()),
            Self::Percentile(nums) => Self::Percentile(nums.clone()),
            Self::ApproxDistinct(sketch) => Self::ApproxDistinct(sketch.clone()),
            Self::Bits { kind, acc, invalid } => Self::Bits {
                kind: *kind,
                acc: *acc,
                invalid: *invalid,
            },
            Self::ArgBest { best, max } => Self::ArgBest {
                best: best.clone(),
                max: *max,
            },
            Self::If { inner, count_only } => Self::If {
                inner: Box::new(inner.duplicate()),
                count_only: *count_only,
            },
            Self::Pick { kept, pick } => Self::Pick {
                kept: kept.clone(),
                pick: *pick,
            },
            Self::DecSum { sum, bad } => Self::DecSum {
                sum: *sum,
                bad: bad.clone(),
            },
            Self::DecBest { best, max, bad } => Self::DecBest {
                best: best.clone(),
                max: *max,
                bad: bad.clone(),
            },
            Self::DecAvg {
                sum,
                count,
                digits,
                bad,
            } => Self::DecAvg {
                sum: *sum,
                count: *count,
                digits: *digits,
                bad: bad.clone(),
            },
            Self::Percentiles(nums) => Self::Percentiles(nums.clone()),
            Self::Object(entries) => Self::Object(entries.clone()),
            Self::Quantiles { sketch, many } => Self::Quantiles {
                sketch: sketch.clone(),
                many: *many,
            },
            Self::Pairs { acc, what } => Self::Pairs {
                acc: acc.clone(),
                what: *what,
            },
            Self::Vectors(centroid) => Self::Vectors(centroid.clone()),
            Self::Ordered {
                items,
                desc,
                limit,
                strings,
            } => Self::Ordered {
                items: items.clone(),
                desc: desc.clone(),
                limit: *limit,
                strings: *strings,
            },
            Self::Bool { acc, all } => Self::Bool {
                acc: *acc,
                all: *all,
            },
            Self::Strings(items) => Self::Strings(items.clone()),
        }
    }

    /// Whether [`Self::merge`] gives exactly what one accumulator would have
    /// computed from all the rows, whichever rows each partial result saw
    /// and in whatever order they are merged. Counts, exact sums and bit
    /// operations do not depend on order; MIN and MAX keep their row's
    /// ordinal to break ties as one pass would; the variance family keeps
    /// exact sums ([`Moments`]); a median or a percentile is selected from
    /// the numbers whatever their order (of `-0.0` and `0.0` side by side
    /// either may be read, and the result is the same number); a sketch
    /// keeps the largest of each register. The others keep values in
    /// arrival order (lists, first-seen distinct values).
    pub(super) fn mergeable(kind: AggKind) -> bool {
        matches!(
            kind,
            AggKind::CountRows
                | AggKind::CountNonNull
                | AggKind::Sum
                | AggKind::Avg
                | AggKind::Min
                | AggKind::Max
                | AggKind::CountDistinct
                | AggKind::Variance { .. }
                | AggKind::Stddev { .. }
                | AggKind::Median
                | AggKind::Shape(_)
                | AggKind::Percentile
                | AggKind::ApproxDistinct
                | AggKind::BitAnd
                | AggKind::BitOr
                | AggKind::BitXor
                | AggKind::ArgMin
                | AggKind::ArgMax
                | AggKind::CountIf
                | AggKind::SumIf
                | AggKind::AvgIf
                | AggKind::MinIf
                | AggKind::MaxIf
                | AggKind::CountDistinctIf
                | AggKind::ApproxDistinctIf
                | AggKind::PercentileIf
                | AggKind::PercentilesIf
                | AggKind::ApproxPercentilesIf
                | AggKind::AnyValue
                | AggKind::First
                | AggKind::Last
                | AggKind::BoolAnd
                | AggKind::BoolOr
                | AggKind::StringAgg
                | AggKind::DecSum
                | AggKind::DecSumIf
                | AggKind::DecMin
                | AggKind::DecMax
                | AggKind::DecAvg
                | AggKind::Percentiles
                | AggKind::ObjectAgg
                | AggKind::ApproxPercentile { .. }
                | AggKind::Bivariate(_)
                | AggKind::VectorAvg
        )
    }

    /// Fold in `other`, a partial result over other rows of the same group
    /// (see [`Self::mergeable`]). Returns how many retained values `other`
    /// held that are now dropped as duplicates.
    pub(super) fn merge(&mut self, other: Self) -> usize {
        use std::cmp::Ordering::{Equal, Greater, Less};
        // Of two equal extremes, the one from the earlier row.
        let better = |mine: &Option<(Value, u64)>, theirs: &(Value, u64), wanted| match mine {
            None => true,
            Some((v, at)) => match compare_values(&theirs.0, v) {
                Equal => theirs.1 < *at,
                o => o == wanted,
            },
        };
        match (self, other) {
            (Self::CountRows(a), Self::CountRows(b))
            | (Self::CountNonNull(a), Self::CountNonNull(b)) => {
                *a += b;
                0
            }
            (Self::Sum(a), Self::Sum(b)) => {
                a.merge(&b);
                0
            }
            (
                Self::Avg { sum, count },
                Self::Avg {
                    sum: other_sum,
                    count: other_count,
                },
            ) => {
                sum.merge(&other_sum);
                *count += other_count;
                0
            }
            (Self::Min(a), Self::Min(Some(b))) => {
                if better(a, &b, Less) {
                    *a = Some(b);
                }
                0
            }
            (Self::Max(a), Self::Max(Some(b))) => {
                if better(a, &b, Greater) {
                    *a = Some(b);
                }
                0
            }
            (Self::Min(_), Self::Min(None)) | (Self::Max(_), Self::Max(None)) => 0,
            (Self::CountDistinct(a), Self::CountDistinct(b)) => a.merge(b),
            (Self::Stats { acc, .. }, Self::Stats { acc: other, .. }) => {
                acc.merge(&other);
                0
            }
            (Self::Median(a), Self::Median(b))
            | (Self::Percentile(a), Self::Percentile(b))
            | (Self::Shape(_, a), Self::Shape(_, b)) => {
                a.extend(b);
                0
            }
            (Self::Histogram { counts, .. }, Self::Histogram { counts: other, .. }) => {
                for (n, m) in counts.iter_mut().zip(other) {
                    *n += m;
                }
                0
            }
            (Self::ApproxDistinct(a), Self::ApproxDistinct(b)) => {
                a.merge(&b);
                0
            }
            (
                Self::Bits { kind, acc, invalid },
                Self::Bits {
                    acc: other_acc,
                    invalid: other_invalid,
                    ..
                },
            ) => {
                if let Some(n) = other_acc {
                    *acc = Some(bit_combine(*kind, *acc, n));
                }
                *invalid |= other_invalid;
                0
            }
            // A subtotal's list is its detail groups' lists one after the
            // other, in the order of the groups, not the order the rows
            // arrived in: rows A1, B1, A2 give A1, A2, B1.
            // Not `mergeable` (no shard or parallel COLLECT merges them),
            // but ROLLUP folds its finer groups into the coarser ones.
            (Self::List(a), Self::List(b)) => {
                a.extend(b);
                0
            }
            // ROLLUP/CUBE combine the detail distributions in group order.
            (Self::Distribution(a), Self::Distribution(b)) => a.merge(*b),
            (Self::ByGroup(a), Self::ByGroup(b)) => {
                let mut dropped = 0;
                for (key, row) in b.keys.into_iter().zip(b.rows) {
                    let (target, new) = a.slot(Datum::of(Cow::Owned(key)));
                    dropped += usize::from(!new);
                    for (acc, part) in target.iter_mut().zip(row) {
                        acc.merge(part);
                    }
                }
                dropped
            }
            (Self::ByKey(a), Self::ByKey(b)) => {
                let mut dropped = 0;
                for (key, sum) in b.keys.into_iter().zip(b.sums) {
                    let (target, new) = a.slot(Datum::of(Cow::Owned(key)));
                    target.merge(&sum);
                    dropped += usize::from(!new);
                }
                dropped
            }
            (Self::Unique { values: a, .. }, Self::Unique { values: b, .. }) => a.merge(b),
            (Self::ArgBest { best, max }, Self::ArgBest { best: Some(b), .. }) => {
                let wanted = if *max { Greater } else { Less };
                let take = match best {
                    None => true,
                    Some((by, _, at)) => match compare_values(&b.0, by) {
                        Equal => b.2 < *at,
                        o => o == wanted,
                    },
                };
                if take {
                    *best = Some(b);
                }
                0
            }
            (Self::ArgBest { .. }, Self::ArgBest { best: None, .. }) => 0,
            (Self::If { inner, .. }, Self::If { inner: other, .. }) => inner.merge(*other),
            (Self::Pick { kept, pick }, Self::Pick { kept: Some(b), .. }) => {
                let take = match (kept.as_ref(), pick) {
                    (None, _) => true,
                    (Some((_, at)), Pick::Last | Pick::LastNonNull) => b.1 > *at,
                    (Some((_, at)), _) => b.1 < *at,
                };
                if take {
                    *kept = Some(b);
                }
                0
            }
            (Self::Pick { .. }, Self::Pick { kept: None, .. }) => 0,
            (Self::Bool { acc, all }, Self::Bool { acc: Some(b), .. }) => {
                *acc = Some(match *acc {
                    None => b,
                    Some(a) if *all => a && b,
                    Some(a) => a || b,
                });
                0
            }
            (Self::Bool { .. }, Self::Bool { acc: None, .. }) => 0,
            (Self::Strings(a), Self::Strings(b)) => {
                a.extend(b);
                0
            }
            (
                Self::Ordered {
                    items, desc, limit, ..
                },
                Self::Ordered { items: other, .. },
            ) => {
                items.extend(other);
                if let Some(n) = *limit {
                    if items.len() >= n.saturating_mul(2).saturating_add(64) {
                        Self::order_items(items, desc, Some(n), false);
                    }
                }
                0
            }
            (
                Self::DecSum { sum, bad },
                Self::DecSum {
                    sum: other,
                    bad: other_bad,
                },
            ) => {
                if bad.is_none() {
                    *bad = other_bad;
                }
                if bad.is_none() {
                    match sum.checked_add(other) {
                        Some(total) => *sum = total,
                        None => {
                            *bad = Some(
                                "DEC_SUM: the sum needs more than 28 significant digits"
                                    .to_string(),
                            )
                        }
                    }
                }
                0
            }
            (
                Self::DecBest { best, max, bad },
                Self::DecBest {
                    best: other,
                    bad: other_bad,
                    ..
                },
            ) => {
                if bad.is_none() {
                    *bad = other_bad;
                }
                if let Some((d, v, at)) = other {
                    let take = match best {
                        None => true,
                        Some((b, _, b_at)) => {
                            super::builtins::decimal::better(*max, d, *b) || (d == *b && at < *b_at)
                        }
                    };
                    if take {
                        *best = Some((d, v, at));
                    }
                }
                0
            }
            (
                Self::DecAvg {
                    sum,
                    count,
                    digits,
                    bad,
                },
                Self::DecAvg {
                    sum: other_sum,
                    count: other_count,
                    digits: other_digits,
                    bad: other_bad,
                },
            ) => {
                if bad.is_none() {
                    *bad = other_bad;
                }
                match sum.checked_add(other_sum) {
                    Some(total) => *sum = total,
                    None if bad.is_none() => *bad = Some(too_many_digits("DEC_AVG")),
                    None => {}
                }
                *count += other_count;
                *digits = (*digits).max(other_digits);
                0
            }
            (Self::Percentiles(a), Self::Percentiles(b)) => {
                a.extend(b);
                0
            }
            (Self::Quantiles { sketch, .. }, Self::Quantiles { sketch: other, .. }) => {
                sketch.merge(&other);
                0
            }
            (Self::Pairs { acc, .. }, Self::Pairs { acc: other, .. }) => {
                acc.merge(&other);
                0
            }
            (Self::Vectors(centroid), Self::Vectors(other)) => {
                centroid.merge(&other);
                0
            }
            (Self::Object(a), Self::Object(b)) => {
                let mut dropped = 0;
                for (key, (first, last, value)) in b {
                    match a.get_mut(&key) {
                        Some(entry) => {
                            dropped += 1;
                            entry.0 = entry.0.min(first);
                            if last >= entry.1 {
                                entry.1 = last;
                                entry.2 = value;
                            }
                        }
                        None => {
                            a.insert(key, (first, last, value));
                        }
                    }
                }
                dropped
            }
            _ => unreachable!("only mergeable accumulators of one kind are merged"),
        }
    }

    /// The aggregate's value. `options` is what the query gave after the
    /// argument (see `AggregateExpr::options`).
    /// Why this aggregate cannot give a value: the query fails with it
    /// rather than leave a value out (`DEC_SUM` of a value that is not a
    /// decimal, card #1139).
    pub(super) fn failure(&self) -> Option<&str> {
        match self {
            Self::DecSum { bad, .. } | Self::DecBest { bad, .. } | Self::DecAvg { bad, .. } => {
                bad.as_deref()
            }
            Self::If { inner, .. } => inner.failure(),
            Self::Vectors(centroid) => centroid.failure(),
            _ => None,
        }
    }

    /// `STRING_AGG`'s text: `texts` joined by the separator option (`","`
    /// by default), each text once with the `distinct` option.
    fn join_texts(texts: impl Iterator<Item = String>, options: &[Value]) -> Value {
        let separator = match options.first() {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => ",".to_string(),
            Some(other) => super::builtins::string::stringify(other),
        };
        let distinct = options.get(1).is_some_and(super::to_bool);
        let mut seen = std::collections::HashSet::new();
        let mut out = String::new();
        let mut first = true;
        for text in texts {
            if distinct && !seen.insert(text.clone()) {
                continue;
            }
            if !first {
                out.push_str(&separator);
            }
            first = false;
            out.push_str(&text);
        }
        Value::String(out)
    }

    pub(super) fn finish(self, options: &[Value]) -> Value {
        match self {
            Self::CountRows(n) | Self::CountNonNull(n) => Value::Number(n.into()),
            Self::Sum(sum) => sum.integer().unwrap_or_else(|| float_value(sum.value())),
            Self::Distribution(d) => d.finish(),
            Self::ByGroup(g) => g.finish(),
            Self::ByKey(sums) => sums.finish(options),
            Self::Avg { count: 0, .. } => Value::Null,
            Self::Avg { sum, count } => float_value(sum.value() / count as f64),
            Self::Min(v) | Self::Max(v) => v.map_or(Value::Null, |(v, _)| v),
            Self::CountDistinct(values) => {
                Value::Number(((values.items.len() + values.counted) as i64).into())
            }
            Self::Unique { values, sorted } => {
                let mut items = values.items;
                if sorted {
                    items.sort_by(compare_values);
                }
                Value::Array(items)
            }
            Self::List(list) => Value::Array(list),
            Self::Stats { acc, sample, sqrt } => match acc.variance(sample) {
                Some(v) => float_value(if sqrt { v.sqrt() } else { v }),
                None => Value::Null,
            },
            Self::Median(mut nums) => Self::median(&mut nums),
            Self::Histogram { edges, counts } => {
                use super::builtins::timeseries::edge;
                Value::Array(counts.into_iter().enumerate().map(|(i,count)|
                    serde_json::json!({"min":edge(edges[i]),"max":edge(edges[i+1]),"count":count})
                ).collect())
            }
            Self::Shape(what, mut nums) => float_or_null(what.of(&mut nums)),
            Self::Percentile(mut nums) => Self::percentile(&mut nums, options),
            Self::ApproxDistinct(sketch) => float_value(sketch.estimate()),
            Self::Bits { acc, invalid, .. } => match (acc, invalid) {
                (Some(n), false) => Value::Number(n.into()),
                _ => Value::Null,
            },
            Self::ArgBest { best, .. } => best.map_or(Value::Null, |(_, v, _)| v),
            Self::If { inner, .. } => inner.finish(options),
            Self::Pick { kept, .. } => kept.map_or(Value::Null, |(v, _)| v),
            Self::Bool { acc, .. } => acc.map_or(Value::Null, Value::Bool),
            Self::DecSum { sum, .. } => Value::String(sum.to_string()),
            Self::DecBest { best, .. } => best.map_or(Value::Null, |(_, v, _)| v),
            Self::DecAvg {
                sum, count, digits, ..
            } => {
                // The options were checked when the query read them.
                let rounding = super::builtins::decimal::avg_rounding(
                    "DEC_AVG",
                    options.first(),
                    options.get(1),
                )
                .ok()
                .flatten();
                super::builtins::decimal::average("DEC_AVG", sum, count, digits, rounding)
                    .unwrap_or(Value::Null)
            }
            Self::Percentiles(mut nums) => Self::percentiles(&mut nums, options),
            Self::Quantiles { sketch, many } => {
                let at = |p: &Value| {
                    p.as_f64()
                        .and_then(|p| sketch.quantile(p))
                        .map_or(Value::Null, float_value)
                };
                match (many, options.first()) {
                    (true, Some(Value::Array(ranks))) => {
                        Value::Array(ranks.iter().map(at).collect())
                    }
                    (false, Some(p)) => at(p),
                    _ => Value::Null,
                }
            }
            Self::Object(entries) => {
                let mut entries: Vec<_> = entries.into_iter().collect();
                entries.sort_by_key(|(_, (first, _, _))| *first);
                Value::Object(
                    entries
                        .into_iter()
                        .map(|(key, (_, _, value))| (key, value))
                        .collect(),
                )
            }
            Self::Pairs { acc, what } => super::builtins::stats::float_or_null(acc.result(what)),
            Self::Vectors(centroid) => centroid.mean().unwrap_or(Value::Null),
            Self::Strings(items) if items.is_empty() => Value::Null,
            Self::Strings(mut items) => {
                items.sort_by_key(|(at, _)| *at);
                Self::join_texts(items.into_iter().map(|(_, text)| text), options)
            }
            Self::Ordered {
                mut items,
                desc,
                limit,
                strings,
            } => {
                Self::order_items(&mut items, &desc, limit, true);
                if strings && items.is_empty() {
                    return Value::Null;
                }
                let values = items.into_iter().map(|(_, _, v)| v);
                if strings {
                    Self::join_texts(
                        values.map(|v| super::builtins::string::stringify(&v)),
                        options,
                    )
                } else {
                    Value::Array(values.collect())
                }
            }
        }
    }
}

/// A decimal of a `DEC_` aggregate, or why the value is not one (the
/// message alone: the query's error wraps it).
fn datum_decimal(name: &str, v: &Datum<'_>) -> Result<Option<rust_decimal::Decimal>, String> {
    // Text is read where it lies, with no copy (card #1148): the typed
    // reads hand the stored bytes.
    let owned;
    let value: &Value = match v {
        Datum::Null => return Ok(None),
        Datum::Str(s) => {
            if let Some(d) = super::builtins::decimal::text_to_decimal(s) {
                return Ok(Some(d));
            }
            owned = Value::String((*s).to_string());
            &owned
        }
        Datum::Num(n) => {
            if let Some(i) = n.as_i64() {
                return Ok(Some(rust_decimal::Decimal::from(i)));
            }
            owned = Value::Number(n.clone());
            &owned
        }
        Datum::Bool(b) => {
            owned = Value::Bool(*b);
            &owned
        }
        Datum::Val(v) => v.as_ref(),
    };
    match super::builtins::decimal::parse(name, value) {
        Ok(d) => Ok(d),
        Err(DbError::ExecutionError(why)) => Err(why),
        Err(e) => Err(e.to_string()),
    }
}

fn too_many_digits(name: &str) -> String {
    format!("{name}: the sum needs more than 28 significant digits")
}

/// One step of BIT_AND / BIT_OR / BIT_XOR: associative and commutative, so
/// partial results combine in any grouping.
#[inline]
fn bit_combine(kind: AggKind, acc: Option<i64>, n: i64) -> i64 {
    match (acc, kind) {
        (None, _) => n,
        (Some(a), AggKind::BitAnd) => a & n,
        (Some(a), AggKind::BitOr) => a | n,
        (Some(a), _) => a ^ n,
    }
}

/// A float result; non-finite (an overflowing SUM) is null, as JSON has no
/// representation for it.
fn float_value(f: f64) -> Value {
    serde_json::Number::from_f64(f)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fold(function: &str, values: &[Value]) -> Value {
        let mut acc = AggregateAccumulator::new(function, true).unwrap();
        for (i, v) in values.iter().enumerate() {
            acc.push(Some(Datum::of(Cow::Borrowed(v))), i as u64);
        }
        acc.finish(&[])
    }

    #[test]
    fn one_name_table() {
        assert_eq!(AggKind::resolve("length", true), Some(AggKind::CountRows));
        assert_eq!(AggKind::resolve("COUNT", false), Some(AggKind::CountRows));
        assert_eq!(AggKind::resolve("COUNT", true), Some(AggKind::CountNonNull));
        assert_eq!(AggKind::resolve("AVERAGE", true), Some(AggKind::Avg));
        assert_eq!(AggKind::resolve("MINIMUM", true), Some(AggKind::Min));
        assert_eq!(AggKind::resolve("MAXIMUM", true), Some(AggKind::Max));
        assert_eq!(AggKind::resolve("UNIQUE", true), Some(AggKind::Unique));
        assert_eq!(AggKind::resolve("NOPE", true), None);
        assert!(AggregateAccumulator::new("NOPE", true).is_err());
    }

    #[test]
    fn length_counts_rows_and_unique_is_an_array() {
        let vals = [json!(1), json!(1.0), json!(null), json!("a")];
        assert_eq!(fold("LENGTH", &vals), json!(4));
        assert_eq!(fold("COUNT", &vals), json!(3));
        assert_eq!(fold("UNIQUE", &vals), json!([1, null, "a"]));
        assert_eq!(fold("COUNT_DISTINCT", &vals), json!(3));
        assert_eq!(
            fold("SORTED_UNIQUE", &[json!(3), json!(1), json!(3), json!(2)]),
            json!([1, 2, 3])
        );
    }

    #[test]
    fn min_max_use_the_aql_order() {
        let vals = [json!("b"), json!(5), json!(null), json!("a")];
        assert_eq!(fold("MIN", &vals), json!(5));
        assert_eq!(fold("MAX", &vals), json!("b"));
    }

    #[test]
    fn statistics() {
        let vals: Vec<Value> = [1, 2, 3, 4, 5].iter().map(|n| json!(n)).collect();
        assert_eq!(fold("VARIANCE", &vals), json!(2.0));
        assert_eq!(fold("VARIANCE_SAMPLE", &vals), json!(2.5));
        assert_eq!(fold("STDDEV_POPULATION", &vals), json!(2f64.sqrt()));
        assert_eq!(fold("MEDIAN", &vals), json!(3.0));
        assert_eq!(fold("VARIANCE", &[json!(7)]), json!(0.0));
        assert_eq!(fold("STDDEV_SAMPLE", &[json!(7)]), Value::Null);
        assert_eq!(fold("MEDIAN", &[]), Value::Null);
        assert_eq!(fold("AVERAGE", &vals), json!(3.0));
    }

    #[test]
    fn dec_sum_merges_and_travels_exactly() {
        use serde_json::json;
        let push = |acc: &mut AggregateAccumulator, v: Value| {
            acc.push(Some(Datum::of(std::borrow::Cow::Owned(v))), 0);
        };
        let mut a = AggregateAccumulator::new("DEC_SUM", true).unwrap();
        let mut b = AggregateAccumulator::new("DEC_SUM", true).unwrap();
        push(&mut a, json!("0.10"));
        push(&mut a, json!("0.20"));
        push(&mut b, json!("19.90"));
        // What a shard sends, read back on the node that merges.
        let b = AggregateAccumulator::from_state(b.to_state().unwrap());
        a.merge(b);
        assert!(a.failure().is_none());
        assert_eq!(a.finish(&[]), json!("20.20"));
        // A bad value on one side fails the merged result.
        let mut c = AggregateAccumulator::new("DEC_SUM", true).unwrap();
        let mut d = AggregateAccumulator::new("DEC_SUM", true).unwrap();
        push(&mut c, json!("1"));
        push(&mut d, json!("x"));
        c.merge(AggregateAccumulator::from_state(d.to_state().unwrap()));
        assert!(c
            .failure()
            .is_some_and(|w| w.contains("'x' is not a decimal")));
    }

    #[test]
    fn bit_aggregates() {
        let vals = [json!(12), json!(10.0), json!(null)];
        assert_eq!(fold("BIT_AND", &vals), json!(8));
        assert_eq!(fold("BIT_OR", &vals), json!(14));
        assert_eq!(fold("BIT_XOR", &vals), json!(6));
        assert_eq!(fold("BIT_OR", &[json!(1), json!("x")]), Value::Null);
        assert_eq!(fold("BIT_AND", &[]), Value::Null);
    }

    fn fold_with(function: &str, values: &[Value], options: &[Value]) -> Value {
        let mut acc = AggregateAccumulator::new(function, true).unwrap();
        for (i, v) in values.iter().enumerate() {
            acc.push(Some(Datum::of(Cow::Borrowed(v))), i as u64);
        }
        assert!(acc.failure().is_none(), "{:?}", acc.failure());
        acc.finish(options)
    }

    #[test]
    fn decimal_extremes_and_averages() {
        let vals = [json!("9.00"), json!("100.00"), json!(null), json!("100.0")];
        assert_eq!(fold("DEC_MIN", &vals), json!("9.00"));
        // Of equal decimals, the first row's.
        assert_eq!(fold("DEC_MAX", &vals), json!("100.00"));
        // MIN on the text would say "100.00".
        assert_eq!(fold("MIN", &vals), json!("100.0"));
        assert_eq!(
            fold("DEC_AVG", &vals),
            json!("69.666666666666666666666666667")
        );
        assert_eq!(fold_with("DEC_AVG", &vals, &[json!(2)]), json!("69.67"));
        assert_eq!(
            fold("DEC_AVG", &[json!("1.50"), json!("2.50")]),
            json!("2.00")
        );
        assert_eq!(fold("DEC_AVG", &[]), Value::Null);
        // Merged from parts, and from what shards send, the same.
        let push = |acc: &mut AggregateAccumulator, v: Value, at: u64| {
            acc.push(Some(Datum::of(Cow::Owned(v))), at);
        };
        for function in ["DEC_MIN", "DEC_MAX", "DEC_AVG"] {
            let mut a = AggregateAccumulator::new(function, true).unwrap();
            let mut b = AggregateAccumulator::new(function, true).unwrap();
            push(&mut a, json!("9.00"), 0);
            push(&mut b, json!("100.00"), 1);
            push(&mut a, json!("100.0"), 2);
            a.merge(AggregateAccumulator::from_state(b.to_state().unwrap()));
            assert_eq!(a.finish(&[]), fold(function, &vals), "{function}");
        }
        // A value that is not a decimal fails the query.
        let mut bad = AggregateAccumulator::new("DEC_MAX", true).unwrap();
        push(&mut bad, json!(1.5), 0);
        assert!(bad.failure().is_some_and(|w| w.contains("float")));
    }

    #[test]
    fn dec_sum_if_percentiles_and_object_agg() {
        let pairs = [
            json!(["10.10", true]),
            json!(["5", false]),
            json!(["0.90", 1]),
        ];
        assert_eq!(fold("DEC_SUM_IF", &pairs), json!("11.00"));
        let nums: Vec<Value> = (1..=100).map(|n| json!(n)).collect();
        assert_eq!(
            fold_with("PERCENTILES", &nums, &[json!([50, 95, 99])]),
            json!([50.0, 95.0, 99.0])
        );
        let entries = [
            json!(["fr", 1]),
            json!([null, 2]),
            json!(["de", 3]),
            json!(["fr", 4]),
            json!([7, "seven"]),
        ];
        assert_eq!(
            fold("OBJECT_AGG", &entries),
            json!({"fr": 4, "de": 3, "7": "seven"})
        );
        // Merged out of order, the latest row still wins.
        let mut a = AggregateAccumulator::new("OBJECT_AGG", true).unwrap();
        let mut b = AggregateAccumulator::new("OBJECT_AGG", true).unwrap();
        a.push(Some(Datum::of(Cow::Owned(json!(["k", "late"])))), 5);
        b.push(Some(Datum::of(Cow::Owned(json!(["k", "early"])))), 1);
        a.merge(b);
        assert_eq!(a.finish(&[]), json!({"k": "late"}));
        assert!(AggregateAccumulator::check_options("DEC_AVG", &[json!(29)]).is_err());
        assert!(AggregateAccumulator::check_options("PERCENTILES", &[json!(50)]).is_err());
    }

    /// Card #1176: a group folded in parts and merged, in any order and
    /// through the state a shard sends, gives what one pass gives. The
    /// parallel scans, the column paths and the sharded COLLECT all rely on
    /// it, for every aggregate `mergeable` names.
    mod merge_laws {
        use super::*;
        use proptest::prelude::*;

        /// Each function with the rows it is fed: plain values, `[v, by]`
        /// or `[v, cond]` pairs, decimals as text, and its options.
        fn cases() -> Vec<(&'static str, &'static str, Vec<Value>)> {
            let p = |v: Value| vec![v];
            vec![
                ("COUNT", "any", vec![]),
                ("SUM", "num", vec![]),
                ("AVG", "num", vec![]),
                ("MIN", "any", vec![]),
                ("MAX", "any", vec![]),
                ("COUNT_DISTINCT", "any", vec![]),
                ("VARIANCE", "num", vec![]),
                ("VARIANCE_SAMPLE", "num", vec![]),
                ("STDDEV", "num", vec![]),
                ("STDDEV_SAMPLE", "num", vec![]),
                ("UNIQUE", "any", vec![]),
                ("SORTED_UNIQUE", "any", vec![]),
                ("COLLECT_LIST", "any", vec![]),
                ("MEDIAN", "num", vec![]),
                ("PERCENTILE", "num", p(json!(90))),
                ("PERCENTILES", "num", p(json!([10, 50, 99]))),
                ("APPROX_COUNT_DISTINCT", "any", vec![]),
                ("APPROX_PERCENTILE", "num", p(json!(50))),
                ("APPROX_PERCENTILES", "num", p(json!([5, 50, 95]))),
                ("BIT_AND", "int", vec![]),
                ("BIT_OR", "int", vec![]),
                ("BIT_XOR", "int", vec![]),
                ("ARG_MIN", "pair", vec![]),
                ("ARG_MAX", "pair", vec![]),
                ("COUNT_IF", "any", vec![]),
                ("SUM_IF", "pair", vec![]),
                ("AVG_IF", "pair", vec![]),
                ("MIN_IF", "pair", vec![]),
                ("MAX_IF", "pair", vec![]),
                ("COUNT_DISTINCT_IF", "pair", vec![]),
                ("ANY_VALUE", "any", vec![]),
                ("FIRST", "any", vec![]),
                ("LAST", "any", vec![]),
                ("BOOL_AND", "any", vec![]),
                ("BOOL_OR", "any", vec![]),
                ("STRING_AGG", "any", vec![]),
                ("DEC_SUM", "dec", vec![]),
                ("DEC_SUM_IF", "decpair", vec![]),
                ("DEC_MIN", "dec", vec![]),
                ("DEC_MAX", "dec", vec![]),
                ("DEC_AVG", "dec", vec![]),
                ("OBJECT_AGG", "entry", vec![]),
                ("CORR", "nums", vec![]),
                ("COVAR_POP", "nums", vec![]),
                ("COVAR_SAMP", "nums", vec![]),
                ("REGR_SLOPE", "nums", vec![]),
                ("REGR_INTERCEPT", "nums", vec![]),
                ("REGR_R2", "nums", vec![]),
                ("VECTOR_AVG", "vector", vec![]),
            ]
        }

        fn scalar() -> impl Strategy<Value = Value> {
            prop_oneof![
                Just(Value::Null),
                any::<bool>().prop_map(Value::Bool),
                (-50i64..50).prop_map(Value::from),
                (-1e3f64..1e3).prop_map(|f| json!(f)),
                "[a-d]{0,2}".prop_map(Value::String),
            ]
        }

        fn number() -> impl Strategy<Value = Value> {
            prop_oneof![
                1 => Just(Value::Null),
                4 => (-50i64..50).prop_map(Value::from),
                4 => (-1e3f64..1e3).prop_map(|f| json!(f)),
            ]
        }

        fn decimal() -> impl Strategy<Value = Value> {
            prop_oneof![
                1 => Just(Value::Null),
                6 => (-100_000i64..100_000, 0u32..4)
                    .prop_map(|(m, s)| json!(rust_decimal::Decimal::new(m, s).to_string())),
            ]
        }

        fn row(shape: &'static str) -> BoxedStrategy<Value> {
            match shape {
                "any" => scalar().boxed(),
                "num" => number().boxed(),
                "int" => prop_oneof![Just(Value::Null), (0i64..64).prop_map(Value::from)].boxed(),
                "pair" => (number(), scalar())
                    .prop_map(|(a, b)| json!([a, b]))
                    .boxed(),
                "dec" => decimal().boxed(),
                "decpair" => (decimal(), scalar())
                    .prop_map(|(a, b)| json!([a, b]))
                    .boxed(),
                "entry" => ("[a-c]{1}", scalar())
                    .prop_map(|(k, v)| json!([k, v]))
                    .boxed(),
                "nums" => (number(), number())
                    .prop_map(|(y, x)| json!([y, x]))
                    .boxed(),
                // Mostly of one dimension; now and then another, or not a
                // vector, which fails the same way however it is folded.
                "vector" => prop_oneof![
                    2 => Just(Value::Null),
                    20 => prop::collection::vec(-1e3f64..1e3, 3).prop_map(|v| json!(v)),
                    1 => prop::collection::vec(-1e3f64..1e3, 0..5).prop_map(|v| json!(v)),
                    1 => scalar(),
                ]
                .boxed(),
                _ => unreachable!(),
            }
        }

        fn fresh(function: &str) -> AggregateAccumulator {
            AggregateAccumulator::new(function, true).unwrap()
        }

        fn fold_part(function: &str, rows: &[Value], first: u64) -> AggregateAccumulator {
            let mut acc = fresh(function);
            for (i, v) in rows.iter().enumerate() {
                acc.push(Some(Datum::of(Cow::Borrowed(v))), first + i as u64);
            }
            acc
        }

        /// What a shard does with its part: the state, MessagePack as on
        /// the wire, read back.
        fn through_the_wire(acc: AggregateAccumulator, kind: AggKind) -> AggregateAccumulator {
            if !AggregateAccumulator::sent_by_shards(kind) {
                return acc;
            }
            let state = acc.to_state().expect("a state for a kind shards send");
            let bytes = rmp_serde::to_vec(&state).unwrap();
            AggregateAccumulator::from_state(rmp_serde::from_slice(&bytes).unwrap())
        }

        /// Equal, or for floats equal to the last few bits: VARIANCE and
        /// STDDEV combine their moments in another order when merged.
        fn same(a: &Value, b: &Value) -> bool {
            match (a, b) {
                (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
                    (Some(x), Some(y)) => x == y || (x - y).abs() <= 1e-9 * x.abs().max(y.abs()),
                    _ => x == y,
                },
                (Value::Array(x), Value::Array(y)) => {
                    x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q))
                }
                _ => a == b,
            }
        }

        fn law(
            function: &str,
            options: &[Value],
            rows: &[Value],
            cuts: &[prop::sample::Index],
            reversed: bool,
        ) -> Result<(), TestCaseError> {
            let kind = AggKind::resolve(function, true).unwrap();
            // Only kinds a fold of this COLLECT may be merged with: a
            // parallel COLLECT (`CollectFold::mergeable`) and the shards
            // (`through_the_wire`) merge no other.
            prop_assume!(AggregateAccumulator::mergeable(kind));
            let one = fold_part(function, rows, 0);
            let one_failure = one.failure().map(str::to_string);

            let mut at: Vec<usize> = cuts.iter().map(|c| c.index(rows.len() + 1)).collect();
            at.push(0);
            at.push(rows.len());
            at.sort_unstable();
            let mut parts: Vec<AggregateAccumulator> = at
                .windows(2)
                .map(|w| {
                    through_the_wire(fold_part(function, &rows[w[0]..w[1]], w[0] as u64), kind)
                })
                .collect();
            if reversed {
                parts.reverse();
            }
            let mut merged = parts.remove(0);
            for p in parts {
                merged.merge(p);
            }
            prop_assert_eq!(
                merged.failure().map(str::to_string),
                one_failure.clone(),
                "{} failure",
                function
            );
            if one_failure.is_none() {
                let (want, got) = (one.finish(options), merged.finish(options));
                prop_assert!(
                    same(&want, &got),
                    "{}: one pass {} but merged {} (rows {:?}, cuts at {:?}, reversed {})",
                    function,
                    want,
                    got,
                    rows,
                    at,
                    reversed
                );
            }
            Ok(())
        }

        fn case() -> impl Strategy<Value = (usize, Vec<Value>, Vec<prop::sample::Index>, bool)> {
            (0..cases().len()).prop_flat_map(|i| {
                let shape = cases()[i].1;
                (
                    Just(i),
                    prop::collection::vec(row(shape), 0..40),
                    prop::collection::vec(any::<prop::sample::Index>(), 0..4),
                    any::<bool>(),
                )
            })
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(2048))]
            #[test]
            fn merged_parts_give_what_one_pass_gives((i, rows, cuts, reversed) in case()) {
                let (function, _, options) = &cases()[i];
                law(function, options, &rows, &cuts, reversed)?;
            }
        }
    }
}

/// What a shard sends of each aggregate ([`AccState`], MessagePack as on
/// the wire) against golden bytes (card #1185): the variants are told
/// apart by position, so a variant added in the middle would make every
/// node of the previous version read the wrong aggregate.
#[cfg(test)]
mod golden {
    use super::*;
    use serde_json::json;

    /// Every aggregate whose state shards send, with the values it folds.
    fn states() -> Vec<(&'static str, AccState)> {
        let plain = [json!(3), json!(-1.5), json!(null), json!(7)];
        let pairs = [json!([3, "a"]), json!([9, "b"]), json!([null, "c"])];
        let conds = [json!([true, 3]), json!([false, 9]), json!([true, 4])];
        let bools = [json!(true), json!(false), json!(null)];
        let decs = [json!("1.10"), json!("-0.05"), json!("2")];
        let cases: Vec<(&str, &[Value])> = vec![
            ("COUNT", &plain),
            ("LENGTH", &plain),
            ("SUM", &plain),
            ("AVG", &plain),
            ("MIN", &plain),
            ("MAX", &plain),
            ("ARG_MAX", &pairs),
            ("MIN_BY", &pairs),
            ("SUM_IF", &conds),
            ("COUNT_IF", &conds),
            ("FIRST", &plain),
            ("LAST", &plain),
            ("ANY_VALUE", &plain),
            ("BOOL_AND", &bools),
            ("BOOL_OR", &bools),
            ("DEC_SUM", &decs),
            ("DEC_MAX", &decs),
            ("DEC_AVG", &decs),
            ("APPROX_PERCENTILE", &plain),
        ];
        let mut out = Vec::new();
        for (name, values) in cases {
            let Ok(mut acc) = AggregateAccumulator::new(name, true) else {
                continue;
            };
            for (i, v) in values.iter().enumerate() {
                acc.push(Some(Datum::of(Cow::Borrowed(v))), i as u64);
            }
            if let Some(state) = acc.to_state() {
                out.push((name, state));
            }
        }
        out
    }

    #[test]
    fn shard_aggregate_states_keep_their_bytes() {
        let states = states();
        // Each variant at least once, or a new one has no golden bytes.
        let names: std::collections::HashSet<&str> = states
            .iter()
            .map(|(_, s)| match s {
                AccState::CountRows(_) => "CountRows",
                AccState::CountNonNull(_) => "CountNonNull",
                AccState::Sum(_) => "Sum",
                AccState::Avg { .. } => "Avg",
                AccState::Min(_) => "Min",
                AccState::Max(_) => "Max",
                AccState::ArgBest { .. } => "ArgBest",
                AccState::If { .. } => "If",
                AccState::Pick { .. } => "Pick",
                AccState::Bool { .. } => "Bool",
                AccState::DecSum { .. } => "DecSum",
                AccState::DecBest { .. } => "DecBest",
                AccState::DecAvg { .. } => "DecAvg",
                AccState::Quantiles { .. } => "Quantiles",
            })
            .collect();
        assert_eq!(names.len(), 14, "a variant has no case: {names:?}");

        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
        let encoded: Vec<(&str, Vec<u8>)> = states
            .iter()
            .map(|(name, s)| (*name, rmp_serde::to_vec(s).unwrap()))
            .collect();
        let all = rmp_serde::to_vec(&states.iter().map(|(_, s)| s).collect::<Vec<_>>()).unwrap();
        let golden = solidb_types::golden::check(&dir, "shard_aggregate_states", &all);
        // The golden bytes still decode, to the states encoded now.
        let read: Vec<AccState> = rmp_serde::from_slice(&golden).unwrap();
        for ((name, now), old) in encoded.iter().zip(&read) {
            assert_eq!(&rmp_serde::to_vec(old).unwrap(), now, "{name}");
        }
    }

    /// A slice of column values folds to what pushing its values one at a
    /// time does: integers, floats, both mixed, or known by their exact sum
    /// and extremes (card #1188: 45 survivors of the mutation pass were in
    /// `push_slice`, which only the columnar paths reach).
    mod slice_laws {
        use super::*;
        use proptest::prelude::*;

        const KINDS: [(&str, bool); 6] = [
            ("COUNT", false),
            ("COUNT", true),
            ("SUM", true),
            ("AVG", true),
            ("MIN", true),
            ("MAX", true),
        ];

        fn one_by_one(function: &str, with_argument: bool, values: &[Value]) -> (Value, usize) {
            let mut acc = AggregateAccumulator::new(function, with_argument).unwrap();
            let mut retained = 0;
            for (i, v) in values.iter().enumerate() {
                if acc.push(Some(Datum::of(Cow::Borrowed(v))), i as u64) {
                    retained += 1;
                }
            }
            (acc.finish(&[]), retained)
        }

        fn sliced(
            function: &str,
            with_argument: bool,
            rows: usize,
            slice: &Slice<'_>,
        ) -> (Value, usize) {
            let mut acc = AggregateAccumulator::new(function, with_argument).unwrap();
            let kind = AggKind::resolve(function, with_argument).unwrap();
            assert!(AggregateAccumulator::takes_slices(kind), "{function}");
            let retained = acc.push_slice(rows, Some(slice), 0);
            (acc.finish(&[]), retained)
        }

        fn check(values: &[Value], slice: &Slice<'_>) -> Result<(), TestCaseError> {
            for (function, with_argument) in KINDS {
                let want = one_by_one(function, with_argument, values);
                let got = sliced(function, with_argument, values.len(), slice);
                prop_assert_eq!(
                    &got.0,
                    &want.0,
                    "{}({}) over {:?}",
                    function,
                    with_argument,
                    values
                );
                prop_assert_eq!(got.1, want.1, "{} retained", function);
            }
            Ok(())
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(512))]

            #[test]
            fn an_integer_slice_folds_as_its_values(xs in prop::collection::vec(-1_000_000i64..1_000_000, 0..30)) {
                let values: Vec<Value> = xs.iter().map(|x| json!(x)).collect();
                check(&values, &Slice::Int(&xs))?;
                // The same numbers known by their exact sum and extremes.
                let mut sum = ExactSum::default();
                xs.iter().for_each(|x| sum.add_i64(*x));
                let min = xs.iter().min().map(|x| serde_json::Number::from(*x));
                let max = xs.iter().max().map(|x| serde_json::Number::from(*x));
                check(&values, &Slice::Total { sum: &sum, min, max })?;
            }

            #[test]
            fn a_float_slice_folds_as_its_values(xs in prop::collection::vec(-1e6f64..1e6, 0..30)) {
                let values: Vec<Value> = xs.iter().map(|x| json!(x)).collect();
                check(&values, &Slice::Float(&xs))?;
            }

            #[test]
            fn a_mixed_slice_folds_as_its_values(
                xs in prop::collection::vec((-1000i64..1000, any::<bool>(), 0u8..10), 0..30)
            ) {
                // An integer, or a float with a fraction.
                let floats: Vec<f64> = xs
                    .iter()
                    .map(|(i, int, f)| if *int { *i as f64 } else { *i as f64 + f64::from(*f) / 10.0 + 0.05 })
                    .collect();
                let ints: Vec<bool> = xs.iter().map(|(_, int, _)| *int).collect();
                let values: Vec<Value> = floats
                    .iter()
                    .zip(&ints)
                    .map(|(x, int)| if *int { json!(*x as i64) } else { json!(x) })
                    .collect();
                check(&values, &Slice::Mixed(&floats, &ints))?;
            }
        }
    }
}

/// The column store answers an ungrouped `COLLECT AGGREGATE` with what the
/// rows answer (card #1188: 37 survivors of the mutation pass were in
/// `try_columnar_aggregation`, reached by the integration harnesses only).
#[cfg(test)]
mod column_store {
    use super::*;
    use serde_json::json;

    /// The same JSON: an integer is not a float of the same value, and a
    /// float must agree to the last bit (the fast path is only worth its
    /// keep if no query can tell it was taken).
    fn close(a: &Value, b: &Value) -> bool {
        a == b
    }

    #[test]
    fn the_column_store_answers_what_the_rows_answer() {
        let dir = tempfile::TempDir::new().unwrap();
        let engine = crate::storage::StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        engine.initialize().unwrap();
        engine.create_database("d".to_string()).unwrap();
        let db = engine.get_database("d").unwrap();
        db.create_columnar(
            "cols".to_string(),
            vec![
                json!({"name": "g", "data_type": "string", "nullable": true}),
                json!({"name": "i", "data_type": "int64", "nullable": true}),
                json!({"name": "f", "data_type": "float64", "nullable": true}),
                json!({"name": "k", "data_type": "string", "nullable": false}),
                json!({"name": "n", "data_type": "int64", "nullable": false}),
                // Tenths: a float sum rounds them, an exact one does not.
                json!({"name": "x", "data_type": "float64", "nullable": false}),
            ],
        )
        .unwrap();
        db.create_collection("rows".to_string(), None).unwrap();
        let rows: Vec<Value> = (0..200i64)
            .map(|n| {
                json!({
                    "g": if n % 7 == 0 { Value::Null } else { json!(format!("g{}", n % 5)) },
                    "i": if n % 11 == 0 { Value::Null } else { json!((n * 37) % 101 - 50) },
                    "f": if n % 13 == 0 { Value::Null } else { json!((n as f64) * 0.75 - 40.0) },
                    "k": format!("k{}", n % 9),
                    "n": n % 17,
                    "x": (n as f64) * 0.1,
                })
            })
            .collect();
        let run = |q: &str, vars: Option<Value>| -> Vec<Value> {
            let mut vars_map = std::collections::HashMap::new();
            if let Some(v) = vars {
                vars_map.insert("rows".to_string(), v);
            }
            let executor =
                QueryExecutor::with_database_and_bind_vars(&engine, "d".to_string(), vars_map);
            executor
                .execute(&crate::sdbql::parser::parse(q).unwrap())
                .unwrap()
        };
        run("FOR r IN @rows INSERT r INTO cols", Some(json!(rows)));
        run("FOR r IN @rows INSERT r INTO rows", Some(json!(rows)));

        let aggregates = [
            "SUM(c.i)",
            "SUM(c.f)",
            "AVG(c.i)",
            "AVG(c.f)",
            "MIN(c.i)",
            "MAX(c.i)",
            "MIN(c.f)",
            "MAX(c.f)",
            "MIN(c.g)",
            "MAX(c.g)",
            "COUNT(c.i)",
            "COUNT(c.g)",
            "COUNT()",
            "COUNT_DISTINCT(c.g)",
            "VARIANCE(c.f)",
            "STDDEV(c.i)",
            "MEDIAN(c.f)",
            "PERCENTILE(c.i, 90)",
            "COUNT(c.k)",
            "COUNT_DISTINCT(c.k)",
            "COUNT_DISTINCT(c.n)",
            "SUM(c.n)",
            "SUM(c.x)",
            "AVG(c.x)",
        ];
        let mut asked = 0;
        for agg in aggregates {
            let q = |coll: &str| format!("FOR c IN {coll} COLLECT AGGREGATE v = {agg} RETURN v");
            let want = run(&q("rows"), None);
            let executor = QueryExecutor::with_database(&engine, "d".to_string());
            let query = crate::sdbql::parser::parse(&q("cols")).unwrap();
            let Some(got) = executor
                .try_columnar_aggregation(&query, &Context::default())
                .unwrap()
            else {
                // Left to the row path: it must still agree.
                let got = run(&q("cols"), None);
                assert!(
                    close(&got[0], &want[0]),
                    "{agg}: rows {want:?}, columns {got:?}"
                );
                continue;
            };
            asked += 1;
            assert_eq!(got.len(), 1, "{agg}");
            assert!(
                close(&got[0], &want[0]),
                "{agg}: rows {want:?}, column store {got:?}"
            );
        }
        // SUM and AVG of every numeric column, COUNT(), COUNT and
        // COUNT_DISTINCT of the columns without nulls, MIN and MAX of the
        // float one; the rest is the row path's.
        assert_eq!(
            asked, 13,
            "the column store answered {asked} of the aggregates"
        );

        // Shapes the column store must leave to the rows: each is a
        // condition of `try_columnar_aggregation` (card #1188).
        let declined = [
            "FOR c IN cols COLLECT g = c.g AGGREGATE v = SUM(c.i) RETURN [g, v]",
            "FOR c IN cols COLLECT AGGREGATE v = SUM(c.i) INTO members RETURN v",
            "FOR c IN cols COLLECT WITH COUNT INTO n RETURN n",
            "FOR c IN cols COLLECT AGGREGATE v = SUM(c) RETURN v",
            "FOR c IN cols FOR d IN cols COLLECT AGGREGATE v = SUM(d.i) RETURN v",
            "FOR c IN [1, 2] COLLECT AGGREGATE v = SUM(c) RETURN v",
            "FOR c IN cols FILTER c.i > 0 COLLECT AGGREGATE v = SUM(c.i) RETURN v",
            "FOR c IN rows COLLECT AGGREGATE v = SUM(c.i) RETURN v",
            "FOR c IN cols COLLECT AGGREGATE v = NO_SUCH_AGGREGATE(c.i) RETURN v",
            "FOR c IN cols COLLECT AGGREGATE v = MIN(c.i) RETURN v",
            "FOR c IN cols COLLECT AGGREGATE v = COUNT(c.i) RETURN v",
            "FOR c IN cols COLLECT AGGREGATE v = SUM(c.nope) RETURN v",
        ];
        for q in declined {
            let executor = QueryExecutor::with_database(&engine, "d".to_string());
            let Ok(query) = crate::sdbql::parser::parse(q) else {
                continue;
            };
            assert!(
                executor
                    .try_columnar_aggregation(&query, &Context::default())
                    .unwrap_or(None)
                    .is_none(),
                "the column store answered {q}"
            );
        }
        // A variable bound under the collection's name is not the collection.
        let executor = QueryExecutor::with_database(&engine, "d".to_string());
        let query =
            crate::sdbql::parser::parse("FOR c IN cols COLLECT AGGREGATE v = COUNT() RETURN v")
                .unwrap();
        let mut bound = Context::default();
        bound.insert("cols".to_string(), json!([1, 2, 3]));
        assert!(executor
            .try_columnar_aggregation(&query, &bound)
            .unwrap()
            .is_none());
        assert!(executor
            .try_columnar_aggregation(&query, &Context::default())
            .unwrap()
            .is_some());
    }
}

/// Ordered aggregates, STRING_AGG's options, the checks of an aggregate's
/// options and medians over another aggregate's numbers, run through SDBQL
/// on literal rows (card #1188: survivors of the mutation pass, tested
/// only through the integration harnesses).
#[cfg(test)]
mod finishes {
    use super::*;
    use serde_json::json;

    fn query(q: &str) -> DbResult<Value> {
        let dir = tempfile::TempDir::new().unwrap();
        let engine = crate::storage::StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        let executor = QueryExecutor::new(&engine);
        let parsed = crate::sdbql::parser::parse(q)?;
        executor.execute(&parsed).map(|mut rows| rows.remove(0))
    }

    #[test]
    fn ordered_aggregates_sort_and_cut() {
        let rows =
            r#"[{n: 3, g: "b"}, {n: 1, g: "a"}, {n: 2, g: "b"}, {n: 5, g: "a"}, {n: 4, g: null}]"#;
        let agg = |a: &str| {
            query(&format!(
                "FOR r IN {rows} COLLECT AGGREGATE v = {a} RETURN v"
            ))
            .unwrap()
        };
        assert_eq!(agg("ARRAY_AGG(r.n ORDER BY r.n)"), json!([1, 2, 3, 4, 5]));
        assert_eq!(
            agg("ARRAY_AGG(r.n ORDER BY r.n DESC)"),
            json!([5, 4, 3, 2, 1])
        );
        assert_eq!(
            agg("ARRAY_AGG(r.n ORDER BY r.n DESC LIMIT 2)"),
            json!([5, 4])
        );
        assert_eq!(
            agg("ARRAY_AGG(r.n ORDER BY r.g, r.n DESC)"),
            json!([4, 5, 1, 3, 2])
        );
        // Equal keys keep the rows' order.
        assert_eq!(agg("ARRAY_AGG(r.n ORDER BY r.g)"), json!([4, 1, 5, 3, 2]));
        // STRING_AGG skips nulls; an empty one is null.
        assert_eq!(
            agg("STRING_AGG(r.g, '-' ORDER BY r.n DESC)"),
            json!("a-b-b-a")
        );
        assert_eq!(
            query("FOR r IN [] COLLECT AGGREGATE v = ARRAY_AGG(r ORDER BY r) RETURN v").unwrap(),
            json!([])
        );
        assert_eq!(
            query("FOR r IN [null] COLLECT AGGREGATE v = STRING_AGG(r, ',' ORDER BY r) RETURN v")
                .unwrap(),
            Value::Null
        );
        // Enough rows that the list is cut while it is filled (2 x 3 + 64).
        assert_eq!(
            query("FOR i IN 1..500 COLLECT AGGREGATE v = ARRAY_AGG(i ORDER BY i DESC LIMIT 3) RETURN v")
                .unwrap(),
            json!([500, 499, 498])
        );
        assert_eq!(
            query("FOR i IN 1..500 COLLECT AGGREGATE v = ARRAY_AGG(i ORDER BY i LIMIT 3) RETURN v")
                .unwrap(),
            json!([1, 2, 3])
        );
    }

    #[test]
    fn string_agg_options() {
        let agg = |a: &str| {
            query(&format!(
                r#"FOR r IN ["x", "y", "x", null, "z"] COLLECT AGGREGATE v = {a} RETURN v"#
            ))
            .unwrap()
        };
        assert_eq!(agg("STRING_AGG(r)"), json!("x,y,x,z"));
        assert_eq!(agg("STRING_AGG(r, null)"), json!("x,y,x,z"));
        assert_eq!(agg("STRING_AGG(r, ' / ')"), json!("x / y / x / z"));
        assert_eq!(agg("STRING_AGG(r, '-', true)"), json!("x-y-z"));
        assert_eq!(agg("STRING_AGG(r, '-', false)"), json!("x-y-x-z"));
        assert_eq!(
            query("FOR r IN [null] COLLECT AGGREGATE v = STRING_AGG(r) RETURN v").unwrap(),
            Value::Null
        );
    }

    #[test]
    fn options_are_checked_once() {
        for ok in [
            "APPROX_PERCENTILE(r, 0)",
            "APPROX_PERCENTILE(r, 100)",
            "APPROX_PERCENTILES(r, [5, 95])",
            "PERCENTILES(r, [50])",
        ] {
            assert!(
                query(&format!(
                    "FOR r IN [1, 2, 3] COLLECT AGGREGATE v = {ok} RETURN v"
                ))
                .is_ok(),
                "{ok}"
            );
        }
        for bad in [
            "APPROX_PERCENTILE(r, 101)",
            "APPROX_PERCENTILE(r, -1)",
            "APPROX_PERCENTILE(r, 'x')",
            "PERCENTILES(r, 50)",
            "APPROX_PERCENTILES(r, 50)",
        ] {
            let err = query(&format!(
                "FOR r IN [1, 2, 3] COLLECT AGGREGATE v = {bad} RETURN v"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains("PERCENTILE"), "{bad}: {err}");
        }
        assert!(AggregateAccumulator::check_options("SUM", &[]).is_ok());
    }

    #[test]
    fn a_median_over_numbers_held_elsewhere() {
        let acc = |f: &str| AggregateAccumulator::new(f, true).unwrap();
        let nums = || vec![3.0, 1.0, 4.0, 2.0];
        assert_eq!(acc("MEDIAN").finish_over(&mut nums(), &[]), json!(2.5));
        assert_eq!(
            acc("PERCENTILE").finish_over(&mut nums(), &[json!(100)]),
            json!(4.0)
        );
        assert_eq!(
            acc("PERCENTILES").finish_over(&mut nums(), &[json!([0, 100])]),
            json!([1.0, 4.0])
        );
        assert_eq!(acc("SUM").finish_over(&mut nums(), &[]), Value::Null);
        // Approximate quantiles: one rank, or an array of them.
        let approx = |f: &str, options: Value| {
            query(&format!(
                "FOR r IN 1..101 COLLECT AGGREGATE v = {f}(r, {options}) RETURN v"
            ))
            .unwrap()
        };
        let one = approx("APPROX_PERCENTILE", json!(50));
        assert!((one.as_f64().unwrap() - 51.0).abs() <= 2.0, "{one}");
        let many = approx("APPROX_PERCENTILES", json!([10, 90]));
        let many = many.as_array().unwrap();
        assert_eq!(many.len(), 2);
        assert!(many[0].as_f64().unwrap() < many[1].as_f64().unwrap());
    }
}

/// Each kind of slice a column store hands an aggregate folds to what the
/// rows pushed one at a time give (card #1188: the push_slice arms the
/// first slice laws did not reach).
#[cfg(test)]
mod slice_kinds {
    use super::*;
    use serde_json::json;

    fn pushed(function: &str, values: &[Value], options: &[Value]) -> Value {
        let mut acc = AggregateAccumulator::new(function, true).unwrap();
        for (i, v) in values.iter().enumerate() {
            acc.push(Some(Datum::of(Cow::Borrowed(v))), i as u64);
        }
        acc.finish(options)
    }

    fn sliced(function: &str, rows: usize, slice: &Slice<'_>, options: &[Value]) -> (Value, usize) {
        let mut acc = AggregateAccumulator::new(function, true).unwrap();
        let retained = acc.push_slice(rows, Some(slice), 0);
        (acc.finish(options), retained)
    }

    #[test]
    fn totals_of_some_rows() {
        let numbers = [json!(4), json!(10), json!(-3)];
        let mut sum = ExactSum::default();
        [4i64, 10, -3].iter().for_each(|n| sum.add_i64(*n));
        let total = Slice::TotalOf {
            rows: 3,
            sum: &sum,
            min: Some((-3).into()),
            max: Some(10.into()),
        };
        // Seven rows pushed, three of them numbers.
        assert_eq!(sliced("COUNT", 7, &total, &[]).0, json!(3));
        assert_eq!(
            sliced("SUM", 7, &total, &[]).0,
            pushed("SUM", &numbers, &[])
        );
        assert_eq!(
            sliced("AVG", 7, &total, &[]).0,
            pushed("AVG", &numbers, &[])
        );
        assert_eq!(sliced("COUNT", 9, &Slice::OtherOf(5), &[]).0, json!(5));
        assert_eq!(sliced("COUNT", 9, &Slice::Other, &[]).0, json!(9));
    }

    #[test]
    fn distinct_values_counted_or_each() {
        let distinct = [json!("a"), json!(1), Value::Null, json!(2.5)];
        let (got, retained) = sliced("COUNT_DISTINCT", 9, &Slice::Each(&distinct), &[]);
        assert_eq!(got, pushed("COUNT_DISTINCT", &distinct, &[]));
        assert_eq!(retained, 4);
        assert_eq!(
            sliced("COUNT_DISTINCT", 9, &Slice::Counted(6), &[]).0,
            json!(6)
        );
        // Counted twice adds up.
        let mut acc = AggregateAccumulator::new("COUNT_DISTINCT", true).unwrap();
        acc.push_slice(3, Some(&Slice::Counted(2)), 0);
        acc.push_slice(3, Some(&Slice::Counted(3)), 3);
        assert_eq!(acc.finish(&[]), json!(5));
    }

    #[test]
    fn moments_numbers_sketches_and_bits() {
        let xs = [1.5f64, -2.0, 8.25, 3.0, 3.0];
        let values: Vec<Value> = xs.iter().map(|x| json!(x)).collect();
        let (mut sum, mut squares) = (ExactSum::default(), ExactSum::default());
        for x in xs {
            sum.add(x);
            squares.add_square(x);
        }
        let moments = Slice::Moments {
            rows: xs.len(),
            sum: &sum,
            squares: &squares,
        };
        for f in ["VARIANCE", "VARIANCE_SAMPLE", "STDDEV", "STDDEV_SAMPLE"] {
            assert_eq!(
                sliced(f, 7, &moments, &[]).0,
                pushed(f, &values, &[]),
                "{f}"
            );
        }
        for (f, options) in [
            ("MEDIAN", vec![]),
            ("PERCENTILE", vec![json!(75)]),
            ("PERCENTILES", vec![json!([25, 90])]),
        ] {
            let (got, retained) = sliced(f, 5, &Slice::Float(&xs), &options);
            assert_eq!(got, pushed(f, &values, &options), "{f}");
            assert_eq!(retained, xs.len(), "{f} keeps its numbers");
        }

        let words = [json!("a"), json!("b"), json!(3), json!("a")];
        let mut fed = AggregateAccumulator::new("APPROX_COUNT_DISTINCT", true).unwrap();
        for (i, v) in words.iter().enumerate() {
            fed.push(Some(Datum::of(Cow::Borrowed(v))), i as u64);
        }
        let AggregateAccumulator::ApproxDistinct(sketch) = &fed else {
            panic!("an approximate distinct count holds a sketch");
        };
        let sketch = sketch.clone();
        assert_eq!(
            sliced("APPROX_COUNT_DISTINCT", 4, &Slice::Sketch(&sketch), &[]).0,
            pushed("APPROX_COUNT_DISTINCT", &words, &[])
        );

        let ints = [json!(12), json!(10), json!(14)];
        for (f, kind) in [
            ("BIT_AND", AggKind::BitAnd),
            ("BIT_OR", AggKind::BitOr),
            ("BIT_XOR", AggKind::BitXor),
        ] {
            let acc = [12i64, 10, 14]
                .iter()
                .fold(None, |acc, n| Some(bit_combine(kind, acc, *n)));
            let bits = Slice::Bits {
                acc,
                invalid: false,
            };
            assert_eq!(sliced(f, 3, &bits, &[]).0, pushed(f, &ints, &[]), "{f}");
            let bad = Slice::Bits { acc, invalid: true };
            let mut with_float = ints.to_vec();
            with_float.push(json!(1.5));
            assert_eq!(
                sliced(f, 4, &bad, &[]).0,
                pushed(f, &with_float, &[]),
                "{f} with a float"
            );
        }
    }
}

/// Merging two partial results keeps what one fold over the rows keeps,
/// down to the representation (`1` is not `1.0`) and the failure, in
/// either order; and says how many held values it dropped (card #1188:
/// the merge arms and tie-breaks the merge laws, comparing numbers as
/// floats and only mergeable kinds, let through).
#[cfg(test)]
mod merges {
    use super::*;
    use serde_json::json;

    fn fold(function: &str, rows: &[Value], first: u64) -> AggregateAccumulator {
        let mut acc = AggregateAccumulator::new(function, true).unwrap();
        for (i, v) in rows.iter().enumerate() {
            acc.push(Some(Datum::of(Cow::Borrowed(v))), first + i as u64);
        }
        acc
    }

    /// What a fold gives: its failure, or else its value (a failed query
    /// gives no value).
    fn outcome(acc: AggregateAccumulator) -> Result<Value, String> {
        match acc.failure() {
            Some(why) => Err(why.to_string()),
            None => Ok(acc.finish(&[])),
        }
    }

    /// The rows cut at `cut`, merged in the rows' order and, for the
    /// kinds a parallel COLLECT or the shards merge, in the reverse one
    /// too (ROLLUP merges its groups in their order); returns what the
    /// first merge dropped.
    fn same_as_one_fold(function: &str, rows: &[Value], cut: usize) -> usize {
        let want = outcome(fold(function, rows, 0));
        let (head, tail) = rows.split_at(cut);
        let mut forward = fold(function, head, 0);
        let dropped = forward.merge(fold(function, tail, cut as u64));
        assert_eq!(
            outcome(forward),
            want,
            "{function} merged in the rows' order"
        );
        if AggregateAccumulator::mergeable(AggKind::resolve(function, true).unwrap()) {
            let mut backward = fold(function, tail, cut as u64);
            backward.merge(fold(function, head, 0));
            assert_eq!(
                outcome(backward),
                want,
                "{function} merged in the reverse order"
            );
        }
        dropped
    }

    #[test]
    fn equal_values_keep_the_earlier_row() {
        // 1.0 and 1 compare equal; the first row's is the answer.
        same_as_one_fold("MIN", &[json!(1.0), json!(1)], 1);
        same_as_one_fold("MAX", &[json!(2.0), json!(2)], 1);
        same_as_one_fold("ARG_MIN", &[json!([1.0, 1.0]), json!([1, 1])], 1);
        same_as_one_fold("ARG_MAX", &[json!([1.0, 1.0]), json!([1, 1])], 1);
        same_as_one_fold("DEC_MIN", &[json!("1.0"), json!("1.00")], 1);
        same_as_one_fold("DEC_MAX", &[json!("1.0"), json!("1.00")], 1);
        same_as_one_fold("FIRST", &[json!("a"), json!("b")], 1);
        same_as_one_fold("LAST", &[json!("a"), json!("b")], 1);
        same_as_one_fold("ANY_VALUE", &[json!("a"), json!("b")], 1);
        // One side empty.
        same_as_one_fold("MIN", &[json!(3)], 0);
        same_as_one_fold("ARG_MAX", &[json!([3, 1])], 1);
        same_as_one_fold("FIRST", &[json!(3)], 0);
        same_as_one_fold("BOOL_AND", &[json!(true), json!(false)], 1);
        same_as_one_fold("BOOL_OR", &[json!(false), json!(true)], 1);
        same_as_one_fold("BOOL_AND", &[json!(true)], 0);
    }

    #[test]
    fn what_a_part_found_wrong_stays_found() {
        // BIT_AND over a float is refused, whichever part held it.
        for f in ["BIT_AND", "BIT_OR", "BIT_XOR"] {
            same_as_one_fold(f, &[json!(12), json!(1.5), json!(10)], 2);
            same_as_one_fold(f, &[json!(12), json!(1.5), json!(10)], 1);
        }
        // A decimal sum too large in one part fails the whole.
        let big = json!("79228162514264337593543950335");
        for f in ["DEC_SUM", "DEC_AVG"] {
            same_as_one_fold(f, &[big.clone(), json!("1"), json!("2")], 2);
            same_as_one_fold(f, &[json!("2"), big.clone(), json!("1")], 1);
            same_as_one_fold(f, &[big.clone(), big.clone()], 1);
        }
        same_as_one_fold("DEC_SUM", &[json!("x"), json!("1")], 1);
        same_as_one_fold("DEC_MIN", &[json!("1"), json!("x")], 1);
        same_as_one_fold("DEC_AVG", &[json!("1.5"), json!("2.25"), json!("3")], 1);
    }

    #[test]
    fn stored_and_owned_keys_share_the_same_distinct_index() {
        let mut keys = DistinctValues::default();
        for (datum, owned) in [
            (Datum::Str("open"), json!("open")),
            (Datum::Num(2.into()), json!(2.0)),
            (Datum::Bool(false), json!(false)),
            (Datum::Null, Value::Null),
        ] {
            assert!(keys.insert(datum));
            assert!(!keys.insert_owned(owned));
        }
        let a = 9007199254740992_u64;
        assert!(keys.insert_owned(json!(a)));
        assert!(keys.insert_owned(json!(a + 1)));
        assert!(!keys.insert_owned(json!(a as f64)));
        let mut other = keys.duplicate();
        assert!(other.insert(Datum::Str("done")));
        assert_eq!(keys.merge(other), 6);
        assert!(!keys.insert(Datum::Str("done")));
        assert_eq!(
            keys.items,
            [
                json!("open"),
                json!(2),
                json!(false),
                Value::Null,
                json!(a),
                json!(a + 1),
                json!("done")
            ]
        );
    }

    #[test]
    fn held_values_merge_and_say_what_they_drop() {
        let rows = [json!(1), json!(2), json!(2), json!(3), json!(1.0)];
        assert_eq!(same_as_one_fold("COUNT_DISTINCT", &rows, 2), 2);
        assert_eq!(same_as_one_fold("UNIQUE", &rows, 2), 2);
        assert_eq!(same_as_one_fold("SORTED_UNIQUE", &rows, 2), 2);
        assert_eq!(same_as_one_fold("COLLECT_LIST", &rows, 2), 0);
        let entries = [json!(["a", 1]), json!(["b", 2]), json!(["a", 3])];
        assert_eq!(same_as_one_fold("OBJECT_AGG", &entries, 2), 1);
        assert_eq!(same_as_one_fold("OBJECT_AGG", &entries, 1), 1);

        // Distinct values counted without being held add up.
        let mut a = AggregateAccumulator::new("COUNT_DISTINCT", true).unwrap();
        a.push_slice(3, Some(&Slice::Counted(2)), 0);
        let mut b = AggregateAccumulator::new("COUNT_DISTINCT", true).unwrap();
        b.push_slice(3, Some(&Slice::Counted(3)), 3);
        assert_eq!(a.merge(b), 0);
        assert_eq!(a.finish(&[]), json!(5));

        // A copy holds what the original holds.
        let original = fold("UNIQUE", &rows, 0);
        let AggregateAccumulator::Unique { values, .. } = &original else {
            panic!("UNIQUE holds its values");
        };
        let mut copy = values.duplicate();
        assert_eq!(copy.items, values.items);
        assert_eq!(copy.counted, values.counted);
        for value in &values.items {
            assert!(!copy.insert(Datum::of(Cow::Borrowed(value))));
        }
    }

    #[test]
    fn pairs_and_who_sends_its_state() {
        assert_eq!(
            pair_of(Datum::of(Cow::Owned(json!([1, "x"])))),
            Some((json!(1), json!("x")))
        );
        assert_eq!(pair_of(Datum::of(Cow::Owned(json!([1, 2, 3])))), None);
        assert_eq!(pair_of(Datum::of(Cow::Owned(json!([1])))), None);
        assert_eq!(pair_of(Datum::of(Cow::Owned(json!(1)))), None);
        for f in ["COUNT", "SUM", "AVG", "MIN", "MAX"] {
            let kind = AggKind::resolve(f, true).unwrap();
            assert!(AggregateAccumulator::sent_by_shards(kind), "{f}");
        }
    }

    #[test]
    fn rollup_merges_ordered_aggregates() {
        let dir = tempfile::TempDir::new().unwrap();
        let engine = crate::storage::StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        let executor = QueryExecutor::new(&engine);
        let q = r#"FOR r IN [{n: 3, g: "b"}, {n: 1, g: "a"}, {n: 2, g: "b"}, {n: 5, g: "a"}, {n: 4, g: "c"}]
                   COLLECT g = r.g ROLLUP AGGREGATE v = ARRAY_AGG(r.n ORDER BY r.n DESC LIMIT 2)
                   RETURN [g, v]"#;
        let rows = executor
            .execute(&crate::sdbql::parser::parse(q).unwrap())
            .unwrap();
        assert!(rows.contains(&json!([null, [5, 4]])), "{rows:?}");
        assert!(rows.contains(&json!(["b", [3, 2]])), "{rows:?}");
    }

    /// Rows may come out of order (a parallel scan): FIRST keeps the
    /// earliest, LAST the latest, ANY_VALUE the earliest that is not null.
    #[test]
    fn picks_go_by_the_rows_order_not_the_arrival() {
        let pushed = |f: &str, rows: &[(Value, u64)]| {
            let mut acc = AggregateAccumulator::new(f, true).unwrap();
            for (v, at) in rows {
                acc.push(Some(Datum::of(Cow::Borrowed(v))), *at);
            }
            acc.finish(&[])
        };
        let rows = [(json!("late"), 5), (json!("early"), 2), (json!("mid"), 3)];
        assert_eq!(pushed("FIRST", &rows), json!("early"));
        assert_eq!(pushed("ANY_VALUE", &rows), json!("early"));
        assert_eq!(pushed("LAST", &rows), json!("late"));
        let with_null = [(json!("x"), 4), (Value::Null, 1)];
        assert_eq!(pushed("ANY_VALUE", &with_null), json!("x"));
        assert_eq!(pushed("FIRST", &with_null), Value::Null);
    }

    /// The kinds that keep a state of their own when a column store hands
    /// them a slice.
    #[test]
    fn which_kinds_take_their_own_slice() {
        for (f, own) in [
            ("VARIANCE", true),
            ("STDDEV_SAMPLE", true),
            ("MEDIAN", true),
            ("PERCENTILES", true),
            ("BIT_XOR", true),
            ("COUNT_DISTINCT", true),
            ("APPROX_COUNT_DISTINCT", true),
            ("SUM", false),
            ("COUNT", false),
            ("MIN", false),
            ("COLLECT_LIST", false),
        ] {
            let kind = AggKind::resolve(f, true).unwrap();
            assert_eq!(AggregateAccumulator::takes_its_own(kind), own, "{f}");
        }
    }

    /// The small questions the scan paths ask of a kind or an accumulator
    /// (card #1188: each answered wrong survived the mutation pass).
    #[test]
    fn what_each_kind_says_of_itself() {
        let kind = |f: &str| AggKind::resolve(f, true).unwrap();
        for f in ["FIRST", "LAST", "ANY_VALUE", "ARG_MIN", "ARG_MAX"] {
            assert!(kind(f).follows_row_order(), "{f}");
        }
        for f in ["SUM", "MIN", "MAX", "COUNT", "MEDIAN"] {
            assert!(!kind(f).follows_row_order(), "{f}");
        }
        for f in [
            "MEDIAN",
            "COUNT_DISTINCT",
            "VARIANCE",
            "FIRST",
            "COLLECT_LIST",
        ] {
            assert!(!AggregateAccumulator::takes_slices(kind(f)), "{f}");
        }
        // Without an argument, only the kinds that need none resolve.
        assert!(AggKind::resolve("SUM", false).is_some());
        assert!(AggKind::resolve("ARG_MIN", false).is_none());
        assert!(AggKind::resolve("COUNT_IF", false).is_none());

        let mut median = fold("MEDIAN", &[json!(3), json!(1.5)], 0);
        assert!(median.holds_numbers());
        assert_eq!(
            median.numbers_mut().map(|n| n.clone()),
            Some(vec![3.0, 1.5])
        );
        for f in ["PERCENTILE", "PERCENTILES"] {
            let mut acc = fold(f, &[json!(2)], 0);
            assert!(acc.holds_numbers(), "{f}");
            assert_eq!(acc.numbers_mut().map(|n| n.len()), Some(1), "{f}");
        }
        let mut sum = fold("SUM", &[json!(3)], 0);
        assert!(!sum.holds_numbers());
        assert!(sum.numbers_mut().is_none());

        assert_eq!(AggregateAccumulator::bits(AggKind::BitAnd, Some(12), 10), 8);
        assert_eq!(AggregateAccumulator::bits(AggKind::BitOr, None, 5), 5);
        assert_eq!(AggregateAccumulator::bits(AggKind::BitXor, Some(6), 3), 5);

        assert_eq!(
            too_many_digits("DEC_AVG"),
            "DEC_AVG: the sum needs more than 28 significant digits"
        );
        // A conditional aggregate fails with what it wraps.
        let bad = fold("DEC_SUM_IF", &[json!(["not a decimal", true])], 0);
        assert!(
            bad.failure().is_some_and(|why| why.contains("DEC_SUM")),
            "{:?}",
            bad.failure()
        );
        assert!(fold("DEC_SUM_IF", &[json!(["1.5", true])], 0)
            .failure()
            .is_none());
    }
}
