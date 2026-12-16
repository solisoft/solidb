//! Array functions for SDBQL.
//!
//! FIRST, LAST, LENGTH, REVERSE, SORTED, UNIQUE, FLATTEN, etc.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::super::datum::Datum;
use super::super::membership::{linear_position, Positions, Probes};
use super::super::{compare_values, hash_value, to_bool, values_equal, ValueSet};
use crate::error::{DbError, DbResult};
use serde_json::Value;

/// Ceiling on the padding `REPLACE_NTH` may add past the end of an array.
/// Same bound as `RANGE`: a position is user input, so it must not size an
/// allocation on its own.
const MAX_PAD_LEN: usize = 1_000_000;

/// Read an integer argument.
///
/// Arithmetic in SDBQL produces floats (`n - 1` is `2.0`, not `2`), so
/// reading integer arguments with `as_i64` silently treated `TAKE(a, n - 1)`
/// as `TAKE(a, 0)`. This accepts any integral, finite number; a `u64` above
/// `i64::MAX` saturates. Anything else — fractions, strings, null — is `None`.
pub fn as_int(v: &Value) -> Option<i64> {
    let Value::Number(n) = v else { return None };
    if let Some(i) = n.as_i64() {
        return Some(i);
    }
    if let Some(u) = n.as_u64() {
        return Some(i64::try_from(u).unwrap_or(i64::MAX));
    }
    let f = n.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f < i64::MAX as f64 {
        Some(f as i64)
    } else {
        None
    }
}

/// A count: an integral number, as [`as_int`] reads it, that is not
/// negative. `5.0` and `ROUND(4.6)` count as 5.
pub fn as_count(v: &Value) -> Option<u64> {
    as_int(v).and_then(|i| u64::try_from(i).ok())
}

/// AQL `LENGTH` / `COUNT`: elements, attributes or characters; `true` is 1,
/// `false` and `null` are 0, and a number is the length of its string form.
fn length_of(v: &Value) -> usize {
    match v {
        Value::Array(arr) => arr.len(),
        Value::Object(obj) => obj.len(),
        Value::String(s) => s.chars().count(),
        Value::Null => 0,
        Value::Bool(b) => usize::from(*b),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                n.to_string().len()
            } else {
                n.as_f64().map(|f| f.to_string().len()).unwrap_or(0)
            }
        }
    }
}

fn array_arg<'v>(name: &str, v: &'v Value, which: &str) -> DbResult<&'v Vec<Value>> {
    v.as_array().ok_or_else(|| {
        DbError::ExecutionError(format!("{}: {} argument must be an array", name, which))
    })
}

/// SLICE counts negative bounds from the end. TAKE and DROP instead
/// treat negative counts as zero. Keep the conversions identical for
/// materialized arrays, borrowed inputs and streamed selections.
#[derive(Clone, Copy)]
pub(in crate::sdbql::executor) struct ArraySlice {
    pub start: i64,
    pub length: Option<i64>,
}

impl ArraySlice {
    pub fn new(name: &str, arg: &Value, length: Option<&Value>) -> Self {
        let n = as_int(arg).unwrap_or(0);
        match name {
            "TAKE" => Self {
                start: 0,
                length: Some(n.max(0)),
            },
            "DROP" | "SKIP" => Self {
                start: n.max(0),
                length: None,
            },
            "SLICE" => Self {
                start: n,
                length: length.and_then(as_int),
            },
            _ => unreachable!("expected an array slice function"),
        }
    }

    pub fn relative(self) -> bool {
        self.start < 0 || self.length.is_some_and(|n| n < 0)
    }

    pub fn bounds(self, len: usize) -> std::ops::Range<usize> {
        let len = len as i64;
        let start = if self.start < 0 {
            (len + self.start).max(0)
        } else {
            self.start.min(len)
        };
        let end = match self.length {
            Some(n) if n < 0 => (len + n).max(start),
            Some(n) => start.saturating_add(n).min(len),
            None => len,
        };
        start as usize..end as usize
    }
}

pub(in crate::sdbql::executor) fn nth_index(v: &Value) -> DbResult<i64> {
    as_int(v)
        .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
        .ok_or_else(|| DbError::ExecutionError("NTH: index must be a number".to_string()))
}

/// Resolve a possibly negative position against `len`. `None` when it falls
/// before the start.
pub(in crate::sdbql::executor) fn resolve_position(pos: i64, len: usize) -> Option<usize> {
    if pos < 0 {
        let p = len as i64 + pos;
        (p >= 0).then_some(p as usize)
    } else {
        Some(usize::try_from(pos).unwrap_or(usize::MAX))
    }
}

/// Keep references only to keys that survived earlier comparisons.
/// As in a streaming COLLECT, a discarded key never hides a later one.
fn distinct_by<'a>(
    items: impl IntoIterator<Item = &'a Value>,
    key_of: impl Fn(&'a Value) -> &'a Value,
) -> impl Iterator<Item = &'a Value> {
    let mut index = Positions::default();
    let mut keys = Vec::new();
    let items = items.into_iter();
    let len = items.size_hint().0;
    // Once a quarter of the input is distinct, avoid rehashing a large
    // table repeatedly. Low-cardinality and filtered inputs grow on demand.
    let reserve_at = len.div_ceil(4).max(16);
    items.filter(move |item| {
        let key = key_of(item);
        let fresh = index.insert_distinct(&keys, &Datum::of(Cow::Borrowed(key)));
        if fresh {
            keys.push(key);
            if keys.len() == reserve_at && reserve_at < len {
                index.reserve_distinct(len - reserve_at);
                keys.reserve(len - reserve_at);
            }
        }
        fresh
    })
}

pub(in crate::sdbql::executor) enum DistinctOutput {
    Values,
    Sorted,
    Count,
}

impl DistinctOutput {
    pub(in crate::sdbql::executor) fn apply<'a>(
        self,
        items: impl IntoIterator<Item = &'a Value>,
        key_of: impl Fn(&'a Value) -> &'a Value,
    ) -> Value {
        let unique = distinct_by(items, key_of);
        match self {
            Self::Count => Value::from(unique.count()),
            Self::Values => Value::Array(unique.cloned().collect()),
            Self::Sorted => {
                // Select representatives in input order before sorting.
                let mut values: Vec<_> = unique.cloned().collect();
                values.sort_by(compare_values);
                Value::Array(values)
            }
        }
    }
}

/// Overlap is symmetric. Prefer indexing the larger array, then whichever
/// one can be reused across rows. The caller has validated both arrays.
fn overlap(a: &[Value], b: &[Value], cached: impl Fn(usize) -> Option<Arc<Probes>>) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let arrays = [a, b];
    let large = usize::from(b.len() > a.len());
    let small = 1 - large;
    let (side, shared) = if let Some(set) = cached(large) {
        (large, Some(set))
    } else if let Some(set) = cached(small) {
        (small, Some(set))
    } else {
        (large, None)
    };
    let local = Probes::default();
    let set = shared.as_deref().unwrap_or(&local);
    arrays[1 - side]
        .iter()
        .any(|v| set.contains(arrays[side], v))
}

/// `CONTAINS_ANY` and `CONTAINS_ALL`: null for a null haystack or null
/// values; no value at all is in nothing (`ANY`) and in everything (`ALL`).
fn contains_several<T: std::borrow::Borrow<Value>>(
    name: &str,
    args: &[T],
    cached: impl Fn(usize) -> Option<Arc<Probes>>,
) -> DbResult<Value> {
    if args.len() != 2 {
        return Err(DbError::ExecutionError(format!(
            "{name} requires 2 arguments: an array or a text, and the values to look for"
        )));
    }
    if args[0].borrow().is_null() || args[1].borrow().is_null() {
        return Ok(Value::Null);
    }
    let Value::Array(wanted) = args[1].borrow() else {
        return Err(DbError::ExecutionError(format!(
            "{name}: the values to look for must be an array"
        )));
    };
    let all = name == "CONTAINS_ALL";
    Ok(Value::Bool(match args[0].borrow() {
        Value::Array(items) if !all => overlap(items, wanted, cached),
        Value::Array(items) => {
            let local = Probes::default();
            let shared = cached(0);
            let set = shared.as_deref().unwrap_or(&local);
            set.contains_all(items, wanted)
        }
        Value::String(text) => {
            if let Some(other) = wanted.iter().find(|value| !value.is_string()) {
                return Err(DbError::ExecutionError(format!(
                    "{name}: in a text only texts can be looked for, not {}",
                    super::misc::type_name(other)
                )));
            }
            let has = |value: &Value| value.as_str().is_some_and(|part| text.contains(part));
            if all {
                wanted.iter().all(has)
            } else {
                wanted.iter().any(has)
            }
        }
        other => {
            return Err(DbError::ExecutionError(format!(
                "{name}: the first argument must be an array or a text, not {}",
                super::misc::type_name(other)
            )))
        }
    }))
}

/// Distinct output keys borrow their input.
#[derive(Eq)]
struct Key<'a>(&'a Value);

impl PartialEq for Key<'_> {
    fn eq(&self, other: &Self) -> bool {
        values_equal(self.0, other.0)
    }
}

impl std::hash::Hash for Key<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        super::super::helpers::write_value_hash(self.0, state);
    }
}

fn ambiguous_number(value: &Value) -> bool {
    match value {
        Value::Number(n) => n.as_f64().is_some_and(|x| x.abs() >= 9007199254740992.0),
        Value::Array(a) => a.iter().any(ambiguous_number),
        Value::Object(o) => o.values().any(ambiguous_number),
        _ => false,
    }
}

/// What the enclosing expression needs from the set function.
#[derive(Clone, Copy, PartialEq)]
pub(in crate::sdbql::executor) enum SetOutput {
    Normal,
    Length,
    Test { nonempty: bool },
}

pub(in crate::sdbql::executor) fn set_call<T: std::borrow::Borrow<Value>>(
    name: &str,
    args: &[T],
    output: SetOutput,
    cached: impl Fn(usize) -> Option<Arc<Probes>>,
) -> DbResult<Value> {
    if matches!(name, "CONTAINS_ANY" | "CONTAINS_ALL") {
        return contains_several(name, args, cached);
    }
    fn array<'a>(name: &str, arg: &'a Value) -> DbResult<&'a Vec<Value>> {
        arg.as_array()
            .ok_or_else(|| DbError::ExecutionError(format!("{name}: all arguments must be arrays")))
    }
    if matches!(name, "UNION" | "UNION_DISTINCT" | "UNION_COUNT") {
        let count = name == "UNION_COUNT" || output == SetOutput::Length;
        if name == "UNION_COUNT" && args.len() < 2 {
            return Err(DbError::ExecutionError(
                "UNION_COUNT requires at least two arrays".into(),
            ));
        }
        let arrays = args.iter().map(|arg| {
            if name == "UNION_COUNT" {
                array_arg(name, arg.borrow(), "each")
            } else {
                array(name, arg.borrow())
            }
        });
        if let SetOutput::Test { nonempty } = output {
            let mut any = false;
            for values in arrays {
                // Even a later invalid argument must still raise its error.
                any |= !values?.is_empty();
            }
            return Ok(Value::Bool(any == nonempty));
        }
        let mut seen = HashSet::with_hasher(foldhash::fast::RandomState::default());
        let mut result = Vec::new();
        for values in arrays {
            let values = values?;
            seen.reserve(values.len());
            for v in values {
                if seen.insert(Key(v)) && !count {
                    result.push(v.clone());
                }
            }
        }
        return Ok(if count {
            Value::from(seen.len())
        } else {
            Value::Array(result)
        });
    }

    let intersection = matches!(name, "INTERSECTION" | "INTERSECTION_COUNT");
    let remove = name == "REMOVE_VALUES";
    let label = if intersection {
        "INTERSECTION"
    } else if remove {
        name
    } else {
        "MINUS"
    };
    if remove {
        if args.len() != 2 {
            return Err(DbError::ExecutionError(format!(
                "{name} requires 2 argument(s)"
            )));
        }
        if args[0].borrow().is_null() {
            return Ok(match output {
                SetOutput::Normal => Value::Null,
                SetOutput::Length => Value::from(0),
                SetOutput::Test { nonempty } => Value::Bool(!nonempty),
            });
        }
    } else if args.len() < 2 {
        return Err(DbError::ExecutionError(format!(
            "{label} requires at least 2 arguments"
        )));
    }
    let first = array_arg(label, args[0].borrow(), "first")?;
    let second = array(name, args[1].borrow())?;
    let count = output == SetOutput::Length || name == "INTERSECTION_COUNT";
    if intersection && args.len() == 2 {
        if let SetOutput::Test { nonempty } = output {
            return Ok(Value::Bool(overlap(first, second, cached) == nonempty));
        }
    }
    let cached_second = cached(1);
    if intersection && count && args.len() == 2 {
        // A float near 2^53 may match two distinct integers. In that case
        // count distinct matching first-array values, exactly as INTERSECTION.
        if cached_second.is_none() || first.len() > second.len() {
            if let Some(set) = cached(0).filter(|_| !second.iter().any(ambiguous_number)) {
                set.prepare(first, second.len());
                let mut seen = HashSet::with_hasher(foldhash::fast::RandomState::default());
                return Ok(Value::from(
                    second
                        .iter()
                        .filter(|v| set.contains(first, v) && seen.insert(Key(v)))
                        .count(),
                ));
            }
        }
        // Without a reusable lookup, remove hits from the smaller set.
        if cached_second.is_none() {
            let (small, large) = if first.len() <= second.len() {
                (first, second)
            } else {
                (second, first)
            };
            if !small.iter().any(ambiguous_number) {
                let mut left: HashSet<_> = small.iter().map(Key).collect();
                let total = left.len();
                for v in large {
                    if left.is_empty() {
                        break;
                    }
                    left.remove(&Key(v));
                }
                return Ok(Value::from(total - left.len()));
            }
        }
    }
    // The second array is always probed. Further arrays may never be
    // reached, but must still be validated, even for an empty first array.
    let local = Probes::default();
    let probes = cached_second.as_deref().unwrap_or(&local);
    let mut others = Vec::with_capacity(args.len() - 2);
    for (i, arg) in args.iter().enumerate().skip(2) {
        others.push((array(name, arg.borrow())?, cached(i).unwrap_or_default()));
    }
    let matches = |v: &Value| {
        probes.contains(second, v) == intersection
            && others
                .iter()
                .all(|(items, s)| s.contains(items, v) == intersection)
    };
    // A single qualifying value settles emptiness, regardless of duplicates.
    if let SetOutput::Test { nonempty } = output {
        if !intersection && others.is_empty() {
            return Ok(Value::Bool(probes.contains_all(second, first) != nonempty));
        }
        // Keep the first early exit free of index construction. For a
        // long subset check, avoid scanning the whole lookup array four
        // times when the first value passed.
        let mut input = first.iter();
        if input.next().is_some_and(matches) {
            return Ok(Value::Bool(nonempty));
        }
        probes.prepare(second, input.len());
        return Ok(Value::Bool(input.any(matches) == nonempty));
    }
    probes.prepare(second, first.len());
    // Preserve first-array order. REMOVE_VALUES also preserves duplicates.
    let mut seen = HashSet::with_hasher(foldhash::fast::RandomState::default());
    let selected = first
        .iter()
        .filter(|v| matches(v) && (remove || seen.insert(Key(v))));
    Ok(if count {
        Value::from(selected.count())
    } else {
        Value::Array(selected.cloned().collect())
    })
}

/// POSITION reads its flag by truthiness. Array CONTAINS always returns
/// a boolean, even when called with the text overload's third argument.
pub(in crate::sdbql::executor) fn search_result(
    name: &str,
    position: Option<usize>,
    flag: Option<&Value>,
) -> Value {
    if name == "INDEX_OF" || (name == "POSITION" && flag.is_some_and(to_bool)) {
        Value::from(position.map_or(-1, |i| i as i64))
    } else {
        Value::Bool(position.is_some())
    }
}

/// Evaluate array functions
#[allow(clippy::get_first)]
pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    match name {
        "FIRST" => {
            check_args(name, args, 1)?;
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let arr = args[0].as_array().ok_or_else(|| {
                DbError::ExecutionError("FIRST: argument must be an array".to_string())
            })?;
            Ok(Some(arr.first().cloned().unwrap_or(Value::Null)))
        }
        "LAST" => {
            check_args(name, args, 1)?;
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let arr = args[0].as_array().ok_or_else(|| {
                DbError::ExecutionError("LAST: argument must be an array".to_string())
            })?;
            Ok(Some(arr.last().cloned().unwrap_or(Value::Null)))
        }
        "REVERSE" if args.get(0).map(|v| v.is_array()).unwrap_or(false) => {
            check_args(name, args, 1)?;
            let arr = args[0].as_array().unwrap();
            let mut reversed = arr.clone();
            reversed.reverse();
            Ok(Some(Value::Array(reversed)))
        }
        "SORTED" | "SORT" => {
            check_args(name, args, 1)?;
            let arr = args[0].as_array().ok_or_else(|| {
                DbError::ExecutionError("SORTED: argument must be an array".to_string())
            })?;
            let mut sorted = arr.clone();
            sorted.sort_unstable_by(compare_values);
            Ok(Some(Value::Array(sorted)))
        }
        "SORTED_DESC" => {
            check_args(name, args, 1)?;
            let arr = args[0].as_array().ok_or_else(|| {
                DbError::ExecutionError("SORTED_DESC: argument must be an array".to_string())
            })?;
            let mut sorted = arr.clone();
            sorted.sort_unstable_by(|a, b| compare_values(b, a));
            Ok(Some(Value::Array(sorted)))
        }
        "SORTED_UNIQUE" => {
            check_args(name, args, 1)?;
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let arr = array_arg(name, &args[0], "first")?;
            Ok(Some(DistinctOutput::Sorted.apply(arr, |v| v)))
        }
        "UNIQUE" => {
            check_args(name, args, 1)?;
            let arr = args[0].as_array().ok_or_else(|| {
                DbError::ExecutionError("UNIQUE: argument must be an array".to_string())
            })?;
            Ok(Some(DistinctOutput::Values.apply(arr, |v| v)))
        }
        "FLATTEN" => {
            if args.is_empty() {
                return Err(DbError::ExecutionError(
                    "FLATTEN requires at least 1 argument".to_string(),
                ));
            }
            let arr = args[0].as_array().ok_or_else(|| {
                DbError::ExecutionError("FLATTEN: first argument must be an array".to_string())
            })?;
            let depth = args.get(1).and_then(as_int).unwrap_or(1).max(0);
            let depth = usize::try_from(depth).unwrap_or(usize::MAX);
            let flattened = flatten_array(arr, depth);
            Ok(Some(Value::Array(flattened)))
        }
        "PUSH" => {
            // AQL: PUSH(anyArray, value, unique?)
            if args.len() < 2 || args.len() > 3 {
                return Err(DbError::ExecutionError(
                    "PUSH requires 2-3 arguments: array, value, [unique]".to_string(),
                ));
            }
            let arr = args[0].as_array().ok_or_else(|| {
                DbError::ExecutionError("PUSH: first argument must be an array".to_string())
            })?;
            let unique = args.get(2).map(to_bool).unwrap_or(false);
            let mut result = arr.clone();
            if !(unique && arr.iter().any(|x| values_equal(x, &args[1]))) {
                result.push(args[1].clone());
            }
            Ok(Some(Value::Array(result)))
        }
        "POP" => {
            check_args(name, args, 1)?;
            let arr = args[0].as_array().ok_or_else(|| {
                DbError::ExecutionError("POP: argument must be an array".to_string())
            })?;
            let mut result = arr.clone();
            result.pop();
            Ok(Some(Value::Array(result)))
        }
        "SLICE" => {
            if args.len() < 2 || args.len() > 3 {
                return Err(DbError::ExecutionError(
                    "SLICE requires 2-3 arguments: array, start, [length]".to_string(),
                ));
            }
            let arr = args[0].as_array().ok_or_else(|| {
                DbError::ExecutionError("SLICE: first argument must be an array".to_string())
            })?;
            let range = ArraySlice::new(name, &args[1], args.get(2)).bounds(arr.len());
            Ok(Some(Value::Array(arr[range].to_vec())))
        }
        "POSITION" | "INDEX_OF" | "CONTAINS" | "CONTAINS_ARRAY" => {
            match name {
                "POSITION" if !(2..=3).contains(&args.len()) => {
                    return Err(DbError::ExecutionError(
                        "POSITION requires 2-3 arguments: array, value, [returnIndex]".to_string(),
                    ));
                }
                "INDEX_OF" if args.len() != 2 => {
                    return Err(DbError::ExecutionError(
                        "INDEX_OF requires 2 arguments: array, value".to_string(),
                    ));
                }
                "CONTAINS" | "CONTAINS_ARRAY" if args.len() < 2 => {
                    return Err(DbError::ExecutionError(
                        "CONTAINS requires 2 arguments: array, value".to_string(),
                    ));
                }
                "CONTAINS" | "CONTAINS_ARRAY" if args[0].is_null() => return Ok(Some(Value::Null)),
                _ => {}
            }
            let label = if name == "CONTAINS_ARRAY" { "CONTAINS" } else { name };
            let arr = array_arg(label, &args[0], "first")?;
            let pos = linear_position(arr.iter(), &args[1]);
            Ok(Some(search_result(name, pos, args.get(2))))
        }
        "NTH" => {
            if args.len() < 2 {
                return Err(DbError::ExecutionError(
                    "NTH requires 2 arguments: array, index".to_string(),
                ));
            }
            let arr = args[0].as_array().ok_or_else(|| {
                DbError::ExecutionError("NTH: first argument must be an array".to_string())
            })?;
            let raw = nth_index(&args[1])?;
            Ok(Some(
                resolve_position(raw, arr.len())
                    .and_then(|i| arr.get(i))
                    .cloned()
                    .unwrap_or(Value::Null),
            ))
        }
        // CONTAINS_ANY(haystack, values) / CONTAINS_ALL(haystack, values):
        // whether an array holds one, or each, of the values — or a text
        // one, or each, of the texts.
        "CONTAINS_ANY" | "CONTAINS_ALL" => set_call(name,args,SetOutput::Normal,|_|None).map(Some),
        // With a lambda these never reach this module (`expression.rs`).
        "TAKE_WHILE" | "DROP_WHILE" | "FIND_INDEX" => Err(DbError::ExecutionError(format!(
            "{name} takes an array and a lambda: {name}(array, x -> condition)"
        ))),
        "TAKE" | "DROP" | "SKIP" => {
            if args.len() != 2 {
                return Err(DbError::ExecutionError(format!(
                    "{} requires 2 arguments: array, n",
                    name
                )));
            }
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let arr = array_arg(name, &args[0], "first")?;
            let range = ArraySlice::new(name, &args[1], None).bounds(arr.len());
            Ok(Some(Value::Array(arr[range].to_vec())))
        }
        "CHUNK" => {
            if args.len() != 2 {
                return Err(DbError::ExecutionError(
                    "CHUNK requires 2 arguments: array, size".to_string(),
                ));
            }
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let arr = args[0].as_array().ok_or_else(|| {
                DbError::ExecutionError("CHUNK: first argument must be an array".to_string())
            })?;
            let size = as_int(&args[1]).unwrap_or(0);
            if size <= 0 {
                return Err(DbError::ExecutionError(
                    "CHUNK: size must be a positive integer".to_string(),
                ));
            }
            let size = usize::try_from(size).unwrap_or(usize::MAX);
            let chunks: Vec<Value> = arr.chunks(size).map(|c| Value::Array(c.to_vec())).collect();
            Ok(Some(Value::Array(chunks)))
        }
        "ZIP" => {
            if args.len() < 2 {
                return Err(DbError::ExecutionError(
                    "ZIP requires at least 2 array arguments".to_string(),
                ));
            }
            if args.iter().any(Value::is_null) {
                return Ok(Some(Value::Null));
            }
            let arrays: Result<Vec<&Vec<Value>>, DbError> = args
                .iter()
                .map(|a| {
                    a.as_array().ok_or_else(|| {
                        DbError::ExecutionError("ZIP: all arguments must be arrays".to_string())
                    })
                })
                .collect();
            let arrays = arrays?;
            let len = arrays.iter().map(|a| a.len()).min().unwrap_or(0);
            // AQL: ZIP(keys, values) → object when there are exactly two
            // arrays and every key is a string.
            if arrays.len() == 2 && arrays[0].iter().all(|k| k.is_string()) {
                let mut obj = serde_json::Map::new();
                for (key, value) in arrays[0].iter().zip(arrays[1].iter()) {
                    if let Some(s) = key.as_str() {
                        obj.insert(s.to_string(), value.clone());
                    }
                }
                return Ok(Some(Value::Object(obj)));
            }
            let zipped: Vec<Value> = (0..len)
                .map(|i| Value::Array(arrays.iter().map(|a| a[i].clone()).collect()))
                .collect();
            Ok(Some(Value::Array(zipped)))
        }
        "ZIP_OBJECT" => {
            if args.len() != 2 {
                return Err(DbError::ExecutionError(
                    "ZIP_OBJECT requires keys[], values[]".to_string(),
                ));
            }
            let keys = args[0].as_array().ok_or_else(|| {
                DbError::ExecutionError("ZIP_OBJECT: keys must be an array".to_string())
            })?;
            let vals = args[1].as_array().ok_or_else(|| {
                DbError::ExecutionError("ZIP_OBJECT: values must be an array".to_string())
            })?;
            let mut obj = serde_json::Map::new();
            for (k, v) in keys.iter().zip(vals.iter()) {
                if let Some(s) = k.as_str() {
                    obj.insert(s.to_string(), v.clone());
                }
            }
            Ok(Some(Value::Object(obj)))
        }
        // AQL: COUNT is an alias of LENGTH.
        "LENGTH" | "COUNT" => {
            check_args(name, args, 1)?;
            Ok(Some(Value::Number(length_of(&args[0]).into())))
        }
        "OUTERSECTION" | "SYMDIFF" => {
            // AQL: the values that occur exactly once across all arrays.
            if args.len() < 2 {
                return Err(DbError::ExecutionError(
                    "OUTERSECTION requires at least 2 array arguments".to_string(),
                ));
            }
            if args.iter().any(Value::is_null) {
                return Ok(Some(Value::Null));
            }
            let mut buckets: HashMap<u64, Vec<usize>> = HashMap::new();
            let mut entries: Vec<(&Value, usize)> = Vec::new();
            for arg in args {
                let arr = array_arg(name, arg, "every")?;
                for v in arr {
                    let bucket = buckets.entry(hash_value(v)).or_default();
                    let found = bucket
                        .iter()
                        .copied()
                        .find(|&i| values_equal(entries[i].0, v));
                    match found {
                        Some(i) => entries[i].1 += 1,
                        None => {
                            bucket.push(entries.len());
                            entries.push((v, 1));
                        }
                    }
                }
            }
            Ok(Some(Value::Array(
                entries
                    .into_iter()
                    .filter(|&(_, n)| n == 1)
                    .map(|(v, _)| v.clone())
                    .collect(),
            )))
        }
        "APPEND" => {
            if args.len() < 2 {
                return Err(DbError::ExecutionError(
                    "APPEND requires at least 2 arguments".to_string(),
                ));
            }
            let first = match &args[0] {
                Value::Array(a) => a,
                _ => {
                    return Err(DbError::ExecutionError(
                        "APPEND: first argument must be an array".to_string(),
                    ));
                }
            };
            // AQL: APPEND(anyArray, values, unique). A boolean third argument
            // is the unique flag, not a value to append; beyond three
            // arguments every extra one is appended (SoliDB's variadic form).
            let (extra_args, unique) = match args {
                [_, values, Value::Bool(u)] => (std::slice::from_ref(values), *u),
                _ => (&args[1..], false),
            };
            let extra: usize = extra_args
                .iter()
                .map(|a| match a {
                    Value::Array(items) => items.len(),
                    _ => 1,
                })
                .sum();
            let mut arr = Vec::with_capacity(first.len() + extra);
            arr.extend_from_slice(first);
            for arg in extra_args {
                if let Value::Array(items) = arg {
                    arr.extend_from_slice(items);
                } else {
                    arr.push(arg.clone());
                }
            }
            if unique {
                let mut seen = ValueSet::with_capacity(arr.len());
                arr.retain(|v| seen.insert(v));
            }
            Ok(Some(Value::Array(arr)))
        }
        "SHIFT" => {
            check_args(name, args, 1)?;
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let arr = match &args[0] {
                Value::Array(a) => a,
                _ => {
                    return Err(DbError::ExecutionError(
                        "SHIFT: argument must be an array".to_string(),
                    ));
                }
            };
            if arr.is_empty() {
                return Ok(Some(Value::Array(vec![])));
            }
            Ok(Some(Value::Array(arr[1..].to_vec())))
        }
        "UNSHIFT" => {
            if args.len() < 2 {
                return Err(DbError::ExecutionError(
                    "UNSHIFT requires at least 2 arguments".to_string(),
                ));
            }
            let base = match &args[0] {
                Value::Array(a) => a,
                _ => {
                    return Err(DbError::ExecutionError(
                        "UNSHIFT: first argument must be an array".to_string(),
                    ));
                }
            };
            // AQL: UNSHIFT(anyArray, value, unique). A boolean third argument
            // is the unique flag; otherwise every argument after the array is
            // prepended (SoliDB's variadic form).
            if let [_, value, Value::Bool(unique)] = args {
                if *unique && base.iter().any(|x| values_equal(x, value)) {
                    return Ok(Some(Value::Array(base.clone())));
                }
                let mut items = Vec::with_capacity(base.len() + 1);
                items.push(value.clone());
                items.extend_from_slice(base);
                return Ok(Some(Value::Array(items)));
            }
            let mut items = Vec::with_capacity(base.len() + args.len() - 1);
            items.extend_from_slice(&args[1..]);
            items.extend_from_slice(base);
            Ok(Some(Value::Array(items)))
        }
        "UNION" | "UNION_DISTINCT" | "UNION_COUNT" | "INTERSECTION" | "INTERSECTION_COUNT" | "MINUS" | "DIFFERENCE" | "REMOVE_VALUES" => set_call(name,args,SetOutput::Normal,|_|None).map(Some),
        "REMOVE_VALUE" => {
            // AQL: REMOVE_VALUE(anyArray, value, limit?)
            if args.len() < 2 || args.len() > 3 {
                return Err(DbError::ExecutionError(
                    "REMOVE_VALUE requires 2-3 arguments: array, value, [limit]".to_string(),
                ));
            }
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let arr = array_arg(name, &args[0], "first")?;
            let mut remaining = match args.get(2) {
                None | Some(Value::Null) => usize::MAX,
                Some(v) => {
                    let n = as_int(v).ok_or_else(|| {
                        DbError::ExecutionError(
                            "REMOVE_VALUE: limit must be an integer".to_string(),
                        )
                    })?;
                    usize::try_from(n.max(0)).unwrap_or(usize::MAX)
                }
            };
            let mut out = Vec::with_capacity(arr.len());
            for v in arr {
                if remaining > 0 && values_equal(v, &args[1]) {
                    remaining -= 1;
                } else {
                    out.push(v.clone());
                }
            }
            Ok(Some(Value::Array(out)))
        }
        "REMOVE_NTH" => {
            check_args(name, args, 2)?;
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let arr = array_arg(name, &args[0], "first")?;
            let pos = as_int(&args[1]).ok_or_else(|| {
                DbError::ExecutionError("REMOVE_NTH: position must be an integer".to_string())
            })?;
            let mut out = arr.clone();
            if let Some(i) = resolve_position(pos, arr.len()).filter(|&i| i < arr.len()) {
                out.remove(i);
            }
            Ok(Some(Value::Array(out)))
        }
        "REPLACE_NTH" => {
            // AQL: REPLACE_NTH(anyArray, position, replaceValue, defaultPaddingValue?)
            if args.len() < 3 || args.len() > 4 {
                return Err(DbError::ExecutionError(
                    "REPLACE_NTH requires 3-4 arguments: array, position, value, [padding]"
                        .to_string(),
                ));
            }
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let arr = array_arg(name, &args[0], "first")?;
            let pos = as_int(&args[1]).ok_or_else(|| {
                DbError::ExecutionError("REPLACE_NTH: position must be an integer".to_string())
            })?;
            // A negative position past the start clamps to the first element.
            let idx = resolve_position(pos, arr.len()).unwrap_or(0);
            let mut out = arr.clone();
            if idx < out.len() {
                out[idx] = args[2].clone();
            } else {
                if idx - out.len() > MAX_PAD_LEN {
                    return Err(DbError::ExecutionError(format!(
                        "REPLACE_NTH: position is more than {} past the end of the array",
                        MAX_PAD_LEN
                    )));
                }
                let pad = args.get(3).cloned().unwrap_or(Value::Null);
                out.resize(idx, pad);
                out.push(args[2].clone());
            }
            Ok(Some(Value::Array(out)))
        }
        "JACCARD" => {
            // AQL: |A ∩ B| / |A ∪ B| over distinct values; two empty sets are
            // identical (1).
            check_args(name, args, 2)?;
            if args[0].is_null() || args[1].is_null() {
                return Ok(Some(Value::Null));
            }
            let a = array_arg(name, &args[0], "first")?;
            let b = array_arg(name, &args[1], "second")?;
            let mut set_a = ValueSet::with_capacity(a.len());
            let distinct_a = a.iter().filter(|v| set_a.insert(v)).count();
            let mut set_b = ValueSet::with_capacity(b.len());
            let mut inter = 0usize;
            let mut distinct_b = 0usize;
            for v in b {
                if set_b.insert(v) {
                    distinct_b += 1;
                    if set_a.contains(v) {
                        inter += 1;
                    }
                }
            }
            let union = distinct_a + distinct_b - inter;
            let j = if union == 0 {
                1.0
            } else {
                inter as f64 / union as f64
            };
            Ok(Some(
                serde_json::Number::from_f64(j)
                    .map(Value::Number)
                    .unwrap_or(Value::Null),
            ))
        }
        "INTERLEAVE" => {
            // AQL: take one element from each array in turn until all are
            // exhausted.
            if args.is_empty() {
                return Err(DbError::ExecutionError(
                    "INTERLEAVE requires at least 1 array argument".to_string(),
                ));
            }
            let arrays = args
                .iter()
                .map(|a| array_arg(name, a, "every"))
                .collect::<DbResult<Vec<_>>>()?;
            let total: usize = arrays.iter().map(|a| a.len()).sum();
            let longest = arrays.iter().map(|a| a.len()).max().unwrap_or(0);
            let mut out = Vec::with_capacity(total);
            for i in 0..longest {
                for arr in &arrays {
                    if let Some(v) = arr.get(i) {
                        out.push(v.clone());
                    }
                }
            }
            Ok(Some(Value::Array(out)))
        }
        // The first element of each key, in order (card #1137): `key` an
        // attribute path as GET's (`DISTINCT_BY(arr, x -> …)` is evaluated
        // by the executor's lambda dispatch). A missing key is null, and
        // the first element with a null key is kept, as one more key.
        "INDEX_BY" | "LOOKUP_BY" | "ARRAY_DIFF_BY" => {
            let arity = if name == "ARRAY_DIFF_BY" { 3 } else { 2 };
            if args.len() != arity {
                return Err(DbError::ExecutionError(format!(
                    "{name} expects {arity} arguments"
                )));
            }
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            if name == "LOOKUP_BY" {
                let obj = args[0]
                    .as_object()
                    .ok_or_else(|| DbError::ExecutionError("LOOKUP_BY expects an index".into()))?;
                return Ok(Some(
                    obj.get(&args[1].to_string())
                        .cloned()
                        .unwrap_or(Value::Null),
                ));
            }
            let rows = array_arg(name, &args[0], "first")?;
            let fields = &args[arity - 1];
            let paths = match fields {
                Value::String(s) => vec![s.as_str()],
                Value::Array(a) if !a.is_empty() => a
                    .iter()
                    .map(|k| {
                        k.as_str().ok_or_else(|| {
                            DbError::ExecutionError(format!("{name} expects field paths"))
                        })
                    })
                    .collect::<DbResult<Vec<_>>>()?,
                _ => {
                    return Err(DbError::ExecutionError(format!(
                        "{name} expects a field path or list of paths"
                    )))
                }
            };
            let key = |v: &Value| {
                let get = |path: &str| {
                    super::misc::lookup_path(v, path)
                        .cloned()
                        .unwrap_or(Value::Null)
                };
                if fields.is_string() {
                    get(paths[0])
                } else {
                    Value::Array(paths.iter().map(|p| get(p)).collect())
                }
            };
            if name == "INDEX_BY" {
                let mut out = serde_json::Map::new();
                for row in rows {
                    out.insert(key(row).to_string(), row.clone());
                }
                Ok(Some(Value::Object(out)))
            } else {
                let omit = array_arg(name, &args[1], "second")?;
                let keys: Vec<_> = omit.iter().map(&key).collect();
                let set = Positions::build(&keys);
                Ok(Some(Value::Array(
                    rows.iter()
                        .filter(|r| !set.contains(&keys, &key(r)))
                        .cloned()
                        .collect(),
                )))
            }
        }
        "MODE" => {
            check_args(name, args, 1)?;
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let arr = array_arg(name, &args[0], "the")?;
            // Hashed once per value; on a tie the value seen first wins.
            let mut index: HashMap<u64, Vec<usize>> = HashMap::new();
            let mut counts: Vec<(&Value, usize)> = Vec::new();
            for item in arr.iter().filter(|v| !v.is_null()) {
                let bucket = index.entry(hash_value(item)).or_default();
                match bucket.iter().find(|&&i| values_equal(counts[i].0, item)) {
                    Some(&i) => counts[i].1 += 1,
                    None => {
                        bucket.push(counts.len());
                        counts.push((item, 1));
                    }
                }
            }
            let mut best: Option<(&Value, usize)> = None;
            for (v, c) in counts {
                if best.is_none_or(|(_, b)| c > b) {
                    best = Some((v, c));
                }
            }
            Ok(Some(best.map_or(Value::Null, |(v, _)| v.clone())))
        }
        // SLIDING_WINDOW(arr, size, [step]): every run of `size` items, the
        // next starting `step` items later (1 by default); only whole
        // windows. PAIRWISE is SLIDING_WINDOW(arr, 2).
        "SLIDING_WINDOW" => {
            if args.len() < 2 || args.len() > 3 {
                return Err(DbError::ExecutionError(
                    "SLIDING_WINDOW requires 2-3 arguments: array, size, [step]".to_string(),
                ));
            }
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let arr = array_arg(name, &args[0], "the first")?;
            let positive = |v: Option<&Value>, what: &str| -> DbResult<usize> {
                match v {
                    None | Some(Value::Null) => Ok(1),
                    Some(v) => as_int(v)
                        .filter(|n| *n >= 1)
                        .map(|n| n as usize)
                        .ok_or_else(|| {
                            DbError::ExecutionError(format!(
                                "SLIDING_WINDOW: {what} must be an integer >= 1"
                            ))
                        }),
                }
            };
            let size = positive(args.get(1), "size")?;
            let step = positive(args.get(2), "step")?;
            if arr.len() < size {
                return Ok(Some(Value::Array(Vec::new())));
            }
            let windows = (arr.len() - size) / step + 1;
            if windows.saturating_mul(size) > MAX_WINDOW_ITEMS {
                return Err(DbError::ExecutionError(format!(
                    "SLIDING_WINDOW: {windows} windows of {size} would hold more than \
                     {MAX_WINDOW_ITEMS} items"
                )));
            }
            Ok(Some(Value::Array(
                (0..windows)
                    .map(|w| Value::Array(arr[w * step..w * step + size].to_vec()))
                    .collect(),
            )))
        }
        // TOP_K(arr, k, [key path | null], ["desc" | "asc"]); the lambda
        // form `TOP_K(arr, k, x -> key, order?)` is the executor's.
        "TOP_K" if (2..=4).contains(&args.len()) => Ok(Some(top_k_array(&args[0], &args[1..])?)),
        "TOP_K" => Err(DbError::ExecutionError("TOP_K requires 2-4 arguments: array, k, [key: a path or a lambda], [order: \"desc\" (default) or \"asc\"]".into())),
        "FILTER_MAP" => Err(DbError::ExecutionError("FILTER_MAP requires two lambdas".into())),
        "PAIRWISE" => {
            check_args(name, args, 1)?;
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let arr = array_arg(name, &args[0], "the")?;
            Ok(Some(Value::Array(
                arr.windows(2).map(|w| Value::Array(w.to_vec())).collect(),
            )))
        }
        "TRANSPOSE" => {
            check_args(name, args, 1)?;
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let rows = array_arg(name, &args[0], "the")?;
            let mut width = 0;
            for row in rows {
                match row {
                    Value::Array(r) => width = width.max(r.len()),
                    _ => {
                        return Err(DbError::ExecutionError(
                            "TRANSPOSE: argument must be an array of arrays".to_string(),
                        ))
                    }
                }
            }
            // Ragged rows are padded with null, so the output is rows × width
            // cells whatever the input held.
            if rows.len().saturating_mul(width) > MAX_TRANSPOSE_CELLS {
                return Err(DbError::ExecutionError(format!(
                    "TRANSPOSE: result would exceed {MAX_TRANSPOSE_CELLS} cells"
                )));
            }
            let out = (0..width)
                .map(|c| {
                    Value::Array(
                        rows.iter()
                            .map(|r| match r {
                                Value::Array(r) => r.get(c).cloned().unwrap_or(Value::Null),
                                _ => Value::Null,
                            })
                            .collect(),
                    )
                })
                .collect();
            Ok(Some(Value::Array(out)))
        }
        "SHUFFLE" => {
            check_args(name, args, 1)?;
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            use rand::seq::SliceRandom;
            let mut arr = array_arg(name, &args[0], "the")?.clone();
            arr.shuffle(&mut rand::thread_rng());
            Ok(Some(Value::Array(arr)))
        }
        _ => FieldOp::from_name(name).map(|op| op.by_path(name, args)).transpose(),
    }
}

/// Operations that can read their keys directly from the input. Field paths
/// and simple lambda reads have different lookup rules, but share the fold.
#[derive(Clone, Copy, PartialEq)]
pub(in crate::sdbql::executor) enum FieldOp {
    Sum,
    Partition,
    Min,
    Max,
    Key,
    Count,
    Distinct,
    CountDistinct,
}

impl FieldOp {
    pub(in crate::sdbql::executor) fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "SUM_BY" => Self::Sum,
            "PARTITION" => Self::Partition,
            "MIN_BY" => Self::Min,
            "MAX_BY" => Self::Max,
            "KEY_BY" => Self::Key,
            "COUNT_BY" => Self::Count,
            "DISTINCT_BY" | "ARRAY_UNIQUE_BY" => Self::Distinct,
            "COUNT_DISTINCT_BY" => Self::CountDistinct,
            _ => return None,
        })
    }

    pub(in crate::sdbql::executor) fn by_path<T: std::borrow::Borrow<Value>>(
        self,
        name: &str,
        args: &[T],
    ) -> DbResult<Value> {
        let distinct = matches!(self, Self::Distinct | Self::CountDistinct);
        let object = matches!(self, Self::Key | Self::Count);
        if args.len() != 2 && !(self == Self::Count && args.len() == 1) {
            let message = match self {
                Self::Distinct | Self::CountDistinct => {
                    "DISTINCT_BY requires 2 arguments: array, key (an attribute path or a lambda)"
                        .to_string()
                }
                Self::Key => "KEY_BY requires 2 arguments".to_string(),
                Self::Count => "COUNT_BY requires 1-2 arguments".to_string(),
                Self::Min | Self::Max => format!("{name} requires 2 argument(s)"),
                _ => format!("{name} requires 2 arguments: array, an attribute path or a lambda"),
            };
            return Err(DbError::ExecutionError(message));
        }
        let path = args.get(1).and_then(|v| v.borrow().as_str());
        let invalid_path = || {
            let label = if distinct { "DISTINCT_BY" } else { name };
            DbError::ExecutionError(format!(
                "{label}: second argument must be an attribute path or a lambda"
            ))
        };
        // KEY_BY and COUNT_BY validate the path even for a null input.
        if object && args.len() == 2 && path.is_none() {
            return Err(invalid_path());
        }
        let input = args[0].borrow();
        if input.is_null() {
            return Ok(Value::Null);
        }
        let arr = array_arg(name, input, "the first")?;
        if args.len() == 1 {
            return Ok(self.apply(arr, |v| v));
        }
        let path = path.ok_or_else(invalid_path)?;
        Ok(self.apply(arr, |v| {
            super::misc::lookup_path(v, path).unwrap_or(&Value::Null)
        }))
    }

    pub(in crate::sdbql::executor) fn apply<'a>(
        self,
        arr: &'a [Value],
        key_of: impl Fn(&'a Value) -> &'a Value,
    ) -> Value {
        match self {
            Self::Sum => {
                let mut sum = super::math::NumberSum::default();
                for item in arr {
                    sum.push(key_of(item));
                }
                sum.finish()
            }
            Self::Partition => {
                let mut split = Partition::default();
                for item in arr {
                    split.push(to_bool(key_of(item)), item.clone());
                }
                split.finish()
            }
            Self::Min | Self::Max => {
                let want = if self == Self::Min {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                };
                let mut best = None;
                for item in arr {
                    keep_extreme(&mut best, key_of(item), item, want);
                }
                best.map_or(Value::Null, |(_, item)| item.clone())
            }
            Self::Count => {
                let mut out = serde_json::Map::new();
                for item in arr {
                    count_by_insert(&mut out, key_of(item));
                }
                Value::Object(out)
            }
            Self::Key => {
                // Keep only positions until the last row per key is known.
                let mut out = serde_json::Map::new();
                for (i, item) in arr.iter().enumerate() {
                    key_by_insert(&mut out, key_of(item), Value::from(i));
                }
                for slot in out.values_mut() {
                    *slot = arr[slot.as_u64().unwrap() as usize].clone();
                }
                Value::Object(out)
            }
            Self::Distinct => DistinctOutput::Values.apply(arr, key_of),
            Self::CountDistinct => DistinctOutput::Count.apply(arr, key_of),
        }
    }
}

/// Keep the keys and rows borrowed until the winners have been selected.
pub(crate) fn top_k_array(input: &Value, options: &[Value]) -> DbResult<Value> {
    if input.is_null() {
        return Ok(Value::Null);
    }
    let arr = array_arg("TOP_K", input, "the first")?;
    let path = match options.get(1) {
        None | Some(Value::Null) => None,
        Some(Value::String(p)) => Some(p.as_str()),
        _ => {
            return Err(DbError::ExecutionError(
                "TOP_K: the key is an attribute path or a lambda".into(),
            ))
        }
    };
    let keyed = arr.iter().map(|item| {
        let key = match path {
            None => item,
            Some(p) => super::misc::lookup_path(item, p).unwrap_or(&Value::Null),
        };
        (key, item)
    });
    top_k(keyed, &options[0], options.get(2))
}

/// The `k` items with the largest keys (`order` "desc", the default) or the
/// smallest ("asc"), best first; of equal keys the earlier item. A
/// selection then a sort of the `k` (card #1144): O(n + k log k), where
/// sorting everything is O(n log n).
pub fn top_k<T: std::borrow::Borrow<Value>>(
    keyed: impl IntoIterator<Item = (T, T)>,
    k: &Value,
    order: Option<&Value>,
) -> DbResult<Value> {
    let k = as_int(k)
        .filter(|k| *k >= 0)
        .ok_or_else(|| DbError::ExecutionError("TOP_K: k must be an integer >= 0".to_string()))?
        as usize;
    let desc = match order {
        None | Some(Value::Null) => true,
        Some(Value::String(o)) if o.eq_ignore_ascii_case("desc") => true,
        Some(Value::String(o)) if o.eq_ignore_ascii_case("asc") => false,
        Some(other) => {
            return Err(DbError::ExecutionError(format!(
                "TOP_K: the order is \"desc\" or \"asc\", not {other}"
            )))
        }
    };
    let mut items: Vec<(T, usize, T)> = keyed
        .into_iter()
        .enumerate()
        .map(|(i, (key, item))| (key, i, item))
        .collect();
    let by = |a: &(T, usize, T), b: &(T, usize, T)| {
        let o = compare_values(a.0.borrow(), b.0.borrow());
        (if desc { o.reverse() } else { o }).then(a.1.cmp(&b.1))
    };
    if k == 0 {
        return Ok(Value::Array(Vec::new()));
    }
    if k < items.len() {
        items.select_nth_unstable_by(k - 1, by);
        items.truncate(k);
    }
    items.sort_by(by);
    Ok(Value::Array(
        items
            .into_iter()
            .map(|(_, _, item)| item.borrow().clone())
            .collect(),
    ))
}

/// Most items SLIDING_WINDOW returns across its windows.
const MAX_WINDOW_ITEMS: usize = 10_000_000;

/// `PARTITION`'s two sides, in order.
#[derive(Default)]
pub struct Partition {
    pass: Vec<Value>,
    fail: Vec<Value>,
}

impl Partition {
    pub fn push(&mut self, pass: bool, item: Value) {
        if pass {
            self.pass.push(item);
        } else {
            self.fail.push(item);
        }
    }

    pub fn finish(self) -> Value {
        let mut out = serde_json::Map::new();
        out.insert("pass".to_string(), Value::Array(self.pass));
        out.insert("fail".to_string(), Value::Array(self.fail));
        Value::Object(out)
    }
}

pub fn keep_extreme<K: std::borrow::Borrow<Value>, T>(
    best: &mut Option<(K, T)>,
    key: K,
    item: T,
    want: std::cmp::Ordering,
) {
    if key.borrow().is_null() {
        return;
    }
    let better = match best {
        None => true,
        Some((best_key, _)) => compare_values(key.borrow(), best_key.borrow()) == want,
    };
    if better {
        *best = Some((key, item));
    }
}

/// Most cells `TRANSPOSE` will build.
const MAX_TRANSPOSE_CELLS: usize = 10_000_000;

/// The object key for a `KEY_BY` / `COUNT_BY` key: its string form (`2.0`
/// is `"2"`), or `None` for null, which is skipped.
fn object_key(key: &Value) -> Option<Cow<'_, str>> {
    (!key.is_null()).then(|| super::string::text_of(key))
}

/// One step of `KEY_BY`: the last item with a given key wins.
pub fn key_by_insert(out: &mut serde_json::Map<String, Value>, key: &Value, item: Value) {
    if let Some(k) = object_key(key) {
        if let Some(slot) = out.get_mut(k.as_ref()) {
            *slot = item;
        } else {
            out.insert(k.into_owned(), item);
        }
    }
}

/// One step of `COUNT_BY`.
pub fn count_by_insert(out: &mut serde_json::Map<String, Value>, key: &Value) {
    if let Some(k) = object_key(key) {
        if let Some(slot) = out.get_mut(k.as_ref()) {
            *slot = Value::from(slot.as_u64().unwrap_or(0) + 1);
        } else {
            out.insert(k.into_owned(), Value::from(1));
        }
    }
}

fn flatten_array(arr: &[Value], depth: usize) -> Vec<Value> {
    if depth == 0 {
        return arr.to_vec();
    }
    let mut result = Vec::with_capacity(arr.len());
    flatten_into(arr, depth, &mut result);
    result
}

fn flatten_into(arr: &[Value], depth: usize, out: &mut Vec<Value>) {
    if depth == 0 {
        out.extend_from_slice(arr);
        return;
    }
    for item in arr {
        if let Value::Array(inner) = item {
            flatten_into(inner, depth - 1, out);
        } else {
            out.push(item.clone());
        }
    }
}

fn check_args(name: &str, args: &[Value], expected: usize) -> DbResult<()> {
    if args.len() != expected {
        return Err(DbError::ExecutionError(format!(
            "{} requires {} argument(s)",
            name, expected
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args)
            .unwrap_or_else(|e| panic!("{name}: {e}"))
            .unwrap_or_else(|| panic!("{name} not handled"))
    }

    #[test]
    fn borrowed_sets_match_cached_and_owned_values() {
        let first = json!([1,1.0,2,{"x":3},[4],0,null]);
        let set = Arc::new(Probes::default());
        for second in [
            json!([]),
            json!([1.0,1.0,{"x":3.0},[4.0],-0.0,null]),
            json!([5, 6]),
        ] {
            let pair = [&first, &second];
            for name in ["CONTAINS_ANY", "CONTAINS_ALL", "INTERSECTION_COUNT"] {
                let plain = set_call(name, &pair, SetOutput::Normal, |_| None).unwrap();
                assert_eq!(
                    plain,
                    set_call(name, &pair, SetOutput::Normal, |i| (i == 0)
                        .then(|| set.clone()))
                    .unwrap()
                );
                if name == "INTERSECTION_COUNT" {
                    let common =
                        set_call("INTERSECTION", &pair, SetOutput::Normal, |_| None).unwrap();
                    assert_eq!(plain, json!(common.as_array().unwrap().len()));
                }
            }
        }
        let pair = [json!([3, 3, 2, 1, 1]), json!([2.0])];
        assert_eq!(
            set_call("REMOVE_VALUES", &pair, SetOutput::Normal, |_| None).unwrap(),
            json!([3, 3, 1, 1])
        );
        assert_eq!(
            set_call("MINUS", &pair, SetOutput::Normal, |_| None).unwrap(),
            json!([3, 1])
        );
    }

    #[test]
    fn contains_any_and_all() {
        let any = |a: Value, b: Value| call("CONTAINS_ANY", &[a, b]);
        let all = |a: Value, b: Value| call("CONTAINS_ALL", &[a, b]);
        assert_eq!(any(json!([1, 2, 3]), json!([3, 9])), json!(true));
        assert_eq!(any(json!([1, 2, 3]), json!([8, 9])), json!(false));
        assert_eq!(all(json!([1, 2, 3]), json!([3, 1])), json!(true));
        assert_eq!(all(json!([1, 2, 3]), json!([3, 9])), json!(false));
        // No value: in nothing, and in everything.
        assert_eq!(any(json!([1]), json!([])), json!(false));
        assert_eq!(all(json!([1]), json!([])), json!(true));
        assert_eq!(all(json!([]), json!([])), json!(true));
        // Equality is the query's: 1 is 1.0, arrays and objects by value.
        assert_eq!(any(json!([1]), json!([1.0])), json!(true));
        assert_eq!(
            all(
                json!([[1, 2], {"a": 1}, null]),
                json!([{"a": 1}, [1, 2], null])
            ),
            json!(true)
        );
        assert_eq!(any(json!(["1"]), json!([1])), json!(false));
        // Past a few values a set answers, and answers the same.
        let many: Vec<Value> = (0..200).map(Value::from).collect();
        assert_eq!(all(json!(many), json!([199, 0, 57.0])), json!(true));
        assert_eq!(all(json!(many), json!([199, 200])), json!(false));
        assert_eq!(any(json!(many), json!([-1, 200, 3])), json!(true));
        assert_eq!(any(json!(many), json!([-1, 200])), json!(false));
        // In a text: parts of it.
        assert_eq!(
            any(json!("hello world"), json!(["xyz", "wor"])),
            json!(true)
        );
        assert_eq!(
            all(json!("hello world"), json!(["hello", "wor"])),
            json!(true)
        );
        assert_eq!(
            all(json!("hello world"), json!(["hello", "xyz"])),
            json!(false)
        );
        assert_eq!(all(json!("hello"), json!([""])), json!(true));
        // Null in, null out.
        assert_eq!(any(Value::Null, json!([1])), Value::Null);
        assert_eq!(all(json!([1]), Value::Null), Value::Null);
        for (args, said) in [
            (
                vec![json!("abc"), json!([1])],
                "only texts can be looked for, not number",
            ),
            (
                vec![json!(5), json!([1])],
                "must be an array or a text, not number",
            ),
            (
                vec![json!([1]), json!(1)],
                "the values to look for must be an array",
            ),
            (vec![json!([1])], "requires 2 arguments"),
        ] {
            for name in ["CONTAINS_ANY", "CONTAINS_ALL"] {
                let err = evaluate(name, &args).unwrap_err().to_string();
                assert!(err.contains(said) && err.contains(name), "{err}");
            }
        }
    }

    #[test]
    fn lambda_functions_ask_for_their_lambda() {
        for name in ["TAKE_WHILE", "DROP_WHILE", "FIND_INDEX"] {
            let err = evaluate(name, &[json!([1]), json!(1)])
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&format!("{name}(array, x -> condition)")),
                "{err}"
            );
        }
    }

    #[test]
    fn min_by_and_max_by_with_a_path() {
        let items = json!([
            {"n": "a", "p": 3},
            {"n": "b", "p": 1},
            {"n": "c"},
            {"n": "d", "p": 9},
            {"n": "e", "p": 1}
        ]);
        assert_eq!(
            call("MIN_BY", &[items.clone(), json!("p")])["n"],
            json!("b")
        );
        assert_eq!(call("MAX_BY", &[items, json!("p")])["n"], json!("d"));
        assert_eq!(call("MIN_BY", &[json!([]), json!("p")]), Value::Null);
        assert_eq!(call("MIN_BY", &[Value::Null, json!("p")]), Value::Null);
        assert_eq!(
            call("MIN_BY", &[json!([{"p": null}]), json!("p")]),
            Value::Null,
            "only null keys: nothing to pick"
        );
        assert!(evaluate("MIN_BY", &[json!([1]), json!(1)]).is_err());
        assert!(evaluate("MIN_BY", &[json!("x"), json!("p")]).is_err());
    }

    #[test]
    fn distinct_by_keeps_the_first_of_each_key() {
        let events = json!([
            {"user": "a", "n": 1}, {"user": "b", "n": 2}, {"user": "a", "n": 3},
            {"n": 4}, {"user": null, "n": 5}, {"user": 1, "n": 6}, {"user": "1", "n": 7}
        ]);
        let ns: Vec<Value> = call("DISTINCT_BY", &[events, json!("user")])
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["n"].clone())
            .collect();
        // a, b, the missing/null key once, 1 and "1" apart.
        assert_eq!(ns, vec![json!(1), json!(2), json!(4), json!(6), json!(7)]);
        let nested = json!([{"u": {"id": 1}, "n": 1}, {"u": {"id": 1}, "n": 2}]);
        assert_eq!(
            call("DISTINCT_BY", &[nested, json!("u.id")])
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(call("DISTINCT_BY", &[Value::Null, json!("u")]), Value::Null);
    }

    #[test]
    fn as_int_accepts_integral_floats() {
        assert_eq!(as_int(&json!(3)), Some(3));
        assert_eq!(as_int(&json!(3.0)), Some(3));
        assert_eq!(as_int(&json!(-2.0)), Some(-2));
        assert_eq!(as_int(&json!(2.5)), None);
        assert_eq!(as_int(&json!("3")), None);
        assert_eq!(as_int(&Value::Null), None);
        assert_eq!(as_int(&json!(u64::MAX)), Some(i64::MAX));
        assert_eq!(as_int(&json!(1e300)), None);
    }

    #[test]
    fn integer_arguments_computed_as_floats() {
        let a = json!([1, 2, 3, 4, 5]);
        assert_eq!(call("TAKE", &[a.clone(), json!(2.0)]), json!([1, 2]));
        assert_eq!(call("DROP", &[a.clone(), json!(3.0)]), json!([4, 5]));
        assert_eq!(call("SKIP", &[a.clone(), json!(3.0)]), json!([4, 5]));
        assert_eq!(call("SLICE", &[a.clone(), json!(2.0)]), json!([3, 4, 5]));
        assert_eq!(
            call("CHUNK", &[a.clone(), json!(2.0)]),
            json!([[1, 2], [3, 4], [5]])
        );
        assert_eq!(call("NTH", &[a, json!(-1.0)]), json!(5));
    }

    #[test]
    fn slice_negative_length_is_an_end_offset() {
        let a = json!([1, 2, 3, 4, 5]);
        assert_eq!(
            call("SLICE", &[a.clone(), json!(0), json!(-2)]),
            json!([1, 2, 3])
        );
        assert_eq!(
            call("SLICE", &[a.clone(), json!(1), json!(-1)]),
            json!([2, 3, 4])
        );
        assert_eq!(call("SLICE", &[a.clone(), json!(4), json!(-3)]), json!([]));
        assert_eq!(call("SLICE", &[a, json!(-2), json!(1)]), json!([4]));
    }

    #[test]
    fn length_and_count_follow_aql() {
        for f in ["LENGTH", "COUNT"] {
            assert_eq!(call(f, &[json!([1, 2])]), json!(2));
            assert_eq!(call(f, &[json!({"a": 1})]), json!(1));
            assert_eq!(call(f, &[json!("héllo")]), json!(5));
            assert_eq!(call(f, &[Value::Null]), json!(0));
            assert_eq!(call(f, &[json!(true)]), json!(1));
            assert_eq!(call(f, &[json!(false)]), json!(0));
            assert_eq!(call(f, &[json!(1234)]), json!(4));
            assert_eq!(call(f, &[json!(-1.5)]), json!(4));
        }
    }

    #[test]
    fn last_of_null_is_null() {
        assert_eq!(call("LAST", &[Value::Null]), Value::Null);
    }

    #[test]
    fn unique_flags_on_push_append_unshift() {
        assert_eq!(
            call("PUSH", &[json!([1, 2]), json!(2), json!(true)]),
            json!([1, 2])
        );
        assert_eq!(call("PUSH", &[json!([1, 2]), json!(2)]), json!([1, 2, 2]));
        assert_eq!(
            call("APPEND", &[json!([1, 2]), json!([2, 3, 3]), json!(true)]),
            json!([1, 2, 3])
        );
        assert_eq!(
            call("APPEND", &[json!([1]), json!([2]), json!(false)]),
            json!([1, 2])
        );
        // Variadic form still appends every argument.
        assert_eq!(
            call("APPEND", &[json!([1]), json!(2), json!(3), json!(4)]),
            json!([1, 2, 3, 4])
        );
        assert_eq!(
            call("UNSHIFT", &[json!([1, 2]), json!(1), json!(true)]),
            json!([1, 2])
        );
        assert_eq!(
            call("UNSHIFT", &[json!([1, 2]), json!(0), json!(false)]),
            json!([0, 1, 2])
        );
        assert_eq!(
            call("UNSHIFT", &[json!([3]), json!(1), json!(2)]),
            json!([1, 2, 3])
        );
    }

    #[test]
    fn set_operations_are_nary_and_distinct() {
        assert_eq!(
            call("INTERSECTION", &[json!([1, 1, 2, 3]), json!([1, 2, 2])]),
            json!([1, 2])
        );
        assert_eq!(
            call("MINUS", &[json!([1, 2, 2, 3, 4]), json!([2]), json!([4])]),
            json!([1, 3])
        );
        assert_eq!(
            call(
                "OUTERSECTION",
                &[json!([1, 2]), json!([2, 3]), json!([3, 4])]
            ),
            json!([1, 4])
        );
        assert_eq!(
            call("OUTERSECTION", &[json!([1, 2]), json!([2, 3])]),
            json!([1, 3])
        );
        assert_eq!(
            call("UNION_DISTINCT", &[json!([1, 2]), json!([2, 3])]),
            json!([1, 2, 3])
        );
    }

    #[test]
    fn position_follows_aql() {
        let a = json!([10, 20, 30]);
        assert_eq!(call("POSITION", &[a.clone(), json!(20)]), json!(true));
        assert_eq!(call("POSITION", &[a.clone(), json!(40)]), json!(false));
        assert_eq!(
            call("POSITION", &[a.clone(), json!(20), json!(true)]),
            json!(1)
        );
        assert_eq!(
            call("POSITION", &[a.clone(), json!(40), json!(true)]),
            json!(-1)
        );
        assert_eq!(call("INDEX_OF", &[a, json!(30)]), json!(2));
    }

    #[test]
    fn sorted_unique_and_removals() {
        assert_eq!(
            call("SORTED_UNIQUE", &[json!([3, 1, 2, 2, 1])]),
            json!([1, 2, 3])
        );
        assert_eq!(
            call("REMOVE_VALUE", &[json!([1, 2, 1, 3, 1]), json!(1)]),
            json!([2, 3])
        );
        assert_eq!(
            call(
                "REMOVE_VALUE",
                &[json!([1, 2, 1, 3, 1]), json!(1), json!(2)]
            ),
            json!([2, 3, 1])
        );
        assert_eq!(
            call("REMOVE_VALUES", &[json!([1, 2, 3, 4]), json!([2, 4])]),
            json!([1, 3])
        );
        assert_eq!(
            call("REMOVE_NTH", &[json!([1, 2, 3]), json!(1)]),
            json!([1, 3])
        );
        assert_eq!(
            call("REMOVE_NTH", &[json!([1, 2, 3]), json!(-1)]),
            json!([1, 2])
        );
        assert_eq!(
            call("REMOVE_NTH", &[json!([1, 2, 3]), json!(9)]),
            json!([1, 2, 3])
        );
    }

    #[test]
    fn replace_nth_pads() {
        let a = json!(["a", "b", "c"]);
        assert_eq!(
            call("REPLACE_NTH", &[a.clone(), json!(1), json!("z")]),
            json!(["a", "z", "c"])
        );
        assert_eq!(
            call("REPLACE_NTH", &[a.clone(), json!(-1), json!("z")]),
            json!(["a", "b", "z"])
        );
        assert_eq!(
            call("REPLACE_NTH", &[a.clone(), json!(3), json!("z")]),
            json!(["a", "b", "c", "z"])
        );
        assert_eq!(
            call(
                "REPLACE_NTH",
                &[a.clone(), json!(5), json!("z"), json!("y")]
            ),
            json!(["a", "b", "c", "y", "y", "z"])
        );
        assert!(evaluate("REPLACE_NTH", &[a, json!(i64::MAX), json!(1)]).is_err());
    }

    #[test]
    fn jaccard_and_interleave() {
        assert_eq!(
            call("JACCARD", &[json!([1, 2, 3]), json!([2, 3, 4])]),
            json!(0.5)
        );
        assert_eq!(call("JACCARD", &[json!([]), json!([])]), json!(1.0));
        assert_eq!(
            call("INTERLEAVE", &[json!([1, 1, 1]), json!([2, 2]), json!([3])]),
            json!([1, 2, 3, 1, 2, 1])
        );
    }

    #[test]
    fn key_by_and_count_by_with_paths() {
        let users = json!([
            {"_key": "a", "team": "red"},
            {"_key": "b", "team": "blue"},
            {"_key": "c", "team": "red"},
            {"_key": "d"}
        ]);
        let by_key = call("KEY_BY", &[users.clone(), json!("_key")]);
        assert_eq!(by_key["c"]["team"], json!("red"));
        assert_eq!(by_key.as_object().unwrap().len(), 4);
        // Last one wins; a missing key is skipped.
        let by_team = call("KEY_BY", &[users.clone(), json!("team")]);
        assert_eq!(by_team["red"]["_key"], json!("c"));
        assert_eq!(by_team.as_object().unwrap().len(), 2);
        assert_eq!(
            call("COUNT_BY", &[users, json!("team")]),
            json!({"red": 2, "blue": 1})
        );
        assert_eq!(
            call("COUNT_BY", &[json!(["x", "y", "x", null, 1, 1.0])]),
            json!({"x": 2, "y": 1, "1": 2})
        );
        assert_eq!(call("KEY_BY", &[Value::Null, json!("a")]), Value::Null);
        assert!(evaluate("KEY_BY", &[json!([1])]).is_err());
    }

    #[test]
    fn mode_pairwise_transpose_shuffle() {
        assert_eq!(call("MODE", &[json!([3, 1, 3, 2, 1, 3])]), json!(3));
        assert_eq!(
            call("MODE", &[json!(["a", "b", "b", "a"])]),
            json!("a"),
            "tie: first seen"
        );
        assert_eq!(call("MODE", &[json!([null, null, 2])]), json!(2));
        assert_eq!(call("MODE", &[json!([])]), Value::Null);
        assert_eq!(
            call("PAIRWISE", &[json!([1, 2, 3])]),
            json!([[1, 2], [2, 3]])
        );
        assert_eq!(call("PAIRWISE", &[json!([1])]), json!([]));
        assert_eq!(
            call("TRANSPOSE", &[json!([[1, 2, 3], [4, 5]])]),
            json!([[1, 4], [2, 5], [3, null]])
        );
        assert_eq!(call("TRANSPOSE", &[json!([])]), json!([]));
        assert!(evaluate("TRANSPOSE", &[json!([1, 2])]).is_err());
        let shuffled = call("SHUFFLE", &[json!([1, 2, 3, 4, 5])]);
        let mut sorted: Vec<i64> = shuffled
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_i64().unwrap())
            .collect();
        sorted.sort();
        assert_eq!(sorted, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn windows_sums_and_partitions() {
        assert_eq!(
            call("SLIDING_WINDOW", &[json!([1, 2, 3, 4, 5]), json!(3)]),
            json!([[1, 2, 3], [2, 3, 4], [3, 4, 5]])
        );
        assert_eq!(
            call(
                "SLIDING_WINDOW",
                &[json!([1, 2, 3, 4, 5]), json!(2), json!(2)]
            ),
            json!([[1, 2], [3, 4]])
        );
        assert_eq!(
            call("SLIDING_WINDOW", &[json!([1, 2, 3]), json!(2)]),
            call("PAIRWISE", &[json!([1, 2, 3])])
        );
        assert_eq!(call("SLIDING_WINDOW", &[json!([1]), json!(2)]), json!([]));
        assert!(evaluate("SLIDING_WINDOW", &[json!([1]), json!(0)]).is_err());
        let items = json!([
            {"qty": 2, "on": true}, {"qty": 3}, {"qty": "x", "on": false}, {"qty": 0.5}
        ]);
        assert_eq!(call("SUM_BY", &[items.clone(), json!("qty")]), json!(5.5));
        assert_eq!(call("SUM_BY", &[json!([]), json!("qty")]), json!(0));
        assert_eq!(
            call("PARTITION", &[items, json!("on")]),
            json!({
                "pass": [{"qty": 2, "on": true}],
                "fail": [{"qty": 3}, {"qty": "x", "on": false}, {"qty": 0.5}]
            })
        );
    }
}
