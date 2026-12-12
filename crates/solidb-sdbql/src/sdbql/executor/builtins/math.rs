//! Math functions for SDBQL.
//!
//! FLOOR, CEIL, ROUND, ABS, SQRT, POW, LOG, SIN, COS, TAN, etc., plus the
//! array statistics (SUM, AVG, MEDIAN, PERCENTILE, VARIANCE, STDDEV, ...).
//!
//! A result that is not a finite number (`POW(10, 400)`, `POW(-8, 1/3)`) is
//! `null`: JSON has no representation for it, and the old `f as i64`
//! fallback turned it into `i64::MAX` or `0`.

use super::array::as_int;
use crate::error::{DbError, DbResult};
use crate::sdbql::executor::compare_values;
use crate::sdbql::executor::exact_sum::ExactSum;
use serde_json::Value;

/// Past ±308 decimals the scale factor under- or overflows an f64, so a
/// larger `ROUND` precision cannot change the result.
const MAX_ROUND_DECIMALS: i64 = 308;

/// Evaluate math functions
pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    match name {
        "FLOOR" => unary(name, args, f64::floor),
        "CEIL" | "CEILING" => unary(name, args, f64::ceil),
        "TRUNC" | "TRUNCATE" => unary(name, args, f64::trunc),
        "ROUND" => {
            if args.is_empty() || args.len() > 3 {
                return Err(DbError::ExecutionError(
                    "ROUND requires 1-3 arguments: number, [decimals], [mode]".to_string(),
                ));
            }
            let x = get_number(&args[0], name)?;
            let decimals = match args.get(1) {
                None | Some(Value::Null) => 0,
                Some(v) => as_int(v).ok_or_else(|| {
                    DbError::ExecutionError("ROUND: decimals must be an integer".to_string())
                })?,
            }
            .clamp(-MAX_ROUND_DECIMALS, MAX_ROUND_DECIMALS);
            match args.get(2) {
                None | Some(Value::Null) => Ok(Some(num(round_to(x, decimals)))),
                Some(Value::String(m)) => {
                    let mode = RoundMode::parse(m).ok_or_else(|| {
                        DbError::ExecutionError(format!(
                            "ROUND: unknown mode '{m}' (half_up, half_down, half_even, up, \
                             down, ceil, floor)"
                        ))
                    })?;
                    Ok(Some(num(round_decimal(x, decimals, mode))))
                }
                Some(_) => Err(DbError::ExecutionError(
                    "ROUND: mode must be a string".to_string(),
                )),
            }
        }
        "CBRT" => unary(name, args, f64::cbrt),
        "HYPOT" => {
            if args.is_empty() {
                return Err(DbError::ExecutionError(
                    "HYPOT requires at least 1 argument".to_string(),
                ));
            }
            let mut acc = 0f64;
            for v in args {
                acc = acc.hypot(get_number(v, name)?);
            }
            Ok(Some(num(acc)))
        }
        "GCD" | "LCM" => {
            if args.len() < 2 {
                return Err(DbError::ExecutionError(format!(
                    "{name} requires at least 2 arguments"
                )));
            }
            let mut acc: Option<u64> = None;
            for v in args {
                if v.is_null() {
                    return Ok(Some(Value::Null));
                }
                let n = as_int(v)
                    .ok_or_else(|| {
                        DbError::ExecutionError(format!("{name}: arguments must be integers"))
                    })?
                    .unsigned_abs();
                acc = Some(match acc {
                    None => n,
                    Some(a) if name == "GCD" => gcd(a, n),
                    Some(a) => {
                        if a == 0 || n == 0 {
                            0
                        } else {
                            (a / gcd(a, n)).checked_mul(n).ok_or_else(|| {
                                DbError::ExecutionError("LCM: result overflows".to_string())
                            })?
                        }
                    }
                });
            }
            let r = acc.unwrap_or(0);
            Ok(Some(match i64::try_from(r) {
                Ok(i) => Value::from(i),
                Err(_) => Value::from(r),
            }))
        }
        // An integer stays one (SQL's ABS): `ABS(-3)` is `3`, not `3.0`.
        "ABS" => match args {
            [Value::Number(n)] if n.is_u64() => Ok(Some(args[0].clone())),
            [Value::Number(n)] if n.is_i64() => {
                Ok(Some(match n.as_i64().and_then(i64::checked_abs) {
                    Some(i) => Value::from(i),
                    // |i64::MIN| is a u64.
                    None => Value::from(n.as_i64().unwrap_or(0).unsigned_abs()),
                }))
            }
            _ => unary(name, args, f64::abs),
        },
        "SIGN" => {
            check_args(name, args, 1)?;
            let x = get_number(&args[0], name)?;
            let sign: i64 = if x > 0.0 {
                1
            } else if x < 0.0 {
                -1
            } else {
                0
            };
            Ok(Some(Value::Number(sign.into())))
        }
        "SQRT" => {
            check_args(name, args, 1)?;
            let x = get_number(&args[0], name)?;
            if x < 0.0 {
                return Err(DbError::ExecutionError(
                    "SQRT: argument must be non-negative".to_string(),
                ));
            }
            Ok(Some(num(x.sqrt())))
        }
        "POW" | "POWER" => {
            if args.len() != 2 {
                return Err(DbError::ExecutionError(
                    "POW requires 2 arguments: base, exponent".to_string(),
                ));
            }
            // Integers to a whole power stay an integer while the result
            // is exact in a float too (|r| <= 2^53): `POW(2, 10)` is `1024`.
            if let (Some(b), Some(e)) = (args[0].as_i64(), args[1].as_u64()) {
                if let Some(r) = u32::try_from(e).ok().and_then(|e| b.checked_pow(e)) {
                    if r.unsigned_abs() <= 1 << 53 {
                        return Ok(Some(Value::from(r)));
                    }
                }
            }
            let base = get_number(&args[0], name)?;
            let exp = get_number(&args[1], name)?;
            Ok(Some(num(base.powf(exp))))
        }
        "LOG" | "LN" => positive_log(name, args, "LOG", f64::ln),
        "LOG10" => positive_log(name, args, "LOG10", f64::log10),
        "LOG2" => positive_log(name, args, "LOG2", f64::log2),
        "EXP" => unary(name, args, f64::exp),
        "EXP2" => unary(name, args, f64::exp2),
        "SIN" => unary(name, args, f64::sin),
        "COS" => unary(name, args, f64::cos),
        "TAN" => unary(name, args, f64::tan),
        "ASIN" | "ACOS" => {
            check_args(name, args, 1)?;
            let x = get_number(&args[0], name)?;
            if !(-1.0..=1.0).contains(&x) {
                return Err(DbError::ExecutionError(format!(
                    "{}: argument must be between -1 and 1",
                    name
                )));
            }
            Ok(Some(num(if name == "ASIN" { x.asin() } else { x.acos() })))
        }
        "ATAN" => unary(name, args, f64::atan),
        "ATAN2" => {
            if args.len() != 2 {
                return Err(DbError::ExecutionError(
                    "ATAN2 requires 2 arguments: y, x".to_string(),
                ));
            }
            let y = get_number(&args[0], name)?;
            let x = get_number(&args[1], name)?;
            Ok(Some(num(y.atan2(x))))
        }
        "DEGREES" | "DEG" => unary(name, args, f64::to_degrees),
        "RADIANS" | "RAD" => unary(name, args, f64::to_radians),
        "PI" => Ok(Some(num(std::f64::consts::PI))),
        "E" => Ok(Some(num(std::f64::consts::E))),
        "MOD" => {
            if args.len() != 2 {
                return Err(DbError::ExecutionError(
                    "MOD requires 2 arguments: a, b".to_string(),
                ));
            }
            if args[0].is_null() || args[1].is_null() {
                return Ok(Some(Value::Null));
            }
            let a = get_number(&args[0], name)?;
            let b = get_number(&args[1], name)?;
            if b == 0.0 {
                return Err(DbError::ExecutionError(
                    "MOD: divisor cannot be 0".to_string(),
                ));
            }
            Ok(Some(num(a % b)))
        }
        "BIT_AND" => bit_binop(args, "BIT_AND", |a, b| a & b),
        "BIT_OR" => bit_binop(args, "BIT_OR", |a, b| a | b),
        "BIT_XOR" => bit_binop(args, "BIT_XOR", |a, b| a ^ b),
        "BIT_NEGATE" | "BIT_NOT" => {
            if args.len() != 1 {
                return Err(DbError::ExecutionError(
                    "BIT_NEGATE requires 1 argument".to_string(),
                ));
            }
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let a = as_int(&args[0]).ok_or_else(|| {
                DbError::ExecutionError("BIT_NEGATE: argument must be an integer".to_string())
            })?;
            Ok(Some(Value::Number(serde_json::Number::from(!a))))
        }
        "BIT_SHIFT_LEFT" => bit_binop(args, "BIT_SHIFT_LEFT", |a, b| {
            a.checked_shl(b.clamp(0, 63) as u32).unwrap_or(0)
        }),
        "BIT_SHIFT_RIGHT" => bit_binop(args, "BIT_SHIFT_RIGHT", |a, b| {
            a.checked_shr(b.clamp(0, 63) as u32).unwrap_or(0)
        }),
        "CLAMP" => {
            if args.len() != 3 {
                return Err(DbError::ExecutionError(
                    "CLAMP requires 3 arguments: value, min, max".to_string(),
                ));
            }
            if args.iter().any(Value::is_null) {
                return Ok(Some(Value::Null));
            }
            let v = get_number(&args[0], name)?;
            let lo = get_number(&args[1], name)?;
            let hi = get_number(&args[2], name)?;
            Ok(Some(num(v.clamp(lo.min(hi), lo.max(hi)))))
        }
        // The value comes back as given: an integer stays one.
        "MIN" | "MAX" if args.len() >= 2 && args.iter().all(|v| v.is_number() || v.is_null()) => {
            if args.iter().any(Value::is_null) {
                return Ok(Some(Value::Null));
            }
            let want_min = name == "MIN";
            let mut best: Option<&Value> = None;
            for v in args {
                let better = match best {
                    None => true,
                    Some(cur) => {
                        let (a, b) = (v.as_f64().unwrap_or(0.0), cur.as_f64().unwrap_or(0.0));
                        if want_min {
                            a < b
                        } else {
                            a > b
                        }
                    }
                };
                if better {
                    best = Some(v);
                }
            }
            Ok(Some(best.cloned().unwrap_or(Value::Null)))
        }
        // SQL's GREATEST / LEAST: any number of values, of any type, in the
        // type order of SORT (null < bool < number < string < array <
        // object); nulls are skipped, null only when every value is
        // (card #1133). The value comes back as given: an integer stays
        // one, a date stays its text.
        "GREATEST" | "LEAST" => {
            if args.is_empty() {
                return Err(DbError::ExecutionError(format!(
                    "{name} needs at least one value"
                )));
            }
            let greatest = name == "GREATEST";
            let best = args.iter().filter(|v| !v.is_null()).fold(
                None,
                |best: Option<&Value>, v| match best {
                    None => Some(v),
                    Some(cur) => {
                        let ord = compare_values(v, cur);
                        let better = if greatest {
                            ord == std::cmp::Ordering::Greater
                        } else {
                            ord == std::cmp::Ordering::Less
                        };
                        Some(if better { v } else { cur })
                    }
                },
            );
            Ok(Some(best.cloned().unwrap_or(Value::Null)))
        }
        // AQL: the smallest / largest non-null element in the type order
        // (null < bool < number < string < array < object), as given: an
        // integer stays one, like the MIN / MAX aggregates.
        "MIN" | "MINIMUM" | "MAX" | "MAXIMUM" if args.len() == 1 && args[0].is_array() => {
            let arr = args[0].as_array().unwrap();
            let want_min = name.starts_with("MIN");
            let mut best: Option<&Value> = None;
            for v in arr.iter().filter(|v| !v.is_null()) {
                let replace = match best {
                    None => true,
                    Some(cur) => {
                        let ord = compare_values(v, cur);
                        if want_min {
                            ord == std::cmp::Ordering::Less
                        } else {
                            ord == std::cmp::Ordering::Greater
                        }
                    }
                };
                if replace {
                    best = Some(v);
                }
            }
            Ok(Some(best.cloned().unwrap_or(Value::Null)))
        }
        "SUM" if args.len() == 1 && args[0].is_array() => {
            // Exact, rounded once: what `COLLECT … AGGREGATE SUM` gives. The
            // sign of a zero is the running sum's, which started at -0.0:
            // `-0.0` for no numbers or only `-0.0`s, else `+0.0`.
            // Integers add to an integer (`0` for no number at all).
            let arr = args[0].as_array().unwrap();
            let mut sum = ExactSum::default();
            let mut negative_zero = true;
            for n in arr.iter().filter_map(|v| v.as_number()) {
                if let Some(x) = n.as_f64() {
                    negative_zero &= x == 0.0 && x.is_sign_negative();
                }
                sum.add_number(n);
            }
            Ok(Some(sum.integer().unwrap_or_else(|| {
                num(if negative_zero { -0.0 } else { sum.value() })
            })))
        }
        "PRODUCT" => {
            // AQL: product of the numbers in the array; null is skipped and
            // the empty product is 1.
            check_args(name, args, 1)?;
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            let arr = args[0].as_array().ok_or_else(|| {
                DbError::ExecutionError("PRODUCT: argument must be an array".to_string())
            })?;
            let product: f64 = arr.iter().filter_map(|v| v.as_f64()).product();
            Ok(Some(num(product)))
        }
        "AVG" | "AVERAGE" if args.len() == 1 && args[0].is_array() => {
            let arr = args[0].as_array().unwrap();
            let mut sum = ExactSum::default();
            let mut n = 0u64;
            for x in arr.iter().filter_map(|v| v.as_f64()) {
                sum.add(x);
                n += 1;
            }
            if n == 0 {
                Ok(Some(Value::Null))
            } else {
                Ok(Some(num(sum.value() / n as f64)))
            }
        }
        "RAND" | "RANDOM" if args.is_empty() => {
            use rand::Rng;
            let r: f64 = rand::thread_rng().gen();
            Ok(Some(num(r)))
        }
        "RANDOM_INT" | "RAND_INT" => {
            if args.len() != 2 {
                return Err(DbError::ExecutionError(
                    "RANDOM_INT requires 2 arguments: min, max".to_string(),
                ));
            }
            use rand::Rng;
            let bound = |v: &Value| {
                as_int(v).ok_or_else(|| {
                    DbError::ExecutionError("RANDOM_INT: bounds must be integers".to_string())
                })
            };
            let (a, b) = (bound(&args[0])?, bound(&args[1])?);
            // `gen_range(min..=max)` panics when min > max; the bounds are
            // an unordered pair.
            let (min, max) = (a.min(b), a.max(b));
            let r: i64 = rand::thread_rng().gen_range(min..=max);
            Ok(Some(Value::Number(serde_json::Number::from(r))))
        }
        "MEDIAN" if args.len() == 1 && args[0].is_array() => {
            let mut nums = numbers_of(&args[0]);
            Ok(Some(median_of(&mut nums).map(num).unwrap_or(Value::Null)))
        }
        "PERCENTILE" | "QUANTILE" if (args.len() == 2 || args.len() == 3) && args[0].is_array() => {
            // Percentile rank must be within [0, 100]. Non-numeric or
            // out-of-range values yield Null (mirrors the degenerate-input
            // handling of the other statistical aggregates).
            let p = match args[1].as_f64() {
                Some(p) if (0.0..=100.0).contains(&p) => p,
                _ => return Ok(Some(Value::Null)),
            };
            // Optional third argument selects the method:
            //   "rank"          -> nearest-rank (default)
            //   "interpolation" -> linear interpolation between closest ranks
            let method = args.get(2).and_then(|v| v.as_str()).unwrap_or("rank");
            let mut nums = numbers_of(&args[0]);
            let interpolate = method.eq_ignore_ascii_case("interpolation");
            Ok(Some(
                percentile_of(&mut nums, p, interpolate)
                    .map(num)
                    .unwrap_or(Value::Null),
            ))
        }
        // PERCENTILES(arr, [50, 95, 99], [method]): p50, p95 and p99 from
        // one sort, in the order of the ranks.
        "PERCENTILES" => {
            if args.len() < 2 || args.len() > 3 {
                return Err(DbError::ExecutionError(
                    "PERCENTILES requires 2-3 arguments: array, ranks (like [50, 95, 99]), \
                     [method]"
                        .to_string(),
                ));
            }
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            if !args[0].is_array() || !args[1].is_array() {
                return Err(DbError::ExecutionError(
                    "PERCENTILES: expects an array of numbers and an array of ranks from 0 to 100"
                        .to_string(),
                ));
            }
            let interpolate = args
                .get(2)
                .and_then(Value::as_str)
                .is_some_and(|m| m.eq_ignore_ascii_case("interpolation"));
            let mut nums = numbers_of(&args[0]);
            Ok(Some(percentiles_of(&mut nums, &args[1], interpolate)))
        }
        "VARIANCE"
        | "VAR_POP"
        | "VARIANCE_POPULATION"
        | "VAR_SAMP"
        | "VARIANCE_SAMPLE"
        | "STDDEV"
        | "STDDEV_POP"
        | "STDDEV_POPULATION"
        | "STDDEV_SAMP"
        | "STDDEV_SAMPLE"
            if args.len() == 1 && args[0].is_array() =>
        {
            let mut w = Moments::default();
            for x in args[0].as_array().unwrap().iter().filter_map(Value::as_f64) {
                w.push(x);
            }
            let sample = name.ends_with("SAMP") || name.ends_with("SAMPLE");
            let result = w.variance(sample).map(|v| {
                if name.starts_with("STDDEV") {
                    v.sqrt()
                } else {
                    v
                }
            });
            Ok(Some(result.map(num).unwrap_or(Value::Null)))
        }
        "COUNT_DISTINCT" | "COUNT_UNIQUE" | "UNIQUE_COUNT"
            if args.len() == 1 && args[0].is_array() =>
        {
            let arr = args[0].as_array().unwrap();
            let mut seen = crate::sdbql::executor::ValueSet::with_capacity(arr.len());
            let count = arr.iter().filter(|v| seen.insert(v)).count();
            Ok(Some(Value::Number(serde_json::Number::from(count))))
        }
        "DECAY_GAUSS" | "DECAY_EXP" | "DECAY_LINEAR" => decay(name, args),
        _ => Ok(None),
    }
}

/// AQL `DECAY_GAUSS` / `DECAY_EXP` / `DECAY_LINEAR(value, origin, scale,
/// offset, decay)`: 1 within `offset` of `origin`, and `decay` at `scale`
/// beyond that. `value` may be a number or an array of numbers.
fn decay(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    if args.len() != 5 {
        return Err(DbError::ExecutionError(format!(
            "{} requires 5 arguments: value, origin, scale, offset, decay",
            name
        )));
    }
    let origin = get_number(&args[1], name)?;
    let scale = get_number(&args[2], name)?;
    let offset = get_number(&args[3], name)?;
    let decay = get_number(&args[4], name)?;
    if scale <= 0.0 {
        return Err(DbError::ExecutionError(format!(
            "{}: scale must be greater than 0",
            name
        )));
    }
    if offset < 0.0 {
        return Err(DbError::ExecutionError(format!(
            "{}: offset must be 0 or greater",
            name
        )));
    }
    if !(decay > 0.0 && decay < 1.0) {
        return Err(DbError::ExecutionError(format!(
            "{}: decay must be between 0 and 1 (exclusive)",
            name
        )));
    }
    let score = |v: f64| -> f64 {
        let d = ((v - origin).abs() - offset).max(0.0);
        match name {
            "DECAY_GAUSS" => decay.powf(d * d / (scale * scale)),
            "DECAY_EXP" => decay.powf(d / scale),
            _ => {
                let s = scale / (1.0 - decay);
                ((s - d) / s).max(0.0)
            }
        }
    };
    match &args[0] {
        Value::Array(values) => {
            let mut out = Vec::with_capacity(values.len());
            for v in values {
                out.push(num(score(get_number(v, name)?)));
            }
            Ok(Some(Value::Array(out)))
        }
        v => Ok(Some(num(score(get_number(v, name)?)))),
    }
}

/// What a variance is computed from: how many numbers, their sum and the
/// sum of their squares, both exact ([`ExactSum`]).
///
/// The variance used to be a running mean and spread (Welford), which
/// rounds at every value: the answer depended on the order the values came
/// in, so it could be computed neither on several threads nor from the
/// arrays of a columnar collection, which read in another order than the
/// rows. `n·Σx² − (Σx)²` suffers no cancellation when both sums are exact
/// and the subtraction is too: the result is rounded once, then divided.
/// It is the same for any order and any partitioning, and at least as
/// close to the true variance as the running one was.
#[derive(Debug, Default, Clone)]
pub struct Moments {
    n: u64,
    sum: ExactSum,
    squares: ExactSum,
}

impl Moments {
    #[inline]
    pub fn push(&mut self, x: f64) {
        self.n += 1;
        self.sum.add(x);
        self.squares.add_square(x);
    }

    /// `n` numbers at once, known by their exact sum and the exact sum of
    /// their squares.
    pub fn add(&mut self, n: u64, sum: &ExactSum, squares: &ExactSum) {
        self.n += n;
        self.sum.merge(sum);
        self.squares.merge(squares);
    }

    /// The variance of `n` numbers known by their exact sum and the exact
    /// sum of their squares: what [`Self::variance`] answers once they are
    /// [added](Self::add).
    pub fn variance_of(n: u64, sum: &ExactSum, squares: &ExactSum, sample: bool) -> Option<f64> {
        let mut moments = Moments::default();
        moments.add(n, sum, squares);
        moments.variance(sample)
    }

    /// The numbers of `other` too.
    pub fn merge(&mut self, other: &Moments) {
        self.add(other.n, &other.sum, &other.squares);
    }

    /// Population variance (0 for a single value) or sample variance (needs
    /// two values). `None` when there is not enough data; not a number when
    /// the squares leave the range of a double.
    pub fn variance(&self, sample: bool) -> Option<f64> {
        if self.n == 0 || (sample && self.n < 2) {
            return None;
        }
        let n = self.n as f64;
        let (Some(sum), Some(squares)) = (self.sum.parts(), self.squares.parts()) else {
            return Some(f64::NAN);
        };
        // n·Σx² − (Σx)², every product added exactly.
        let mut spread = ExactSum::default();
        for part in squares {
            spread.add_product(n, part);
        }
        for a in sum {
            for b in sum {
                spread.add_product(-a, b);
            }
        }
        // (Below zero only when squares so small that they are rounded.)
        let spread = spread.value().max(0.0);
        let over = if sample { n - 1.0 } else { n };
        Some(spread / (n * over))
    }
}

/// The numeric elements of an array value; anything else is skipped.
fn numbers_of(v: &Value) -> Vec<f64> {
    v.as_array()
        .map(|a| a.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default()
}

/// Median by selection rather than a full sort. Reorders `nums`.
pub fn median_of(nums: &mut [f64]) -> Option<f64> {
    if nums.is_empty() {
        return None;
    }
    let mid = nums.len() / 2;
    let upper = *nums.select_nth_unstable_by(mid, f64::total_cmp).1;
    if !nums.len().is_multiple_of(2) {
        Some(upper)
    } else {
        let lower = nums[..mid]
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        Some((lower + upper) / 2.0)
    }
}

/// `SUM`'s arithmetic one value at a time, for `SUM_BY`: exact, rounded
/// once; integers add to an integer; what is not a number is skipped.
#[derive(Default)]
pub struct NumberSum {
    sum: ExactSum,
    /// A number other than `-0.0` was added (else the sum is `-0.0`).
    signed: bool,
}

impl NumberSum {
    pub fn push(&mut self, v: &Value) {
        if let Some(n) = v.as_number() {
            if let Some(x) = n.as_f64() {
                self.signed |= !(x == 0.0 && x.is_sign_negative());
            }
            self.sum.add_number(n);
        }
    }

    pub fn finish(&self) -> Value {
        self.sum
            .integer()
            .unwrap_or_else(|| num(if self.signed { self.sum.value() } else { -0.0 }))
    }
}

/// Several percentiles (ranks 0-100) of `nums` by shared selection or sort: each what
/// [`percentile_of`] gives for it, null for a rank that is not a number
/// from 0 to 100. Reorders `nums`.
pub fn percentiles_of(nums: &mut [f64], ranks: &Value, interpolate: bool) -> Value {
    let Some(ranks) = ranks.as_array() else {
        return Value::Null;
    };
    let n = nums.len();
    // Partition only ranges containing requested order statistics. On dense
    // rank lists a single sort is cheaper and needs no scratch storage.
    fn select(xs: &mut [f64], base: usize, indices: &[usize]) {
        if indices.is_empty() {
            return;
        }
        let mid = indices.len() / 2;
        let index = indices[mid];
        let (left, _, right) = xs.select_nth_unstable_by(index - base, f64::total_cmp);
        select(left, base, &indices[..mid]);
        select(right, index + 1, &indices[mid + 1..]);
    }
    if n >= 256 && ranks.len() <= 8 {
        let mut indices = Vec::with_capacity(ranks.len() * 2);
        for p in ranks
            .iter()
            .filter_map(Value::as_f64)
            .filter(|p| (0.0..=100.0).contains(p))
        {
            if interpolate {
                let lo = ((p / 100.0) * (n - 1) as f64).floor() as usize;
                indices.extend([lo, (lo + 1).min(n - 1)]);
            } else {
                indices.push(
                    (((p / 100.0) * n as f64).ceil() as usize)
                        .saturating_sub(1)
                        .min(n - 1),
                );
            }
        }
        indices.sort_unstable();
        indices.dedup();
        select(nums, 0, &indices);
    } else {
        nums.sort_unstable_by(f64::total_cmp);
    }
    let at = |p: f64| -> Option<f64> {
        if n == 0 {
            return None;
        }
        if interpolate {
            let pos = (p / 100.0) * (n - 1) as f64;
            let lower = (pos.floor() as usize).min(n - 1);
            let frac = pos - lower as f64;
            let lo = nums[lower];
            Some(match nums.get(lower + 1) {
                Some(hi) => lo + frac * (hi - lo),
                None => lo,
            })
        } else {
            let rank = ((p / 100.0) * n as f64).ceil() as usize;
            Some(nums[rank.saturating_sub(1).min(n - 1)])
        }
    };
    Value::Array(
        ranks
            .iter()
            .map(|r| {
                r.as_f64()
                    .filter(|p| (0.0..=100.0).contains(p))
                    .and_then(at)
                    .and_then(serde_json::Number::from_f64)
                    .map_or(Value::Null, Value::Number)
            })
            .collect(),
    )
}

/// p-th percentile (0-100) by selection: nearest-rank, or linear
/// interpolation between the closest ranks. Reorders `nums`.
pub fn percentile_of(nums: &mut [f64], p: f64, interpolate: bool) -> Option<f64> {
    let n = nums.len();
    if n == 0 {
        return None;
    }
    if interpolate {
        // Excel PERCENTILE.INC / numpy "linear"; coincides with MEDIAN at 50.
        let pos = (p / 100.0) * (n - 1) as f64;
        let lower = (pos.floor() as usize).min(n - 1);
        let frac = pos - lower as f64;
        let lo = *nums.select_nth_unstable_by(lower, f64::total_cmp).1;
        if lower + 1 < n {
            let hi = nums[lower + 1..]
                .iter()
                .copied()
                .fold(f64::INFINITY, f64::min);
            Some(lo + frac * (hi - lo))
        } else {
            Some(lo)
        }
    } else {
        // Nearest-rank: rank = ceil(p/100 * n), 1-indexed.
        let rank = ((p / 100.0) * n as f64).ceil() as usize;
        let idx = rank.saturating_sub(1).min(n - 1);
        Some(*nums.select_nth_unstable_by(idx, f64::total_cmp).1)
    }
}

fn unary(name: &str, args: &[Value], f: impl Fn(f64) -> f64) -> DbResult<Option<Value>> {
    check_args(name, args, 1)?;
    let x = get_number(&args[0], name)?;
    Ok(Some(num(f(x))))
}

fn positive_log(
    name: &str,
    args: &[Value],
    label: &str,
    f: impl Fn(f64) -> f64,
) -> DbResult<Option<Value>> {
    check_args(name, args, 1)?;
    let x = get_number(&args[0], name)?;
    if x <= 0.0 {
        return Err(DbError::ExecutionError(format!(
            "{}: argument must be positive",
            label
        )));
    }
    Ok(Some(num(f(x))))
}

fn round_to(x: f64, decimals: i64) -> f64 {
    if decimals == 0 {
        return x.round();
    }
    if decimals < 0 {
        // Divide by an exact power of ten rather than multiply by an inexact
        // 0.01, so ROUND(1234.5, -2) is exactly 1200.
        let m = 10f64.powi((-decimals) as i32);
        let r = (x / m).round() * m;
        return if r.is_finite() { r } else { x };
    }
    let m = 10f64.powi(decimals as i32);
    let scaled = x * m;
    // So many decimals that scaling overflows: nothing left to round.
    if !scaled.is_finite() || m == 0.0 {
        return x;
    }
    let r = scaled.round() / m;
    if r.is_finite() {
        r
    } else {
        x
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RoundMode {
    HalfUp,
    HalfDown,
    HalfEven,
    Up,
    Down,
    Ceil,
    Floor,
}

impl RoundMode {
    fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_lowercase().replace('-', "_").as_str() {
            "half_up" => Self::HalfUp,
            "half_down" => Self::HalfDown,
            "half_even" | "bankers" => Self::HalfEven,
            "up" => Self::Up,
            "down" | "trunc" => Self::Down,
            "ceil" | "ceiling" => Self::Ceil,
            "floor" => Self::Floor,
            _ => return None,
        })
    }
}

/// `ROUND(x, decimals, mode)`: rounds the number's shortest decimal form, the
/// digits a person reads, so `ROUND(1.005, 2, "half_up")` is 1.01 where the
/// modeless `ROUND(1.005, 2)` gives 1, from the binary value 1.00499….
/// `Up` and `Down` are away from and towards zero.
fn round_decimal(x: f64, decimals: i64, mode: RoundMode) -> f64 {
    if !x.is_finite() {
        return x;
    }
    // Display never uses an exponent and prints the round-trip digits.
    let text = x.abs().to_string();
    let negative = x.is_sign_negative() && x != 0.0;
    let (int_part, frac_part) = text.split_once('.').unwrap_or((&text, ""));
    let mut digits: Vec<u8> = int_part
        .bytes()
        .chain(frac_part.bytes())
        .map(|b| b - b'0')
        .collect();
    let mut point = int_part.len() as i64;
    // Number of leading digits kept; pad with zeros so it is at least 1.
    let mut keep = point + decimals;
    if keep < 1 {
        let pad = (1 - keep) as usize;
        digits.splice(0..0, std::iter::repeat_n(0, pad));
        point += pad as i64;
        keep = 1;
    }
    let keep = keep as usize;
    if keep >= digits.len() {
        return x;
    }
    let (kept, rest) = digits.split_at(keep);
    let first = rest[0];
    let tail_nonzero = rest[1..].iter().any(|&d| d != 0);
    let any_nonzero = first != 0 || tail_nonzero;
    let last_odd = kept.last().is_some_and(|d| d % 2 == 1);
    let bump = match mode {
        RoundMode::HalfUp => first >= 5,
        RoundMode::HalfDown => first > 5 || (first == 5 && tail_nonzero),
        RoundMode::HalfEven => first > 5 || (first == 5 && (tail_nonzero || last_odd)),
        RoundMode::Up => any_nonzero,
        RoundMode::Down => false,
        RoundMode::Ceil => !negative && any_nonzero,
        RoundMode::Floor => negative && any_nonzero,
    };
    let mut kept = kept.to_vec();
    if bump {
        let mut i = kept.len();
        loop {
            if i == 0 {
                kept.insert(0, 1);
                point += 1;
                break;
            }
            i -= 1;
            if kept[i] == 9 {
                kept[i] = 0;
            } else {
                kept[i] += 1;
                break;
            }
        }
    }
    // Rebuild: `kept` holds the digits down to 10^-decimals (or more when
    // decimals < 0, where the dropped places are zeros).
    let mut out = String::with_capacity(kept.len() + 32);
    if negative {
        out.push('-');
    }
    let point = point.max(0) as usize;
    for (i, d) in kept.iter().enumerate() {
        if i == point {
            out.push('.');
        }
        out.push((b'0' + d) as char);
    }
    for _ in kept.len()..point {
        out.push('0');
    }
    out.parse::<f64>().unwrap_or(x)
}

fn bit_binop(
    args: &[Value],
    name: &str,
    op: impl FnOnce(i64, i64) -> i64,
) -> DbResult<Option<Value>> {
    if args.len() != 2 {
        return Err(DbError::ExecutionError(format!(
            "{} requires 2 arguments",
            name
        )));
    }
    if args[0].is_null() || args[1].is_null() {
        return Ok(Some(Value::Null));
    }
    let a = as_int(&args[0])
        .ok_or_else(|| DbError::ExecutionError(format!("{}: arguments must be integers", name)))?;
    let b = as_int(&args[1])
        .ok_or_else(|| DbError::ExecutionError(format!("{}: arguments must be integers", name)))?;
    Ok(Some(Value::Number(serde_json::Number::from(op(a, b)))))
}

fn get_number(v: &Value, func_name: &str) -> DbResult<f64> {
    v.as_f64()
        .ok_or_else(|| DbError::ExecutionError(format!("{}: argument must be a number", func_name)))
}

/// A finite result as a JSON number; anything else is `null`.
fn num(f: f64) -> Value {
    serde_json::Number::from_f64(f)
        .map(Value::Number)
        .unwrap_or(Value::Null)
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

    #[test]
    fn round_modes_work_on_decimal_digits() {
        let r = |x: f64, d: i64, m: &str| call("ROUND", &[json!(x), json!(d), json!(m)]);
        assert_eq!(r(2.675, 2, "half_up"), json!(2.68));
        assert_eq!(r(1.005, 2, "half_up"), json!(1.01));
        assert_eq!(call("ROUND", &[json!(1.005), json!(2)]), json!(1.0));
        assert_eq!(r(0.125, 2, "half_even"), json!(0.12));
        assert_eq!(r(0.135, 2, "half_even"), json!(0.14));
        assert_eq!(r(2.5, 0, "half_even"), json!(2.0));
        assert_eq!(r(3.5, 0, "half_even"), json!(4.0));
        assert_eq!(r(-2.5, 0, "half_even"), json!(-2.0));
        assert_eq!(r(2.5, 0, "half_down"), json!(2.0));
        assert_eq!(r(2.51, 0, "half_down"), json!(3.0));
        assert_eq!(r(-2.5, 0, "half_up"), json!(-3.0));
        assert_eq!(r(1.001, 2, "up"), json!(1.01));
        assert_eq!(r(-1.001, 2, "up"), json!(-1.01));
        assert_eq!(r(1.999, 2, "down"), json!(1.99));
        assert_eq!(r(-1.001, 2, "ceil"), json!(-1.0));
        assert_eq!(r(-1.001, 2, "floor"), json!(-1.01));
        assert_eq!(r(1250.0, -2, "half_even"), json!(1200.0));
        assert_eq!(r(1350.0, -2, "half_even"), json!(1400.0));
        assert_eq!(r(49.0, -2, "half_up"), json!(0.0));
        assert_eq!(r(51.0, -2, "half_up"), json!(100.0));
        assert_eq!(r(9.995, 2, "half_up"), json!(10.0));
        assert_eq!(r(1.5, 5, "half_up"), json!(1.5));
        assert!(evaluate("ROUND", &[json!(1.0), json!(0), json!("sideways")]).is_err());
        // Without a mode, ROUND is unchanged.
        assert_eq!(call("ROUND", &[json!(1.5)]), json!(2.0));
    }

    #[test]
    fn gcd_lcm_hypot_cbrt() {
        assert_eq!(call("GCD", &[json!(12), json!(18), json!(-30)]), json!(6));
        assert_eq!(call("LCM", &[json!(4), json!(6)]), json!(12));
        assert_eq!(call("LCM", &[json!(0), json!(6)]), json!(0));
        assert_eq!(call("GCD", &[json!(12), Value::Null]), Value::Null);
        assert!(evaluate("GCD", &[json!(1.5), json!(3)]).is_err());
        assert!(evaluate("LCM", &[json!(i64::MAX), json!(i64::MAX - 1)]).is_err());
        assert_eq!(call("HYPOT", &[json!(3), json!(4)]), json!(5.0));
        assert_eq!(call("HYPOT", &[json!(1), json!(2), json!(2)]), json!(3.0));
        assert_eq!(call("CBRT", &[json!(-27)]), json!(-3.0));
    }
    use serde_json::json;

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args)
            .unwrap_or_else(|e| panic!("{name}: {e}"))
            .unwrap_or_else(|| panic!("{name} not handled"))
    }

    fn approx(v: &Value, expected: f64) -> bool {
        v.as_f64().is_some_and(|x| (x - expected).abs() < 1e-9)
    }

    #[test]
    fn non_finite_results_are_null() {
        assert_eq!(call("POW", &[json!(10), json!(400)]), Value::Null);
        assert_eq!(call("POW", &[json!(2), json!(10)]), json!(1024));
        assert_eq!(call("POW", &[json!(-3), json!(3)]), json!(-27));
        assert_eq!(call("POW", &[json!(2), json!(-1)]), json!(0.5));
        assert_eq!(call("POW", &[json!(2.0), json!(2)]), json!(4.0));
        assert_eq!(
            call("POW", &[json!(2), json!(60)]),
            json!(1152921504606846976.0)
        );
        assert_eq!(call("ABS", &[json!(-3)]), json!(3));
        assert_eq!(call("ABS", &[json!(-2.5)]), json!(2.5));
        assert_eq!(
            call("ABS", &[json!(i64::MIN)]),
            json!(9223372036854775808u64)
        );
        assert_eq!(call("POW", &[json!(-8), json!(1.0 / 3.0)]), Value::Null);
        assert_eq!(call("EXP", &[json!(1000)]), Value::Null);
    }

    #[test]
    fn round_clamps_and_reads_float_decimals() {
        assert_eq!(call("ROUND", &[json!(1.5), json!(400)]), json!(1.5));
        assert_eq!(call("ROUND", &[json!(1.23456), json!(2.0)]), json!(1.23));
        assert_eq!(call("ROUND", &[json!(1234.5), json!(-2)]), json!(1200.0));
        assert_eq!(call("ROUND", &[json!(1234.5), json!(-400)]), json!(0.0));
        assert!(evaluate("ROUND", &[json!(1.0), json!(0.5)]).is_err());
    }

    #[test]
    fn random_int_accepts_reversed_bounds() {
        for _ in 0..50 {
            let r = call("RANDOM_INT", &[json!(10), json!(1)]).as_i64().unwrap();
            assert!((1..=10).contains(&r));
        }
        let r = call("RANDOM_INT", &[json!(3.0), json!(3.0)]);
        assert_eq!(r, json!(3));
        assert!(evaluate("RANDOM_INT", &[json!("a"), json!(3)]).is_err());
    }

    #[test]
    fn sign_trunc_exp2_aliases() {
        assert_eq!(call("SIGN", &[json!(-5)]), json!(-1));
        assert_eq!(call("SIGN", &[json!(0)]), json!(0));
        assert_eq!(call("SIGN", &[json!(0.1)]), json!(1));
        assert_eq!(call("TRUNC", &[json!(-2.7)]), json!(-2.0));
        assert_eq!(call("TRUNCATE", &[json!(2.7)]), json!(2.0));
        assert_eq!(call("EXP2", &[json!(10)]), json!(1024.0));
        assert!(approx(&call("DEG", &[json!(std::f64::consts::PI)]), 180.0));
        assert!(approx(&call("RAD", &[json!(180)]), std::f64::consts::PI));
        assert_eq!(call("PRODUCT", &[json!([2, 3, null, 4])]), json!(24.0));
        assert_eq!(call("PRODUCT", &[json!([])]), json!(1.0));
    }

    #[test]
    fn statistics_population_and_sample() {
        let a = json!([1, 2, 3, 4, 5]);
        assert!(approx(&call("VARIANCE", std::slice::from_ref(&a)), 2.0));
        assert!(approx(
            &call("VARIANCE_POPULATION", std::slice::from_ref(&a)),
            2.0
        ));
        assert!(approx(
            &call("VARIANCE_SAMPLE", std::slice::from_ref(&a)),
            2.5
        ));
        assert!(approx(
            &call("STDDEV", std::slice::from_ref(&a)),
            2f64.sqrt()
        ));
        assert!(approx(
            &call("STDDEV_SAMPLE", std::slice::from_ref(&a)),
            2.5f64.sqrt()
        ));
        assert!(approx(&call("STDDEV_POPULATION", &[a]), 2f64.sqrt()));
        // One value: population variance is 0, sample variance undefined.
        assert_eq!(call("VARIANCE", &[json!([7])]), json!(0.0));
        assert_eq!(call("VAR_SAMP", &[json!([7])]), Value::Null);
        assert_eq!(call("STDDEV", &[json!([])]), Value::Null);
    }

    #[test]
    fn median_and_percentile_by_selection() {
        assert_eq!(call("MEDIAN", &[json!([5, 1, 3])]), json!(3.0));
        assert_eq!(call("MEDIAN", &[json!([4, 1, 3, 2])]), json!(2.5));
        assert_eq!(
            call("PERCENTILE", &[json!([5, 4, 3, 2, 1]), json!(100)]),
            json!(5.0)
        );
        assert_eq!(
            call("PERCENTILE", &[json!([5, 4, 3, 2, 1]), json!(0)]),
            json!(1.0)
        );
        assert_eq!(
            call(
                "PERCENTILE",
                &[json!([4, 3, 2, 1]), json!(50), json!("interpolation")]
            ),
            json!(2.5)
        );
    }

    #[test]
    fn greatest_and_least_skip_nulls_and_keep_the_value() {
        assert_eq!(
            call("GREATEST", &[json!(3), Value::Null, json!(7), json!(5)]),
            json!(7)
        );
        assert_eq!(call("LEAST", &[json!(3), Value::Null, json!(7)]), json!(3));
        assert_eq!(call("GREATEST", &[Value::Null, Value::Null]), Value::Null);
        assert_eq!(call("GREATEST", &[json!(4)]), json!(4));
        // Dates as ISO text compare as text, and come back unchanged.
        assert_eq!(
            call(
                "GREATEST",
                &[
                    json!("2026-03-01T10:00:00Z"),
                    Value::Null,
                    json!("2026-11-30T08:00:00Z")
                ]
            ),
            json!("2026-11-30T08:00:00Z")
        );
        // Mixed types: the type order of SORT (a string beats a number).
        assert_eq!(call("GREATEST", &[json!(100), json!("a")]), json!("a"));
        assert_eq!(
            call("LEAST", &[json!(100), json!("a"), json!(false)]),
            json!(false)
        );
        assert!(evaluate("GREATEST", &[]).is_err());
    }

    #[test]
    fn min_max_use_the_aql_order() {
        assert_eq!(call("MIN", &[json!([5, 2, 8])]), json!(2));
        assert_eq!(call("MIN", &[json!([5, 2.5])]), json!(2.5));
        assert_eq!(call("MAX", &[json!(3), json!(7)]), json!(7));
        assert_eq!(call("MAX", &[json!(["b", "a", null])]), json!("b"));
        assert_eq!(call("MIN", &[json!(["b", "a"])]), json!("a"));
        assert_eq!(call("MIN", &[json!([null])]), Value::Null);
    }

    #[test]
    fn decay_functions() {
        assert_eq!(
            call(
                "DECAY_GAUSS",
                &[json!(41), json!(40), json!(5), json!(5), json!(0.5)]
            ),
            json!(1.0)
        );
        assert!(approx(
            &call(
                "DECAY_GAUSS",
                &[json!(20), json!(40), json!(5), json!(5), json!(0.5)]
            ),
            0.5f64.powi(9)
        ));
        assert!(approx(
            &call(
                "DECAY_EXP",
                &[json!(2), json!(0), json!(10), json!(0), json!(0.2)]
            ),
            0.2f64.powf(0.2)
        ));
        assert!(approx(
            &call(
                "DECAY_LINEAR",
                &[json!(9.8), json!(0), json!(10), json!(0), json!(0.2)]
            ),
            0.216
        ));
        let arr = call(
            "DECAY_LINEAR",
            &[json!([0, 100]), json!(0), json!(10), json!(0), json!(0.5)],
        );
        assert_eq!(arr, json!([1.0, 0.0]));
        assert!(evaluate(
            "DECAY_EXP",
            &[json!(1), json!(0), json!(0), json!(0), json!(0.5)]
        )
        .is_err());
        assert!(evaluate(
            "DECAY_EXP",
            &[json!(1), json!(0), json!(1), json!(0), json!(1.0)]
        )
        .is_err());
    }

    #[test]
    fn bit_functions_accept_integral_floats() {
        assert_eq!(call("BIT_AND", &[json!(12.0), json!(10)]), json!(8));
        assert!(evaluate("BIT_AND", &[json!(1.5), json!(1)]).is_err());
    }

    #[test]
    fn the_variance_of_large_values_does_not_cancel() {
        let mut w = Moments::default();
        for x in [1e9 + 4.0, 1e9 + 7.0, 1e9 + 13.0, 1e9 + 16.0] {
            w.push(x);
        }
        assert_eq!(w.variance(true), Some(30.0));
        assert_eq!(w.variance(false), Some(22.5));
        // Values a running mean loses: 2^60 apart by one unit.
        let mut w = Moments::default();
        let big = (1u64 << 60) as f64;
        for x in [big, big + 256.0, big + 512.0] {
            w.push(x);
        }
        assert_eq!(w.variance(true), Some(65536.0));
    }

    /// `cargo test --profile ci --lib -- --ignored --nocapture timing_of_a_variance`
    #[test]
    #[ignore]
    fn timing_of_a_variance() {
        let groups: Vec<Moments> = (0..100_000)
            .map(|g| {
                let mut m = Moments::default();
                for i in 0..20 {
                    m.push(((g * 31 + i * 977) % 100_000) as f64 / 100.0);
                }
                m
            })
            .collect();
        let start = std::time::Instant::now();
        let total: f64 = groups.iter().filter_map(|m| m.variance(false)).sum();
        println!("100,000 variances: {:?} ({total})", start.elapsed());
    }

    #[test]
    fn the_variance_does_not_depend_on_the_order_or_the_partitioning() {
        // A generator with a fixed seed: amounts with cents, of mixed size.
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let cents = (state % 10_000_000) as f64 / 100.0;
            if state & 64 == 0 {
                cents * 1e6
            } else {
                -cents / 3.0
            }
        };
        let values: Vec<f64> = (0..5000).map(|_| next()).collect();
        let one = |xs: &mut dyn Iterator<Item = f64>| {
            let mut m = Moments::default();
            xs.for_each(|x| m.push(x));
            m
        };
        let forward = one(&mut values.iter().copied());
        let backward = one(&mut values.iter().rev().copied());
        let mut parts = one(&mut values[..1234].iter().copied());
        parts.merge(&one(&mut values[1234..].iter().copied()));
        for sample in [false, true] {
            let wanted = forward.variance(sample).unwrap();
            assert_eq!(
                backward.variance(sample).unwrap().to_bits(),
                wanted.to_bits()
            );
            assert_eq!(parts.variance(sample).unwrap().to_bits(), wanted.to_bits());
            // Close to the plain two-pass formula.
            let mean = values.iter().sum::<f64>() / values.len() as f64;
            let spread: f64 = values.iter().map(|x| (x - mean) * (x - mean)).sum();
            let plain = spread / (values.len() - usize::from(sample)) as f64;
            assert!(((wanted - plain) / plain).abs() < 1e-12);
        }
        assert_eq!(one(&mut [7.5].into_iter()).variance(false), Some(0.0));
        assert_eq!(one(&mut [7.5].into_iter()).variance(true), None);
        assert_eq!(Moments::default().variance(false), None);
        // Squares past the largest double: not a number.
        assert!(one(&mut [1e200, 2e200].into_iter())
            .variance(false)
            .unwrap()
            .is_nan());
    }

    #[test]
    fn sparse_percentiles_match_dense_sort() {
        for n in [255, 256, 257, 4096] {
            let input: Vec<f64> = (0..n).map(|i| ((i * 73) % 521) as f64).collect();
            for interpolate in [true, false] {
                let sparse = json!([100, 0, 0.1, 62.7, 62.7, 99.9, null, 101]);
                let mut dense = sparse.clone();
                dense.as_array_mut().unwrap().push(json!(25));
                let actual = super::percentiles_of(&mut input.clone(), &sparse, interpolate);
                let mut expected = super::percentiles_of(&mut input.clone(), &dense, interpolate);
                expected.as_array_mut().unwrap().pop();
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn percentiles_from_one_sort() {
        let nums = json!([5, 1, 4, 2, 3, null, "x"]);
        assert_eq!(
            call("PERCENTILES", &[nums.clone(), json!([0, 50, 100])]),
            json!([1.0, 3.0, 5.0])
        );
        // Each as PERCENTILE gives it, in both methods; a bad rank is null.
        for method in ["rank", "interpolation"] {
            for p in [10, 25, 50, 90, 99] {
                let one = call("PERCENTILE", &[nums.clone(), json!(p), json!(method)]);
                let many = call("PERCENTILES", &[nums.clone(), json!([p]), json!(method)]);
                assert_eq!(many, json!([one]), "{method} {p}");
            }
        }
        assert_eq!(
            call("PERCENTILES", &[nums, json!([50, 101, "x"])]),
            json!([3.0, null, null])
        );
        assert_eq!(
            call("PERCENTILES", &[json!([]), json!([50])]),
            json!([null])
        );
        assert!(evaluate("PERCENTILES", &[json!([1]), json!(50)]).is_err());
    }
}
