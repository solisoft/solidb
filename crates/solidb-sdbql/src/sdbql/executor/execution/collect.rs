//! COLLECT (GROUP BY) execution.
//!
//! Groups are built in one pass over the incoming rows ([`CollectFold`]).
//! Each row is folded into its group's accumulators and dropped, so
//! `COLLECT ... AGGREGATE` / `WITH COUNT INTO` hold O(groups) memory however
//! many rows flow through. Only `INTO` and `COLLECT_LIST` retain per-row data,
//! because that data is the output; `INTO ... KEEP` projects each row down to
//! the kept variables *before* storing it rather than after.
//!
//! The rows come either from a materialised stage
//! ([`QueryExecutor::execute_collect`]) or straight from a collection scan,
//! one document at a time (`scan_collect`). Both feed the same fold, so the
//! two cannot disagree on a group, an aggregate or the output order.
//!
//! The previous implementation pushed a clone of every row into a per-group
//! `Vec<Context>` and evaluated the aggregates over those lists at the end.
//! The row ceiling (`SOLIDB_MAX_INTERMEDIATE_ROWS`) counted the input once,
//! but the clause held it twice, then a third time while building the `INTO`
//! arrays — a `COLLECT` at the ceiling was the query shape most likely to be
//! the one the OOM killer answered.

use std::borrow::Cow;
use std::collections::HashMap;

use serde_json::Value;

use super::super::aggregation::{AggKind, AggregateAccumulator, Slice};
use super::super::datum::{key_hash, value_key_hash, Datum, PreHashedBuild};
use super::super::types::Context;
use super::super::{compare_values, QueryExecutor};
use super::clauses::BUDGET_CHECK_INTERVAL;
use crate::error::{DbError, DbResult};
use crate::sdbql::ast::{AggregateExpr, BodyClause, CollectClause, Expression, Grouping};

/// Hidden binding on every `COLLECT` output row: the bitmask of group
/// variables that were rolled up on this row. Bit `i` set means group
/// variable `i` (declaration order) is a subtotal, not a real key.
pub(in crate::sdbql::executor) const GROUPING_MASK: &str = "\u{0}grouping";

/// Hidden binding: the group variable names, in declaration order, so
/// `GROUPING(name)` can find its bit. A leading NUL keeps both names out of
/// any identifier a query can write.
pub(in crate::sdbql::executor) const GROUP_VARS: &str = "\u{0}group_vars";

/// A typed scan can supply both fields of SUM_BY_KEY without constructing
/// an intermediate JSON array or copying the key on every row.
pub(super) enum FoldInput<'r> {
    Single(Option<Datum<'r>>),
    Group(Datum<'r>, super::typed_scan::GroupInput<'r>),
    ByKey(Datum<'r>, Datum<'r>),
}

impl<'r> From<Option<Datum<'r>>> for FoldInput<'r> {
    fn from(value: Option<Datum<'r>>) -> Self {
        Self::Single(value)
    }
}

/// One group under construction.
struct Group {
    /// The group key: one value per group variable, in declaration order —
    /// those of the group's first row (`1` and `1.0` are one group, which
    /// shows the one it met first).
    key: Vec<Value>,
    /// The ordinal of that first row.
    first: u64,
    count: i64,
    /// Projected rows for `INTO`; stays empty without one.
    members: Vec<Value>,
    aggregates: Vec<AggregateAccumulator>,
    /// Which group variables were rolled up. `0` is a detail group. Shards
    /// send details only; the coordinator's `finish` fills the other masks.
    mask: u32,
}

/// A `COLLECT` in progress: rows go in one at a time with [`Self::push`] (or
/// [`Self::push_ref`], or [`Self::push_datums`] for keys and arguments read
/// without a row), and [`Self::finish`] returns one row per group.
pub(super) struct CollectFold<'c> {
    collect: &'c CollectClause,
    // Groups are found by hashing their key values and confirmed with
    // `values_equal` — the equality `==` uses — rather than by comparing
    // JSON serialisations, which split `1` from `1.0` and cost a string
    // allocation per group variable per row. The hash is computed once per
    // row (`datum::key_hash`); the table does not hash it again.
    groups: Vec<Group>,
    index: HashMap<u64, Vec<usize>, PreHashedBuild>,
    // Per-row values still alive in `groups` (INTO members, COLLECT_LIST
    // items). Over materialised rows it never exceeds what the previous
    // stage already passed the ceiling with; over a scan it is the only
    // thing the ceiling has to bound. Either way the periodic check is also
    // what lets the deadline interrupt a long fold.
    retained: usize,
    /// The numbers a median or a percentile keeps: eight bytes each, where
    /// a retained value is a row's worth. Counted apart, and against the
    /// ceiling at [`NUMBERS_PER_ROW`] for one row.
    numbers: usize,
    /// For each aggregate, the one whose numbers it reads
    /// ([`Self::shared_numbers`]).
    shared: Vec<usize>,
    seen: usize,
    /// Ordinal of this fold's first row: rows are numbered `base + seen`.
    /// A fold over one partition of a scan starts where no earlier
    /// partition's numbers reach, so that merged folds still know which of
    /// two rows came first.
    base: u64,
    /// Whether the periodic check bounds the values held; off for a fold
    /// over one partition, whose caller bounds them across partitions.
    check_held: bool,
    /// A key whose equality may depend on the preceding ranges.
    ambiguous_key: bool,
    keep_validated: bool,
    /// Buffers for a row's key and arguments, kept between rows (emptied,
    /// they hold nothing borrowed).
    key_buf: Vec<Datum<'static>>,
    arg_buf: Vec<Option<Datum<'static>>>,
    each: Vec<usize>,
}

/// How many numbers kept for a median or a percentile count as one row
/// against the row ceiling: a number is eight bytes, the smallest value a
/// row holds several times that.
const NUMBERS_PER_ROW: usize = 8;

/// An empty buffer of `Datum<'b>` from one of `Datum<'a>`, keeping its
/// allocation: a row's key and arguments borrow from that row, so the buffer
/// cannot outlive it with its lifetime, only emptied.
fn relifetime<T, U>(mut buf: Vec<T>) -> Vec<U> {
    buf.clear();
    // Same size and alignment (one type at two lifetimes): the standard
    // library collects in place, so no allocation happens.
    buf.into_iter().map(|_| unreachable!("emptied")).collect()
}

/// What a shard sends of its fold (card #899): its groups, each with the
/// state of its aggregates.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct FoldState {
    groups: Vec<GroupState>,
    seen: usize,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct GroupState {
    key: Vec<Value>,
    first: u64,
    count: i64,
    aggregates: Vec<crate::sdbql::executor::aggregation::AccState>,
}

impl<'c> CollectFold<'c> {
    pub(super) fn new(collect: &'c CollectClause) -> Self {
        Self {
            collect,
            groups: Vec::new(),
            index: HashMap::default(),
            retained: 0,
            numbers: 0,
            shared: Self::shared_numbers(collect),
            seen: 0,
            base: 0,
            check_held: true,
            ambiguous_key: false,
            keep_validated: collect.into_var.is_none() || collect.keep_vars.is_empty(),
            key_buf: Vec::new(),
            arg_buf: Vec::new(),
            each: collect
                .aggregates
                .iter()
                .enumerate()
                .filter_map(|(i, a)| (a.function == "AGGREGATE_EACH").then_some(i))
                .collect(),
        }
    }

    /// For each aggregate, the aggregate that holds the numbers it is
    /// computed from: itself, or the first median or percentile of the
    /// same argument. `p50`, `p95` and `p99` of one expression keep its
    /// numbers once: the others are given nothing and read the first's
    /// when the fold ends.
    pub(super) fn shared_numbers(collect: &CollectClause) -> Vec<usize> {
        let numbers = |a: &AggregateExpr| {
            AggKind::resolve(&a.function, a.argument.is_some())
                .is_some_and(AggregateAccumulator::takes_numbers)
        };
        (0..collect.aggregates.len())
            .map(|i| {
                let this = &collect.aggregates[i];
                if !numbers(this) {
                    return i;
                }
                (0..i)
                    .find(|j| {
                        let other = &collect.aggregates[*j];
                        numbers(other) && other.argument == this.argument
                    })
                    .unwrap_or(i)
            })
            .collect()
    }

    /// A fold over one partition of a scan, numbering its rows from `base`,
    /// whose caller bounds the values held (across all partitions) itself.
    pub(super) fn for_partition(collect: &'c CollectClause, base: u64) -> Self {
        Self {
            base,
            check_held: false,
            ..Self::new(collect)
        }
    }

    /// Values the fold is holding: one per group, or every per-row value an
    /// `INTO` or a list aggregate keeps, whichever is more. What the row
    /// ceiling bounds.
    pub(super) fn held(&self) -> usize {
        (self.retained + self.numbers / NUMBERS_PER_ROW).max(self.groups.len())
    }

    /// Fold in one row, taking it: `INTO` stores (a projection of) it.
    pub(super) fn push(&mut self, ex: &QueryExecutor<'_>, ctx: Context) -> DbResult<()> {
        let gi = self.fold_row(ex, &ctx)?;
        if self.collect.into_var.is_some() {
            // `INTO g = expr` keeps the projection; plain `INTO g` keeps
            // the row's variables (or just the KEEP ones).
            let member = match &self.collect.into_expr {
                Some(expr) => ex.evaluate_expr_with_context(expr, &ctx)?,
                None => project_into(&self.collect.keep_vars, ctx),
            };
            self.groups[gi].members.push(member);
            self.retained += 1;
        }
        self.tick(ex)
    }

    /// Fold in one row the caller keeps (to reuse for the next one). Nothing
    /// of the row is needed once its key and aggregate arguments are read,
    /// unless there is an `INTO`, which takes a copy.
    pub(super) fn push_ref(&mut self, ex: &QueryExecutor<'_>, ctx: &Context) -> DbResult<()> {
        if self.collect.into_var.is_some() {
            return self.push(ex, ctx.clone());
        }
        self.fold_row(ex, ctx)?;
        self.tick(ex)
    }

    /// Fold in one row given as its group key and aggregate arguments, read
    /// by the caller (the typed scan): what [`Self::push_ref`] does with the
    /// values it evaluates. `ordinal` is the row's position in the input
    /// (see [`Self::next_ordinal`]). Not for a COLLECT with `INTO`.
    pub(super) fn push_datums<'r>(
        &mut self,
        ex: &QueryExecutor<'_>,
        key: &[Datum<'r>],
        args: impl Iterator<Item = impl Into<FoldInput<'r>>>,
        ordinal: u64,
    ) -> DbResult<()> {
        debug_assert!(self.collect.into_var.is_none());
        self.fold_datums(ex, key, args, ordinal)?;
        self.tick(ex)
    }

    /// Fold in `rows` rows that share the group key `key`, their
    /// aggregate arguments given as columns (`None`: no argument): what
    /// [`Self::push_datums`] does with each row, for aggregates that take
    /// slices ([`AggregateAccumulator::takes_slices`]). Not for a COLLECT
    /// with `INTO`.
    pub(super) fn push_slices(
        &mut self,
        ex: &QueryExecutor<'_>,
        key: &[Datum<'_>],
        rows: usize,
        args: &[Option<Slice<'_>>],
    ) -> DbResult<()> {
        debug_assert!(self.collect.into_var.is_none());
        if rows == 0 {
            return Ok(());
        }
        let ordinal = self.next_ordinal();
        let gi = self.fold_datums(ex, key, std::iter::empty::<FoldInput<'_>>(), ordinal)?;
        let group = &mut self.groups[gi];
        group.count += rows as i64 - 1;
        for (i, (acc, values)) in group.aggregates.iter_mut().zip(args).enumerate() {
            if self.shared[i] != i {
                continue;
            }
            let kept = acc.push_slice(rows, values.as_ref(), ordinal);
            if acc.holds_numbers() {
                self.numbers += kept;
            } else {
                self.retained += kept;
            }
        }
        self.seen += rows;
        ex.check_budget(if self.check_held { self.held() } else { 0 })
    }

    /// Number the rows that follow from `first` on: for a fold that takes
    /// several stretches of a read, each numbered after the stretches
    /// before it whichever thread reads them.
    pub(super) fn number_from(&mut self, first: u64) {
        self.base = first.saturating_sub(self.seen as u64);
    }

    /// The ordinal the next row pushed without one gets: rows are numbered
    /// in the order they arrive.
    pub(super) fn next_ordinal(&self) -> u64 {
        self.base + self.seen as u64
    }

    /// The deadline and the values held, every `BUDGET_CHECK_INTERVAL` rows.
    fn tick(&mut self, ex: &QueryExecutor<'_>) -> DbResult<()> {
        self.seen += 1;
        if self.seen.is_multiple_of(BUDGET_CHECK_INTERVAL) {
            ex.check_budget(if self.check_held { self.held() } else { 0 })?;
        }
        Ok(())
    }

    /// Fold `ctx`'s group key and aggregate arguments into its group, and
    /// return the group's index.
    fn fold_row(&mut self, ex: &QueryExecutor<'_>, ctx: &Context) -> DbResult<usize> {
        let collect = self.collect;
        // Keys and arguments are borrowed from the row when they are plain
        // variable or field reads, so a row that lands in an existing group
        // copies nothing; a new group takes its key's values.
        let mut key: Vec<Datum<'_>> = relifetime(std::mem::take(&mut self.key_buf));
        for (_, expr) in &collect.group_vars {
            key.push(Datum::of(eval_cow(ex, expr, ctx)?));
        }

        // Every aggregate argument is evaluated before the group is looked
        // up: an argument's error is reported ahead of an unknown aggregate
        // function's, as it always was.
        let mut args: Vec<Option<Datum<'_>>> = relifetime(std::mem::take(&mut self.arg_buf));
        for agg in &collect.aggregates {
            args.push(match &agg.argument {
                Some(_) if agg.function == "AGGREGATE_EACH" => None,
                Some(expr) => Some(Datum::of(eval_cow(ex, expr, ctx)?)),
                None => None,
            });
        }

        if !self.keep_validated {
            // A KEEP naming a variable that is not in scope would
            // silently store `{}` for every group item — say so instead.
            for keep in &collect.keep_vars {
                if !ctx.contains_key(keep) {
                    return Err(DbError::ExecutionError(format!(
                        "KEEP variable '{}' is not in scope at COLLECT",
                        keep
                    )));
                }
            }
            self.keep_validated = true;
        }

        let ordinal = self.next_ordinal();
        let gi = self.fold_datums(ex, &key, args.drain(..), ordinal)?;
        // Each nested distribution consumes its own array independently.
        // Never expand the parent pipeline or build a cross product.
        for &i in &self.each {
            let AggregateAccumulator::ByGroup(groups) = &mut self.groups[gi].aggregates[i] else {
                unreachable!()
            };
            let bad = || DbError::ExecutionError("Invalid AGGREGATE_EACH arguments".into());
            let Some(Expression::Array(parts)) = &collect.aggregates[i].argument else {
                return Err(bad());
            };
            let [source, Expression::Lambda {
                params: kp,
                body: key,
            }, Expression::Lambda {
                params: vp,
                body: values,
            }] = parts.as_slice()
            else {
                return Err(bad());
            };
            let ([k], [v]) = (kp.as_slice(), vp.as_slice()) else {
                return Err(bad());
            };
            let array = eval_cow(ex, source, ctx)?;
            if array.is_null() {
                continue;
            }
            let items = array.as_array().ok_or_else(|| {
                DbError::ExecutionError("AGGREGATE_EACH expects an array or null".into())
            })?;
            let mut keys = ctx.clone();
            let mut inputs = ctx.clone();
            for (at, item) in items.iter().enumerate() {
                if at.is_multiple_of(256) {
                    ex.check_budget(self.retained)?
                }
                keys.insert(k.clone(), item.clone());
                let (row, new) = groups.slot(Datum::of(eval_cow(ex, key, &keys)?));
                if new {
                    self.retained += 1;
                    ex.check_budget(self.retained)?;
                }
                let env = if k == v {
                    &keys
                } else {
                    inputs.insert(v.clone(), keys.remove(k).unwrap());
                    &inputs
                };
                match values.as_ref() {
                    Expression::Array(exprs) => {
                        for (acc, e) in row.iter_mut().zip(exprs) {
                            acc.push(Some(Datum::of(eval_cow(ex, e, env)?)), ordinal);
                        }
                    }
                    Expression::Literal(Value::Array(constants)) => {
                        for (acc, value) in row.iter_mut().zip(constants) {
                            acc.push(Some(Datum::of(Cow::Borrowed(value))), ordinal);
                        }
                    }
                    _ => return Err(bad()),
                }
            }
        }
        self.key_buf = relifetime(key);
        self.arg_buf = relifetime(args);
        Ok(gi)
    }

    /// Fold one row's key and arguments into its group; the group's index.
    #[inline]
    fn fold_datums<'r>(
        &mut self,
        ex: &QueryExecutor<'_>,
        key: &[Datum<'r>],
        args: impl Iterator<Item = impl Into<FoldInput<'r>>>,
        ordinal: u64,
    ) -> DbResult<usize> {
        if !self.check_held && key.iter().any(Datum::ambiguous_key) {
            self.ambiguous_key = true;
        }
        let hash = key_hash(key);
        let bucket = self.index.entry(hash).or_default();
        let groups = &mut self.groups;
        let gi = match bucket
            .iter()
            .copied()
            .find(|&i| keys_equal(&groups[i].key, key))
        {
            Some(i) => i,
            None => {
                bucket.push(groups.len());
                let key = key.iter().map(|d| d.clone().into_value()).collect();
                let group = new_group(ex, self.collect, key, ordinal)?;
                for acc in &group.aggregates {
                    if let AggregateAccumulator::Histogram { edges, counts } = acc {
                        self.numbers += edges.len() + counts.len();
                    }
                }
                groups.push(group);
                groups.len() - 1
            }
        };
        let group = &mut groups[gi];
        group.count += 1;
        for (i, (acc, value)) in group.aggregates.iter_mut().zip(args).enumerate() {
            if self.shared[i] != i {
                continue;
            }
            let kept = match value.into() {
                FoldInput::Single(value) => {
                    if let AggregateAccumulator::Distribution(d) = acc {
                        if let Some(v) = value {
                            self.retained += d.push(v, ex.max_intermediate_rows())?;
                        }
                        continue;
                    }
                    acc.push(value, ordinal)
                }
                FoldInput::Group(key, input) => {
                    let AggregateAccumulator::ByGroup(groups) = acc else {
                        unreachable!("group input requires AGGREGATE_BY")
                    };
                    let (row, new) = groups.slot(key);
                    for (metric, value) in row.iter_mut().zip(input.values()) {
                        metric.push(Some(value), ordinal);
                    }
                    new
                }
                FoldInput::ByKey(key, amount) => {
                    let AggregateAccumulator::ByKey(sums) = acc else {
                        unreachable!("keyed argument for a different aggregate")
                    };
                    amount.as_number().is_some_and(|n| sums.add(key, n))
                }
            };
            if kept {
                if acc.holds_numbers() {
                    self.numbers += 1;
                } else {
                    self.retained += 1;
                }
            }
        }
        Ok(gi)
    }

    /// Whether a shard can compute this COLLECT and send its state
    /// ([`FoldState`]): no `INTO`, and only aggregates whose state is sent.
    pub(super) fn sent_by_shards(collect: &CollectClause) -> bool {
        collect.into_var.is_none()
            && collect.aggregates.iter().all(|a| {
                AggKind::resolve(&a.function, a.argument.is_some())
                    .is_some_and(AggregateAccumulator::sent_by_shards)
            })
    }

    /// The state a shard sends of this fold; `None` when an aggregate's
    /// state is not sent.
    pub(super) fn to_state(&self) -> Option<FoldState> {
        let groups = self
            .groups
            .iter()
            .map(|g| {
                Some(GroupState {
                    key: g.key.clone(),
                    first: g.first,
                    count: g.count,
                    aggregates: g
                        .aggregates
                        .iter()
                        .map(|a| a.to_state())
                        .collect::<Option<Vec<_>>>()?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(FoldState {
            groups,
            seen: self.seen,
        })
    }

    /// Fold in a shard's state, its rows numbered after `offset`: as
    /// [`Self::merge`] folds in another partition.
    pub(super) fn absorb(&mut self, state: FoldState, offset: u64) {
        let mut other = CollectFold::new(self.collect);
        other.seen = state.seen;
        for g in state.groups {
            other.groups.push(Group {
                key: g.key,
                first: g.first.saturating_add(offset),
                count: g.count,
                members: Vec::new(),
                aggregates: g
                    .aggregates
                    .into_iter()
                    .map(AggregateAccumulator::from_state)
                    .collect(),
                mask: 0,
            });
        }
        self.merge(other);
    }

    /// Whether two folds of this COLLECT over different rows can be
    /// [merged](Self::merge) into exactly what one fold over all of them
    /// would hold: no `INTO` (its members are kept in row order), and only
    /// aggregates whose partial results combine exactly in any order.
    pub(super) fn mergeable(collect: &CollectClause) -> bool {
        collect.into_var.is_none()
            && collect.aggregates.iter().all(|a| {
                matches!(a.function.as_str(), "HISTOGRAM" | "FACET" | "SPREAD_SUM")
                    || AggKind::resolve(&a.function, a.argument.is_some())
                        .is_some_and(AggregateAccumulator::mergeable)
            })
    }

    /// A global distribution can also be merged in strictly increasing
    /// range order if its observed keys have transitive equality. An index
    /// worker may interleave ranges, so only the full scan may use this.
    pub(super) fn ordered_sums(collect: &CollectClause) -> bool {
        collect.into_var.is_none()
            && collect.group_vars.is_empty()
            && collect.aggregates.iter().all(|a| {
                a.function == "AGGREGATE_BY"
                    || AggKind::resolve(&a.function, a.argument.is_some()).is_some_and(|k| {
                        k == AggKind::SumByKey || AggregateAccumulator::mergeable(k)
                    })
            })
    }

    pub(super) fn needs_serial(&self) -> bool {
        self.ambiguous_key
            || (self.collect.group_vars.is_empty()
                && self.groups.first().is_some_and(|group| {
                    group.aggregates.iter().any(|a| {
                        matches!(a, AggregateAccumulator::ByKey(sums) if sums.needs_serial)
                            || matches!(a,AggregateAccumulator::ByGroup(g) if g.needs_serial)
                    })
                }))
    }

    /// Fold in `other`, a fold of the same COLLECT over other rows, numbered
    /// in the same sequence: the result is the fold of all the rows, in
    /// whatever order or interleaving the two saw them. A group's key is the
    /// one of its earliest row. For [`Self::ordered_sums`] only, the caller
    /// must merge in range order after checking [`Self::needs_serial`].
    pub(super) fn merge(&mut self, other: CollectFold<'_>) {
        self.ambiguous_key |= other.ambiguous_key;
        self.seen += other.seen;
        for group in other.groups {
            let hash = value_key_hash(&group.key);
            let bucket = self.index.entry(hash).or_default();
            let groups = &mut self.groups;
            let found = bucket
                .iter()
                .copied()
                .find(|&i| values_keys_equal(&groups[i].key, &group.key));
            let Some(i) = found else {
                bucket.push(groups.len());
                groups.push(group);
                continue;
            };
            let mine = &mut groups[i];
            if group.first < mine.first {
                mine.key = group.key;
                mine.first = group.first;
            }
            mine.count += group.count;
            for (acc, theirs) in mine.aggregates.iter_mut().zip(group.aggregates) {
                let dropped = acc.merge(theirs);
                self.retained = self.retained.saturating_sub(dropped);
            }
        }
        self.retained += other.retained;
        self.numbers += other.numbers;
    }

    /// Once the local scan has seen all rows, select a small top k before
    /// sorting by group key and allocating a Context for every group. The
    /// ordinary SORT/LIMIT still orders the winners and applies the offset.
    pub(super) fn finish_scan(
        mut self,
        ex: &QueryExecutor<'_>,
        body: &[BodyClause],
    ) -> DbResult<Vec<Context>> {
        ex.check_budget(self.held())?;
        let top = ex.caches.collect_top.lock().clone();
        if let Some(top) = top.filter(|t| {
            t.body == body.as_ptr() as usize
                && t.k.saturating_mul(4) < self.groups.len()
                && matches!(body.last(), Some(BodyClause::Collect(c))
                if std::ptr::eq(c, self.collect))
        }) {
            if let Some(key_asc) = top.key_ascending {
                self.select_top(&top, key_asc);
            }
        }
        self.finish(ex)
    }

    fn select_top(&mut self, top: &super::super::CollectTop, key_asc: bool) {
        let c = self.collect;
        let [(key, _)] = c.group_vars.as_slice() else {
            return;
        };
        // Restrict both the sort and the output to unambiguous bindings.
        // Fallible finalizers in *any* group must still report their errors.
        if c.into_var.is_some()
            || c.grouping != Grouping::None
            || *key == top.variable
            || c.count_var.as_ref() == Some(key)
            || c.aggregates.iter().any(|a| {
                a.variable == *key
                    || !a.options.is_empty()
                    || !matches!(
                        AggKind::resolve(&a.function, a.argument.is_some()),
                        Some(AggKind::Sum | AggKind::CountRows | AggKind::CountNonNull)
                    )
            })
        {
            return;
        }
        // Aggregates are bound after WITH COUNT, in declaration order.
        let agg = c
            .aggregates
            .iter()
            .rposition(|a| a.variable == top.variable);
        if agg.is_none() && c.count_var.as_ref() != Some(&top.variable) {
            return;
        }
        let mut ranks = Vec::with_capacity(self.groups.len());
        for (i, group) in self.groups.iter().enumerate() {
            // Avoid non-transitive mixed integer/float comparisons near 2^53.
            if !matches!(
                &group.key[0],
                Value::String(_) | Value::Null | Value::Bool(_)
            ) && !group.key[0].is_i64()
                && !group.key[0].is_u64()
            {
                return;
            }
            let rank = match agg.map(|i| &group.aggregates[i]) {
                Some(AggregateAccumulator::Sum(sum)) => {
                    sum.integer().unwrap_or_else(|| Value::from(sum.value()))
                }
                Some(
                    AggregateAccumulator::CountRows(n) | AggregateAccumulator::CountNonNull(n),
                ) => Value::from(*n),
                None => Value::from(group.count),
                _ => return,
            };
            let Some(number) = rank.as_f64().filter(|v| v.abs() < (1u64 << 53) as f64) else {
                return;
            };
            ranks.push((i, number));
        }
        ranks.select_nth_unstable_by(top.k, |(i, a), (j, b)| {
            let order = a.partial_cmp(b).unwrap();
            let primary = if top.ascending {
                order
            } else {
                order.reverse()
            };
            primary.then_with(|| {
                let keys = compare_values(&self.groups[*i].key[0], &self.groups[*j].key[0]);
                if key_asc {
                    keys
                } else {
                    keys.reverse()
                }
            })
        });
        ranks.truncate(top.k);
        // Remove in descending index order so swaps cannot move a winner.
        ranks.sort_unstable_by_key(|(i, _)| std::cmp::Reverse(*i));
        self.groups = ranks
            .into_iter()
            .map(|(i, _)| self.groups.swap_remove(i))
            .collect();
    }

    /// One row per group, ordered by key.
    ///
    /// `ROLLUP` and `CUBE` are expanded here, after every shard and every
    /// scan partition has merged its detail groups. Shards therefore send
    /// the same state they send for an ordinary `COLLECT`.
    pub(super) fn finish(mut self, ex: &QueryExecutor<'_>) -> DbResult<Vec<Context>> {
        let collect = self.collect;
        // Also bound the last partial batch of a scan. A single output
        // group may contain several large keyed distributions.
        if self.retained > 0 {
            ex.check_budget(self.held())?;
        }
        self.expand_grouping(ex)?;
        // AQL: with no group variables, COLLECT always yields exactly one
        // row — over empty input `WITH COUNT INTO n` is 0 and the aggregates
        // are their empty values, not an empty result. ROLLUP and CUBE of
        // no rows yield their grand total alone (`expand_grouping`).
        if collect.group_vars.is_empty() && self.groups.is_empty() {
            self.groups.push(new_group(ex, collect, Vec::new(), 0)?);
        }

        // Detail groups (mask 0) first, then each rolled mask, and within a
        // mask the group key. No two groups of one mask compare equal, so
        // the order they were created in cannot show. A grand total, every
        // bit set, sorts last.
        self.groups.sort_by(|a, b| {
            a.mask.cmp(&b.mask).then_with(|| {
                a.key
                    .iter()
                    .zip(&b.key)
                    .map(|(x, y)| compare_values(x, y))
                    .find(|o| o.is_ne())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        });

        // What follows an aggregate's argument: read once, with no row in
        // scope (the parser takes a constant or a bind variable there).
        let none = Context::default();
        let options: Vec<Vec<Value>> = collect
            .aggregates
            .iter()
            .map(|agg| {
                agg.options
                    .iter()
                    .map(|option| ex.evaluate_expr_with_context(option, &none))
                    .collect::<DbResult<Vec<Value>>>()
                    .and_then(|options| {
                        AggregateAccumulator::check_options(&agg.function, &options)?;
                        Ok(options)
                    })
            })
            .collect::<DbResult<_>>()?;

        let shared = std::mem::take(&mut self.shared);
        let mut out = Vec::with_capacity(self.groups.len());
        // Every row of this COLLECT names the same group variables.
        let group_vars = Value::Array(
            collect
                .group_vars
                .iter()
                .map(|(name, _)| Value::String(name.clone()))
                .collect(),
        );
        for group in self.groups {
            let Group {
                key,
                first: _,
                count,
                members,
                aggregates,
                mask,
            } = group;
            let mut ctx = Context::with_capacity_and_hasher(
                collect.group_vars.len()
                    + collect.aggregates.len()
                    + usize::from(collect.into_var.is_some())
                    + usize::from(collect.count_var.is_some()),
                Default::default(),
            );
            for ((name, _), val) in collect.group_vars.iter().zip(key) {
                ctx.insert(name.clone(), val);
            }
            // `GROUPING(name)` reads these. They are not identifiers, so a
            // RETURN of the group variables does not show them, and INTO
            // members were projected from the input rows.
            ctx.insert(
                GROUPING_MASK.to_string(),
                Value::Number(u64::from(mask).into()),
            );
            ctx.insert(GROUP_VARS.to_string(), group_vars.clone());
            if let Some(into_var) = &collect.into_var {
                ctx.insert(into_var.clone(), Value::Array(members));
            }
            if let Some(count_var) = &collect.count_var {
                ctx.insert(count_var.clone(), Value::Number(count.into()));
            }
            // A median or a percentile that reads another's numbers, then
            // every aggregate that holds its own.
            let mut aggregates = aggregates;
            let mut borrowed: Vec<Option<Value>> = vec![None; aggregates.len()];
            for i in 0..aggregates.len() {
                let owner = shared[i];
                if owner != i {
                    let (before, rest) = aggregates.split_at_mut(i);
                    if let Some(nums) = before[owner].numbers_mut() {
                        borrowed[i] = Some(rest[0].finish_over(nums, &options[i]));
                    }
                }
            }
            if let Some(why) = aggregates.iter().find_map(|acc| acc.failure()) {
                return Err(DbError::ExecutionError(why.to_string()));
            }
            for (((agg, acc), options), borrowed) in collect
                .aggregates
                .iter()
                .zip(aggregates)
                .zip(&options)
                .zip(borrowed)
            {
                let value = borrowed.unwrap_or_else(|| acc.finish(options));
                ctx.insert(agg.variable.clone(), value);
            }
            out.push(ctx);
        }
        Ok(out)
    }

    /// Add one super-group per rolled mask. Detail groups stay as they are
    /// (mask 0). An empty grouped input yields the grand total alone, as in
    /// SQL. No group variables is
    /// already one group, so ROLLUP adds nothing.
    fn expand_grouping(&mut self, ex: &QueryExecutor<'_>) -> DbResult<()> {
        if self.collect.grouping == Grouping::None {
            return Ok(());
        }
        let n = self.collect.group_vars.len();
        if n > 31 {
            return Err(DbError::ExecutionError(
                "ROLLUP and CUBE accept at most 31 group variables".to_string(),
            ));
        }
        if n == 0 {
            return Ok(());
        }
        // SQL's grouping sets end with the empty set, and the empty set of
        // an empty input is still one row: the grand total, every variable
        // rolled up, with a count of 0 and the empty value of each aggregate.
        if self.groups.is_empty() {
            if matches!(&self.collect.grouping,Grouping::Sets(sets) if !sets.contains(&((1u32<<n)-1)))
            {
                return Ok(());
            }
            let mut total = new_group(ex, self.collect, vec![Value::Null; n], 0)?;
            total.mask = ((1u64 << n) - 1) as u32;
            self.groups.push(total);
            return Ok(());
        }
        // Masks are made one at a time: CUBE over 31 variables has 2^31 of
        // them, which collected up front took 8 GiB before the row ceiling
        // was ever checked.
        let masks: Box<dyn Iterator<Item = u32>> = match &self.collect.grouping {
            Grouping::Sets(sets) => Box::new(sets.iter().copied().filter(|m| *m != 0)),
            Grouping::Rollup => Box::new((1..=n as u32).map(move |rolled| {
                let start = n as u32 - rolled;
                ((1u32 << rolled) - 1) << start
            })),
            Grouping::Cube => Box::new(1..(1u32 << n)),
            Grouping::None => return Ok(()),
        };
        let detail_len = self.groups.len();
        // Each mask copies every detail group's members and kept values
        // once, into a super-group: count them as held, or a CUBE with
        // INTO would hold 2^n - 1 copies of the input past the row ceiling.
        // (A merge that drops a duplicate value makes this an upper bound.)
        let (detail_retained, detail_numbers) = (self.retained, self.numbers);
        for mask in masks {
            let mut buckets: HashMap<u64, Vec<usize>> = HashMap::new();
            for di in 0..detail_len {
                let key = rolled_key(&self.groups[di].key, mask);
                let hash = value_key_hash(&key);
                let found = buckets.get(&hash).and_then(|ids| {
                    ids.iter()
                        .copied()
                        .find(|&bi| values_keys_equal(&self.groups[bi].key, &key))
                });
                if let Some(bi) = found {
                    let detail_first = self.groups[di].first;
                    if detail_first < self.groups[bi].first {
                        self.groups[bi].key = key;
                        self.groups[bi].first = detail_first;
                    }
                    let count = self.groups[di].count;
                    let members = self.groups[di].members.clone();
                    let aggregates: Vec<_> = self.groups[di]
                        .aggregates
                        .iter()
                        .map(AggregateAccumulator::duplicate)
                        .collect();
                    let super_group = &mut self.groups[bi];
                    super_group.count += count;
                    super_group.members.extend(members);
                    for (acc, theirs) in super_group.aggregates.iter_mut().zip(aggregates) {
                        let _dropped = acc.merge(theirs);
                    }
                } else {
                    let mut group = duplicate_group(&self.groups[di]);
                    group.key = key;
                    group.mask = mask;
                    let idx = self.groups.len();
                    buckets.entry(hash).or_default().push(idx);
                    self.groups.push(group);
                }
            }
            self.retained = self.retained.saturating_add(detail_retained);
            self.numbers = self.numbers.saturating_add(detail_numbers);
            ex.check_budget(self.held())?;
        }
        if matches!(&self.collect.grouping,Grouping::Sets(sets) if !sets.contains(&0)) {
            self.groups.drain(..detail_len);
        }
        Ok(())
    }
}

impl<'a> QueryExecutor<'a> {
    /// Fold `rows` into groups and return one context per group.
    pub(in crate::sdbql::executor) fn execute_collect(
        &self,
        collect: &CollectClause,
        rows: Vec<Context>,
    ) -> DbResult<Vec<Context>> {
        let mut fold = CollectFold::new(collect);
        for ctx in rows {
            fold.push(self, ctx)?;
        }
        fold.finish(self)
    }
}

/// `expr`'s value in `ctx`, borrowed when it is a plain read of a binding:
/// the same value, and the same error, as evaluating it.
pub(super) fn eval_cow<'v>(
    ex: &'v QueryExecutor<'_>,
    expr: &'v Expression,
    ctx: &'v Context,
) -> DbResult<Cow<'v, Value>> {
    Ok(match ex.resolve_ref(expr, ctx) {
        Some(v) => Cow::Borrowed(v),
        None => Cow::Owned(ex.evaluate_expr_with_context(expr, ctx)?),
    })
}

fn new_group(
    ex: &QueryExecutor<'_>,
    collect: &CollectClause,
    key: Vec<Value>,
    first: u64,
) -> DbResult<Group> {
    let aggregates = collect
        .aggregates
        .iter()
        .map(|a| AggregateAccumulator::for_expr(a, ex))
        .collect::<DbResult<Vec<_>>>()?;
    Ok(Group {
        key,
        first,
        count: 0,
        members: Vec::new(),
        aggregates,
        mask: 0,
    })
}

fn duplicate_group(group: &Group) -> Group {
    Group {
        key: group.key.clone(),
        first: group.first,
        count: group.count,
        members: group.members.clone(),
        aggregates: group
            .aggregates
            .iter()
            .map(AggregateAccumulator::duplicate)
            .collect(),
        mask: group.mask,
    }
}

/// `mask` bit `i` replaces group variable `i` with null.
fn rolled_key(key: &[Value], mask: u32) -> Vec<Value> {
    key.iter()
        .enumerate()
        .map(|(i, value)| {
            if (mask & (1u32 << i)) != 0 {
                Value::Null
            } else {
                value.clone()
            }
        })
        .collect()
}

fn keys_equal(a: &[Value], b: &[Datum<'_>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| y.eq_value(x))
}

fn values_keys_equal(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| super::super::values_equal(x, y))
}

/// The object stored for one row under `INTO`: every variable in scope, or
/// only those named by `KEEP`. Takes the row apart rather than copying it;
/// with `KEEP`, only the kept bindings are taken, so a shared one it drops (a
/// memoised subquery's rows) is never copied.
fn project_into(keep_vars: &[String], mut ctx: Context) -> Value {
    let obj: serde_json::Map<String, Value> = if keep_vars.is_empty() {
        // Names that start with NUL are the executor's (`GROUPING_MASK`,
        // `GROUP_VARS` of an earlier COLLECT), never the query's.
        ctx.into_iter()
            .filter(|(name, _)| !name.starts_with('\u{0}'))
            .collect()
    } else {
        let mut obj = serde_json::Map::with_capacity(keep_vars.len());
        for k in keep_vars {
            // A name kept twice was taken the first time.
            if let Some(v) = ctx.remove(k) {
                obj.insert(k.clone(), v);
            }
        }
        obj
    };
    Value::Object(obj)
}
