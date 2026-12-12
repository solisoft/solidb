//! Time-series array helpers: DELTA, RATE, FILL, RESAMPLE, the smoothing
//! and running functions MOVING_AVG, EMA, PCT_CHANGE, CUMULATIVE_SUM, the
//! bucketing functions WIDTH_BUCKET and HISTOGRAM, plus the single interval
//! parser shared with TIME_BUCKET, ASOF JOIN tolerances and MATCH_SEQ
//! `within`.
//!
//! MOVING_AVG, EMA, PCT_CHANGE and CUMULATIVE_SUM keep the series' shape:
//! an array of numbers gives an array of numbers of the same length (null
//! where there is no value), an array of `{t, v}` objects gives the same
//! objects, in time order, with their value replaced.
//!
//! Timestamps here are always milliseconds: the seconds heuristic of the
//! date functions (`utils::SECONDS_EPOCH_THRESHOLD`) does not apply.

use crate::error::{DbError, DbResult};
use serde_json::{json, Value};

mod more;
mod rolling;

pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    match name {
        "DELTA" => Ok(Some(delta(args)?)),
        "RATE" => Ok(Some(rate(args)?)),
        "FILL" => Ok(Some(fill(args)?)),
        "RESAMPLE" => Ok(Some(resample(args)?)),
        "MOVING_AVG" => Ok(Some(moving_avg(args)?)),
        "MOVING_MEDIAN" | "MOVING_PERCENTILE" | "ANOMALY_SCORE" => {
            rolling::evaluate(name, args).map(Some)
        }
        "EMA" => Ok(Some(ema(args)?)),
        "PCT_CHANGE" => Ok(Some(pct_change(args)?)),
        "CUMULATIVE_SUM" => Ok(Some(cumulative_sum(args)?)),
        "WIDTH_BUCKET" => Ok(Some(width_bucket(args)?)),
        "HISTOGRAM" => Ok(Some(histogram(args)?)),
        "SESSIONIZE" => Ok(Some(sessionize(args)?)),
        _ => more::evaluate(name, args),
    }
}

/// A parsed interval string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interval {
    /// A fixed length in milliseconds (`ms`, `s`, `m`, `h`, `d`, `w`).
    Fixed(i64),
    /// A calendar length in months (`mo`, `y`); only TIME_BUCKET accepts it.
    Months(i64),
}

const INTERVAL_HELP: &str = "expected a positive integer and a unit, like '500ms', '30s', '5m', \
     '1h', '1d', '1w' (TIME_BUCKET also takes '1mo' and '1y')";

/// The one interval parser. Splits on characters, not bytes, so a non-ASCII
/// unit is an error rather than a panic, and rejects a value ≤ 0.
pub fn parse_interval(interval_str: &str) -> DbResult<Interval> {
    let s = interval_str.trim();
    let split = s
        .char_indices()
        .find(|(i, c)| !(c.is_ascii_digit() || (*i == 0 && (*c == '-' || *c == '+'))))
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let unit = unit.trim();
    if num.is_empty() || unit.is_empty() {
        return Err(DbError::ExecutionError(format!(
            "interval '{interval_str}': {INTERVAL_HELP}"
        )));
    }
    let val: i64 = num.parse().map_err(|_| {
        DbError::ExecutionError(format!(
            "interval '{interval_str}': invalid number ({INTERVAL_HELP})"
        ))
    })?;
    if val <= 0 {
        return Err(DbError::ExecutionError(format!(
            "interval '{interval_str}': must be greater than 0"
        )));
    }
    let too_large =
        || DbError::ExecutionError(format!("interval '{interval_str}': value is too large"));
    let fixed = |per: i64| {
        val.checked_mul(per)
            .map(Interval::Fixed)
            .ok_or_else(too_large)
    };
    // Short units are case-sensitive ('m' is minutes); long names are not.
    match unit {
        "ms" => return fixed(1),
        "s" => return fixed(1_000),
        "m" => return fixed(60_000),
        "h" => return fixed(3_600_000),
        "d" => return fixed(86_400_000),
        "w" => return fixed(604_800_000),
        "mo" => return Ok(Interval::Months(val)),
        "y" => {
            return val
                .checked_mul(12)
                .map(Interval::Months)
                .ok_or_else(too_large)
        }
        _ => {}
    }
    match unit.to_ascii_lowercase().as_str() {
        "millisecond" | "milliseconds" => fixed(1),
        "sec" | "secs" | "second" | "seconds" => fixed(1_000),
        "min" | "mins" | "minute" | "minutes" => fixed(60_000),
        "hour" | "hours" => fixed(3_600_000),
        "day" | "days" => fixed(86_400_000),
        "week" | "weeks" => fixed(604_800_000),
        "month" | "months" => Ok(Interval::Months(val)),
        "year" | "years" => val
            .checked_mul(12)
            .map(Interval::Months)
            .ok_or_else(too_large),
        _ => Err(DbError::ExecutionError(format!(
            "interval '{interval_str}': unknown unit '{unit}' ({INTERVAL_HELP})"
        ))),
    }
}

/// A fixed-length interval in milliseconds. Calendar units are refused:
/// a month has no fixed length.
pub fn parse_interval_ms(interval_str: &str) -> DbResult<i64> {
    match parse_interval(interval_str)? {
        Interval::Fixed(ms) => Ok(ms),
        Interval::Months(_) => Err(DbError::ExecutionError(format!(
            "interval '{interval_str}': months and years have no fixed length here; \
             use days or weeks"
        ))),
    }
}

/// `t` / `ts` / `time` of a series object, as integer milliseconds (floats
/// are floored).
fn point_time(o: &serde_json::Map<String, Value>) -> Option<i64> {
    o.get("t")
        .or_else(|| o.get("ts"))
        .or_else(|| o.get("time"))
        .and_then(|x| {
            x.as_i64().or_else(|| {
                x.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.floor() as i64)
            })
        })
}

fn point_value(o: &serde_json::Map<String, Value>) -> Option<f64> {
    o.get("v")
        .or_else(|| o.get("value"))
        .and_then(Value::as_f64)
}

fn series_points(v: &Value) -> DbResult<Vec<(i64, f64)>> {
    let arr = v.as_array().ok_or_else(|| {
        DbError::ExecutionError("time-series function expects an array".to_string())
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        match item {
            Value::Number(n) => {
                let y = n.as_f64().ok_or_else(|| {
                    DbError::ExecutionError("time-series: invalid number".to_string())
                })?;
                out.push((i as i64, y));
            }
            Value::Object(o) => {
                let t = point_time(o).unwrap_or(i as i64);
                let y = point_value(o).ok_or_else(|| {
                    DbError::ExecutionError("time-series object needs numeric v/value".to_string())
                })?;
                out.push((t, y));
            }
            Value::Null => {}
            _ => {
                return Err(DbError::ExecutionError(
                    "time-series items must be numbers or {t,v} objects".to_string(),
                ))
            }
        }
    }
    // Series usually arrive in time order; only sort when they don't.
    if !out.windows(2).all(|w| w[0].0 <= w[1].0) {
        out.sort_by_key(|(t, _)| *t);
    }
    Ok(out)
}

fn delta(args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(DbError::ExecutionError(
            "DELTA requires 1 argument".to_string(),
        ));
    }
    let pts = series_points(&args[0])?;
    if pts.len() < 2 {
        return Ok(json!([]));
    }
    let mut out = Vec::with_capacity(pts.len() - 1);
    for w in pts.windows(2) {
        out.push(json!({ "t": w[1].0, "v": w[1].1 - w[0].1 }));
    }
    Ok(Value::Array(out))
}

fn rate(args: &[Value]) -> DbResult<Value> {
    if args.len() != 2 {
        return Err(DbError::ExecutionError(
            "RATE requires 2 arguments: series, interval".to_string(),
        ));
    }
    let unit_ms =
        parse_interval_ms(args[1].as_str().ok_or_else(|| {
            DbError::ExecutionError("RATE: interval must be a string".to_string())
        })?)? as f64;
    let pts = series_points(&args[0])?;
    if pts.len() < 2 {
        return Ok(json!([]));
    }
    let mut out = Vec::with_capacity(pts.len() - 1);
    for w in pts.windows(2) {
        let dt = (w[1].0 - w[0].0) as f64;
        // Two samples at the same instant have no rate; 0 would claim a flat
        // series, so report null.
        let r = if dt == 0.0 {
            Value::Null
        } else {
            json!((w[1].1 - w[0].1) / dt * unit_ms)
        };
        out.push(json!({ "t": w[1].0, "v": r }));
    }
    Ok(Value::Array(out))
}

fn fill(args: &[Value]) -> DbResult<Value> {
    if args.len() != 2 {
        return Err(DbError::ExecutionError(
            "FILL requires 2 arguments: series, mode|value".to_string(),
        ));
    }
    let arr = args[0]
        .as_array()
        .ok_or_else(|| DbError::ExecutionError("FILL: series must be an array".to_string()))?;
    let mode = args[1].as_str().unwrap_or("");
    let const_fill = args[1].as_f64();
    if args[1].is_string()
        && !matches!(
            mode,
            "prev" | "locf" | "next" | "nocb" | "interp" | "linear"
        )
    {
        return Err(DbError::ExecutionError(format!(
            "FILL: unknown mode '{mode}' (prev, next, interp, or a number)"
        )));
    }

    let pts: Vec<(i64, Option<f64>)> = arr
        .iter()
        .enumerate()
        .map(|(i, item)| match item {
            Value::Number(n) => (i as i64, n.as_f64()),
            Value::Object(o) => (point_time(o).unwrap_or(i as i64), point_value(o)),
            _ => (i as i64, None),
        })
        .collect();

    // Next known point for every index, filled in one backward pass so that
    // interpolation and next-fill stay O(n).
    let needs_next = matches!(mode, "next" | "nocb" | "interp" | "linear");
    let mut next_known: Vec<Option<(i64, f64)>> = Vec::new();
    if needs_next {
        next_known = vec![None; pts.len()];
        let mut nxt = None;
        for i in (0..pts.len()).rev() {
            next_known[i] = nxt;
            if let (t, Some(v)) = pts[i] {
                nxt = Some((t, v));
            }
        }
    }

    let mut last: Option<(i64, f64)> = None;
    let mut out = Vec::with_capacity(pts.len());
    for (i, &(t, maybe_v)) in pts.iter().enumerate() {
        let v = match maybe_v {
            Some(x) => {
                last = Some((t, x));
                x
            }
            None => match mode {
                "prev" | "locf" => last.map(|(_, v)| v).unwrap_or(0.0),
                "next" | "nocb" => next_known[i].map(|(_, v)| v).unwrap_or(0.0),
                "interp" | "linear" => match (last, next_known[i]) {
                    (Some((ta, a)), Some((tb, b))) => {
                        if tb == ta {
                            a
                        } else {
                            a + (b - a) * (t - ta) as f64 / (tb - ta) as f64
                        }
                    }
                    (Some((_, a)), None) => a,
                    (None, Some((_, b))) => b,
                    _ => 0.0,
                },
                _ => const_fill.unwrap_or(0.0),
            },
        };
        out.push(json!({ "t": t, "v": v }));
    }
    Ok(Value::Array(out))
}

fn resample(args: &[Value]) -> DbResult<Value> {
    if args.len() != 2 {
        return Err(DbError::ExecutionError(
            "RESAMPLE requires 2 arguments: series, interval".to_string(),
        ));
    }
    let bucket = parse_interval_ms(args[1].as_str().ok_or_else(|| {
        DbError::ExecutionError("RESAMPLE: interval must be a string".to_string())
    })?)?;
    let pts = series_points(&args[0])?;
    if pts.is_empty() {
        return Ok(json!([]));
    }
    // div_euclid: a negative timestamp belongs to the bucket below it, not
    // the one truncation toward zero would pick.
    let bucket_of = |t: i64| t.div_euclid(bucket) * bucket;
    let mut out = Vec::new();
    let mut cur_b = bucket_of(pts[0].0);
    let mut last = pts[0].1;
    let mut sum = 0.0;
    let mut n = 0i64;
    for (t, v) in pts {
        let b = bucket_of(t);
        if b != cur_b {
            out.push(json!({
                "t": cur_b,
                "v": last,
                "avg": if n > 0 { sum / n as f64 } else { last }
            }));
            cur_b = b;
            sum = 0.0;
            n = 0;
        }
        last = v;
        sum += v;
        n += 1;
    }
    out.push(json!({
        "t": cur_b,
        "v": last,
        "avg": if n > 0 { sum / n as f64 } else { last }
    }));
    Ok(Value::Array(out))
}

/// One item of a series whose shape the result keeps: the item itself, its
/// time (its position for a bare number) and its value, if it has one.
struct Point<'a> {
    item: &'a Value,
    t: i64,
    v: Option<f64>,
}

/// The items of `v`, in time order: numbers, nulls and `{t|ts|time,
/// v|value}` objects (an object without a number holds no value).
fn shaped_points<'a>(name: &str, v: &'a Value) -> DbResult<Vec<Point<'a>>> {
    let arr = v.as_array().ok_or_else(|| {
        DbError::ExecutionError(format!(
            "{name}: expects an array of numbers or of {{t, v}} objects"
        ))
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let (t, v) = match item {
            Value::Number(n) => (i as i64, n.as_f64()),
            Value::Null => (i as i64, None),
            Value::Object(o) => (point_time(o).unwrap_or(i as i64), point_value(o)),
            _ => {
                return Err(DbError::ExecutionError(format!(
                    "{name}: series items must be numbers or {{t, v}} objects"
                )))
            }
        };
        out.push(Point { item, t, v });
    }
    if !out.windows(2).all(|w| w[0].t <= w[1].t) {
        out.sort_by_key(|p| p.t);
    }
    Ok(out)
}

/// `p` with its value replaced by `v`: the number itself, or a copy of the
/// object with `v` (or `value`, whichever it had) set.
fn with_value(p: &Point<'_>, v: Value) -> Value {
    match p.item {
        Value::Object(o) => {
            let mut o = o.clone();
            let key = if o.contains_key("v") || !o.contains_key("value") {
                "v"
            } else {
                "value"
            };
            o.insert(key.to_string(), v);
            Value::Object(o)
        }
        _ => v,
    }
}

fn float_or_null(f: Option<f64>) -> Value {
    f.and_then(serde_json::Number::from_f64)
        .map_or(Value::Null, Value::Number)
}

/// A running sum that can also take values back out (Neumaier), so a
/// sliding window does not drift: the sum of the window `[1, 1, 1]` after
/// large values is still 3.
#[derive(Default)]
pub struct RunningSum {
    sum: f64,
    c: f64,
}

impl RunningSum {
    pub fn add(&mut self, x: f64) {
        let t = self.sum + x;
        if self.sum.abs() >= x.abs() {
            self.c += (self.sum - t) + x;
        } else {
            self.c += (x - t) + self.sum;
        }
        self.sum = t;
    }
    pub fn value(&self) -> f64 {
        self.sum + self.c
    }
}

/// `MOVING_AVG(series, window, [min_points])`: for each point, the average
/// of the values in the window that ends at it — the last `window` points
/// when it is a count, the points of the last `window` of time when it is
/// an interval (`"7d"`: after t - 7 days, up to t). Nulls are skipped; a
/// point whose window holds fewer than `min_points` values (1 by default)
/// is null.
fn moving_avg(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "MOVING_AVG";
    if args.len() < 2 || args.len() > 3 {
        return Err(DbError::ExecutionError(format!(
            "{NAME} requires 2-3 arguments: series, window (a count or an interval like '7d'), \
             [min_points]"
        )));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let pts = shaped_points(NAME, &args[0])?;
    let min_points = match args.get(2) {
        None | Some(Value::Null) => 1,
        Some(v) => v.as_u64().filter(|n| *n >= 1).ok_or_else(|| {
            DbError::ExecutionError(format!("{NAME}: min_points must be an integer >= 1"))
        })? as usize,
    };
    // How far back the window reaches from point i: the first index in it.
    let span: Box<dyn Fn(usize, usize) -> bool> = match &args[1] {
        Value::String(s) => {
            let width = parse_interval_ms(s)?;
            let times: Vec<i64> = pts.iter().map(|p| p.t).collect();
            Box::new(move |start, i| times[i] - times[start] >= width)
        }
        v => {
            let n = v.as_u64().filter(|n| *n >= 1).ok_or_else(|| {
                DbError::ExecutionError(format!(
                    "{NAME}: the window must be a count >= 1 or an interval like '7d'"
                ))
            })? as usize;
            Box::new(move |start, i| i - start >= n)
        }
    };
    let mut sum = RunningSum::default();
    let mut count = 0usize;
    let mut start = 0;
    let mut out = Vec::with_capacity(pts.len());
    for i in 0..pts.len() {
        if let Some(v) = pts[i].v {
            sum.add(v);
            count += 1;
        }
        while start < i && span(start, i) {
            if let Some(v) = pts[start].v {
                sum.add(-v);
                count -= 1;
            }
            start += 1;
        }
        let avg = (count >= min_points && count > 0).then(|| sum.value() / count as f64);
        out.push(with_value(&pts[i], float_or_null(avg)));
    }
    Ok(Value::Array(out))
}

/// `EMA(series, alpha)`: the exponential moving average, `alpha` the
/// weight of the newest value — from 0 (excluded) to 1 — or a span `n` > 1
/// standing for `alpha = 2 / (n + 1)`. It starts at the first value; a null
/// point is null and leaves the average where it was.
fn ema(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "EMA";
    if args.len() != 2 {
        return Err(DbError::ExecutionError(format!(
            "{NAME} requires 2 arguments: series, alpha (0 < alpha <= 1) or a span (> 1)"
        )));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let alpha = match args[1].as_f64() {
        Some(a) if a > 0.0 && a <= 1.0 => a,
        Some(n) if n > 1.0 && n.fract() == 0.0 => 2.0 / (n + 1.0),
        _ => {
            return Err(DbError::ExecutionError(format!(
                "{NAME}: the smoothing is an alpha (0 < alpha <= 1) or a whole span > 1"
            )))
        }
    };
    let pts = shaped_points(NAME, &args[0])?;
    let mut acc: Option<f64> = None;
    let mut out = Vec::with_capacity(pts.len());
    for p in &pts {
        let v = p.v.map(|v| {
            let next = match acc {
                None => v,
                Some(a) => alpha * v + (1.0 - alpha) * a,
            };
            acc = Some(next);
            next
        });
        out.push(with_value(p, float_or_null(v)));
    }
    Ok(Value::Array(out))
}

/// `PCT_CHANGE(series, [periods])`: the change from the point `periods`
/// before (1 by default), in percent: 100 → 110 is 10. Null for the first
/// points, around a null, and from a zero.
fn pct_change(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "PCT_CHANGE";
    if args.is_empty() || args.len() > 2 {
        return Err(DbError::ExecutionError(format!(
            "{NAME} requires 1-2 arguments: series, [periods]"
        )));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let periods = match args.get(1) {
        None | Some(Value::Null) => 1,
        Some(v) => v.as_u64().filter(|n| *n >= 1).ok_or_else(|| {
            DbError::ExecutionError(format!("{NAME}: periods must be an integer >= 1"))
        })? as usize,
    };
    let pts = shaped_points(NAME, &args[0])?;
    let out = (0..pts.len())
        .map(|i| {
            let change = i
                .checked_sub(periods)
                .and_then(|j| Some((pts[j].v?, pts[i].v?)))
                .filter(|(before, _)| *before != 0.0)
                .map(|(before, now)| (now - before) / before * 100.0);
            with_value(&pts[i], float_or_null(change))
        })
        .collect();
    Ok(Value::Array(out))
}

/// `CUMULATIVE_SUM(series)`: the running total at each point — a balance
/// line by line, a cumulated MRR, a burn-up. Integers add exactly; decimals
/// given as text (`"19.90"`) add exactly as `DEC_SUM` does and give text; a
/// null point shows the total so far.
fn cumulative_sum(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "CUMULATIVE_SUM";
    if args.len() != 1 {
        return Err(DbError::ExecutionError(format!(
            "{NAME} requires 1 argument: an array of numbers, of decimals as text, or of {{t, v}} \
             objects"
        )));
    }
    let arr = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::Array(a) => a,
        _ => return Err(DbError::ExecutionError(format!("{NAME}: expects an array"))),
    };
    // Decimals as text: the exact running sum, as text.
    let raw = |item: &Value| -> Option<Value> {
        match item {
            Value::Object(o) => o.get("v").or_else(|| o.get("value")).cloned(),
            other => Some(other.clone()),
        }
    };
    if arr
        .iter()
        .any(|item| matches!(raw(item), Some(Value::String(_))))
    {
        let mut pts: Vec<(i64, &Value)> = arr
            .iter()
            .enumerate()
            .map(|(i, item)| match item {
                Value::Object(o) => (point_time(o).unwrap_or(i as i64), item),
                _ => (i as i64, item),
            })
            .collect();
        if !pts.windows(2).all(|w| w[0].0 <= w[1].0) {
            pts.sort_by_key(|(t, _)| *t);
        }
        let mut total = rust_decimal::Decimal::ZERO;
        let mut out = Vec::with_capacity(pts.len());
        for (t, item) in pts {
            if let Some(d) = super::decimal::parse(NAME, &raw(item).unwrap_or(Value::Null))? {
                total = total.checked_add(d).ok_or_else(|| {
                    DbError::ExecutionError(format!(
                        "{NAME}: the sum needs more than 28 significant digits"
                    ))
                })?;
            }
            let p = Point { item, t, v: None };
            out.push(with_value(&p, Value::String(total.to_string())));
        }
        return Ok(Value::Array(out));
    }
    let pts = shaped_points(NAME, &args[0])?;
    let mut int: Option<i64> = Some(0);
    let mut sum = RunningSum::default();
    let mut out = Vec::with_capacity(pts.len());
    for p in &pts {
        if let Some(v) = p.v {
            let as_int = match p.item {
                Value::Number(n) => n.as_i64(),
                Value::Object(o) => o
                    .get("v")
                    .or_else(|| o.get("value"))
                    .and_then(Value::as_i64),
                _ => None,
            };
            int = match (int, as_int) {
                (Some(acc), Some(n)) => acc.checked_add(n),
                _ => None,
            };
            sum.add(v);
        }
        let total = match int {
            Some(i) => Value::from(i),
            None => float_or_null(Some(sum.value())),
        };
        out.push(with_value(p, total));
    }
    Ok(Value::Array(out))
}

/// `WIDTH_BUCKET(value, low, high, count)`, as SQL defines it: the bucket
/// (1 to `count`) of `value` among `count` equal buckets from `low` to
/// `high`; 0 below `low`, `count + 1` from `high` on. `low > high` counts
/// the buckets the other way.
fn width_bucket(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "WIDTH_BUCKET";
    if args.len() != 4 {
        return Err(DbError::ExecutionError(format!(
            "{NAME} requires 4 arguments: value, low, high, count"
        )));
    }
    if args.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let (Some(v), Some(lo), Some(hi)) = (args[0].as_f64(), args[1].as_f64(), args[2].as_f64())
    else {
        return Err(DbError::ExecutionError(format!(
            "{NAME}: value, low and high must be numbers"
        )));
    };
    let n = args[3]
        .as_u64()
        .filter(|n| (1..=1_000_000).contains(n))
        .ok_or_else(|| {
            DbError::ExecutionError(format!(
                "{NAME}: count must be an integer from 1 to 1000000"
            ))
        })?;
    if lo == hi || !lo.is_finite() || !hi.is_finite() || !v.is_finite() {
        return Err(DbError::ExecutionError(format!(
            "{NAME}: low and high must be different finite numbers"
        )));
    }
    let bucket = if lo < hi {
        if v < lo {
            0
        } else if v >= hi {
            n + 1
        } else {
            ((v - lo) / (hi - lo) * n as f64).floor() as u64 + 1
        }
    } else if v > lo {
        0
    } else if v <= hi {
        n + 1
    } else {
        ((lo - v) / (lo - hi) * n as f64).floor() as u64 + 1
    };
    Ok(Value::from(bucket.min(n + 1)))
}

/// `SESSIONIZE(events, gap, [time path])` (card #1145): the events cut into
/// sessions wherever more than `gap` (an interval like `"30m"`, or
/// milliseconds) passes between two of them, in time order:
/// `[{start, end, duration, count, events}]`, `start` and `end` the first
/// and last event's time as stored, `duration` in milliseconds. The time is
/// read at the path (`t`, `ts`, `time` or `at` by default; a number is
/// milliseconds, text a date); an event without one is left out.
fn sessionize(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "SESSIONIZE";
    if args.len() < 2 || args.len() > 3 {
        return Err(DbError::ExecutionError(format!(
            "{NAME} requires 2-3 arguments: events, gap (like '30m'), [time path]"
        )));
    }
    let events = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::Array(a) => a,
        _ => {
            return Err(DbError::ExecutionError(format!(
                "{NAME}: expects an array of events"
            )))
        }
    };
    let gap = match &args[1] {
        Value::String(s) => parse_interval_ms(s)?,
        v => v.as_i64().filter(|g| *g >= 0).ok_or_else(|| {
            DbError::ExecutionError(format!(
                "{NAME}: the gap is an interval like '30m' or milliseconds >= 0"
            ))
        })?,
    };
    let path = match args.get(2) {
        None | Some(Value::Null) => None,
        Some(Value::String(p)) => Some(p.as_str()),
        Some(_) => {
            return Err(DbError::ExecutionError(format!(
                "{NAME}: the time path is text, like \"at\""
            )))
        }
    };
    let mut timed: Vec<(i64, usize, &Value, &Value)> = Vec::with_capacity(events.len());
    for (i, e) in events.iter().enumerate() {
        let raw = match path {
            Some(p) => super::misc::lookup_path(e, p),
            None => ["t", "ts", "time", "at"].iter().find_map(|k| e.get(*k)),
        };
        let Some(raw) = raw.filter(|v| !v.is_null()) else {
            continue;
        };
        let ms = match raw {
            Value::Number(n) => n.as_f64().map(|f| f.floor() as i64).unwrap_or(0),
            other => crate::sdbql::executor::utils::parse_datetime(other)
                .map_err(|_| {
                    DbError::ExecutionError(format!(
                        "{NAME}: event {i} has a time that is neither milliseconds nor a date: \
                         {other}"
                    ))
                })?
                .timestamp_millis(),
        };
        timed.push((ms, i, raw, e));
    }
    timed.sort_by_key(|(ms, i, _, _)| (*ms, *i));
    let mut out = Vec::new();
    let mut start = 0;
    for i in 1..=timed.len() {
        if i == timed.len() || timed[i].0 - timed[i - 1].0 > gap {
            let part = &timed[start..i];
            if let (Some(first), Some(last)) = (part.first(), part.last()) {
                out.push(json!({
                    "start": first.2,
                    "end": last.2,
                    "duration": last.0 - first.0,
                    "count": part.len(),
                    "events": part.iter().map(|(_, _, _, e)| (*e).clone()).collect::<Vec<_>>(),
                }));
            }
            start = i;
        }
    }
    Ok(Value::Array(out))
}

/// A bucket edge as a document would hold it: `25`, not `25.0`.
pub(crate) fn edge(f: f64) -> Value {
    if f.fract() == 0.0 && f.abs() < 9e15 {
        Value::from(f as i64)
    } else {
        float_or_null(Some(f))
    }
}

/// `HISTOGRAM(values, buckets, [low], [high])`: how many of the numbers
/// fall in each bucket, as `[{min, max, count}, …]`. `buckets` is a count
/// of equal buckets from `low` to `high` (the smallest and largest value by
/// default), or the edges themselves (`[0, 100, 250, 1000]`). A bucket
/// holds its `min` and not its `max`, but the last holds both; values out
/// of the range, nulls and what is not a number are left out.
fn histogram(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "HISTOGRAM";
    if args.len() < 2 || args.len() > 4 {
        return Err(DbError::ExecutionError(format!(
            "{NAME} requires 2-4 arguments: values, buckets (a count or the edges), [low], [high]"
        )));
    }
    let values: Vec<f64> = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::Array(a) => a
            .iter()
            .filter_map(Value::as_f64)
            .filter(|f| f.is_finite())
            .collect(),
        _ => {
            return Err(DbError::ExecutionError(format!(
                "{NAME}: expects an array of numbers"
            )))
        }
    };
    let edges: Vec<f64> = match &args[1] {
        Value::Array(edges) => {
            if args.len() > 2 {
                return Err(DbError::ExecutionError(format!(
                    "{NAME}: low and high go with a count of buckets, not with edges"
                )));
            }
            let edges: Option<Vec<f64>> = edges.iter().map(Value::as_f64).collect();
            match edges {
                Some(e) if e.len() >= 2 && e.windows(2).all(|w| w[0] < w[1]) => e,
                _ => {
                    return Err(DbError::ExecutionError(format!(
                        "{NAME}: edges must be at least 2 increasing numbers"
                    )))
                }
            }
        }
        v => {
            let n = v
                .as_u64()
                .filter(|n| (1..=10_000).contains(n))
                .ok_or_else(|| {
                    DbError::ExecutionError(format!(
                        "{NAME}: buckets must be a count from 1 to 10000, or an array of edges"
                    ))
                })? as usize;
            let bound = |at: usize, pick: fn(f64, f64) -> f64| -> DbResult<Option<f64>> {
                match args.get(at) {
                    None | Some(Value::Null) => Ok(values.iter().copied().reduce(pick)),
                    Some(v) => v.as_f64().map(Some).ok_or_else(|| {
                        DbError::ExecutionError(format!("{NAME}: low and high must be numbers"))
                    }),
                }
            };
            let (Some(lo), Some(hi)) = (bound(2, f64::min)?, bound(3, f64::max)?) else {
                return Ok(Value::Array(Vec::new()));
            };
            if lo > hi {
                return Err(DbError::ExecutionError(format!(
                    "{NAME}: low must not be above high"
                )));
            }
            if lo == hi {
                let count = values.iter().filter(|v| **v == lo).count();
                return Ok(json!([{ "min": edge(lo), "max": edge(hi), "count": count }]));
            }
            (0..=n)
                .map(|i| {
                    if i == n {
                        hi
                    } else {
                        lo + (hi - lo) * i as f64 / n as f64
                    }
                })
                .collect()
        }
    };
    let buckets = edges.len() - 1;
    let (lo, hi) = (edges[0], edges[buckets]);
    let mut counts = vec![0u64; buckets];
    for v in values {
        if v < lo || v > hi {
            continue;
        }
        // The last edge not above v; the top edge belongs to the last bucket.
        let at = edges.partition_point(|e| *e <= v).saturating_sub(1);
        counts[at.min(buckets - 1)] += 1;
    }
    Ok(Value::Array(
        (0..buckets)
            .map(
                |i| json!({ "min": edge(edges[i]), "max": edge(edges[i + 1]), "count": counts[i] }),
            )
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_parser_is_char_safe_and_rejects_non_positive() {
        assert!(parse_interval("é").is_err());
        assert!(parse_interval("5µ").is_err());
        assert!(parse_interval("5é").is_err());
        assert!(parse_interval("0s").is_err());
        assert!(parse_interval("-5m").is_err());
        assert!(parse_interval("m").is_err());
        assert!(parse_interval("5").is_err());
        assert_eq!(parse_interval_ms("5m").unwrap(), 300_000);
        assert_eq!(parse_interval_ms("250ms").unwrap(), 250);
        assert_eq!(parse_interval_ms("2w").unwrap(), 1_209_600_000);
        assert_eq!(parse_interval_ms("3 hours").unwrap(), 10_800_000);
        assert_eq!(parse_interval("2mo").unwrap(), Interval::Months(2));
        assert_eq!(parse_interval("1y").unwrap(), Interval::Months(12));
        assert!(parse_interval_ms("1mo").is_err());
        assert!(parse_interval("99999999999999999d").is_err());
    }

    #[test]
    fn fill_interpolates_linearly_by_time() {
        let r = fill(&[
            json!([{"t":0,"v":0},{"t":1,"v":null},{"t":3,"v":null},{"t":4,"v":8}]),
            json!("interp"),
        ])
        .unwrap();
        assert_eq!(r[1]["v"], json!(2.0));
        assert_eq!(r[2]["v"], json!(6.0));
        let r = fill(&[
            json!([{"ts":0.0,"v":1},{"ts":1.0,"v":null},{"ts":2.0,"v":3}]),
            json!("interp"),
        ])
        .unwrap();
        assert_eq!(r[1]["t"], json!(1));
        assert_eq!(r[1]["v"], json!(2.0));
        let r = fill(&[json!([null, 5]), json!("next")]).unwrap();
        assert_eq!(r[0]["v"], json!(5.0));
        assert!(fill(&[json!([1]), json!("bogus")]).is_err());
    }

    #[test]
    fn resample_negative_timestamps_floor() {
        let r = resample(&[json!([{"t":-1,"v":1},{"t":1,"v":2}]), json!("1s")]).unwrap();
        assert_eq!(r[0]["t"], json!(-1000));
        assert_eq!(r[1]["t"], json!(0));
    }

    #[test]
    fn rate_same_instant_is_null() {
        let r = rate(&[json!([{"t":0,"v":0},{"t":0,"v":5}]), json!("1s")]).unwrap();
        assert_eq!(r[0]["v"], Value::Null);
    }

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args).unwrap().unwrap()
    }

    #[test]
    fn moving_averages_keep_the_shape() {
        assert_eq!(
            call("MOVING_AVG", &[json!([1, 2, 3, 4, null, 6]), json!(3)]),
            json!([1.0, 1.5, 2.0, 3.0, 3.5, 5.0])
        );
        // At least 3 values in the window, or null.
        assert_eq!(
            call("MOVING_AVG", &[json!([1, 2, 3, 4]), json!(3), json!(3)]),
            json!([null, null, 2.0, 3.0])
        );
        // By time: the points of the last 2 days, each object kept.
        let day = 86_400_000i64;
        let series = json!([
            {"t": 0, "v": 10, "host": "a"},
            {"t": day, "v": 20, "host": "a"},
            {"t": 3 * day, "v": 40, "host": "a"},
        ]);
        assert_eq!(
            call("MOVING_AVG", &[series, json!("2d")]),
            json!([
                {"t": 0, "v": 10.0, "host": "a"},
                {"t": day, "v": 15.0, "host": "a"},
                {"t": 3 * day, "v": 40.0, "host": "a"},
            ])
        );
        // No drift: the window after large values still averages exactly.
        let mut values: Vec<Value> = vec![json!(1e17), json!(-1e17)];
        values.extend([json!(0.1), json!(0.2), json!(0.3)]);
        let out = call("MOVING_AVG", &[Value::Array(values), json!(3)]);
        // A plain running sum loses 0.1 next to 1e17 and averages 0 here.
        let last = out[4].as_f64().unwrap();
        assert!((last - 0.2).abs() < 1e-12, "{last}");
        assert!(evaluate("MOVING_AVG", &[json!([1]), json!(0)]).is_err());
        assert_eq!(call("MOVING_AVG", &[Value::Null, json!(3)]), Value::Null);
    }

    #[test]
    fn ema_pct_change_and_running_sums() {
        assert_eq!(
            call("EMA", &[json!([10, 20, null, 30]), json!(0.5)]),
            json!([10.0, 15.0, null, 22.5])
        );
        // A span of 3 is alpha 0.5.
        assert_eq!(
            call("EMA", &[json!([10, 20]), json!(3)]),
            json!([10.0, 15.0])
        );
        assert!(evaluate("EMA", &[json!([1]), json!(0)]).is_err());
        assert!(evaluate("EMA", &[json!([1]), json!(2.5)]).is_err());
        assert_eq!(
            call("PCT_CHANGE", &[json!([100, 110, 99, 0, 5, null, 7])]),
            json!([null, 10.0, -10.0, -100.0, null, null, null])
        );
        assert_eq!(
            call("PCT_CHANGE", &[json!([100, 50, 200, 100]), json!(2)]),
            json!([null, null, 100.0, 100.0])
        );
        assert_eq!(
            call("CUMULATIVE_SUM", &[json!([1, 2, null, 3])]),
            json!([1, 3, 3, 6])
        );
        assert_eq!(
            call("CUMULATIVE_SUM", &[json!([0.1, 0.2, 0.3])]),
            json!([0.1, 0.30000000000000004, 0.6])
        );
        // Decimals as text add exactly, and stay text.
        assert_eq!(
            call("CUMULATIVE_SUM", &[json!(["0.10", "0.20", null, "-0.05"])]),
            json!(["0.10", "0.30", "0.30", "0.25"])
        );
        assert_eq!(
            call(
                "CUMULATIVE_SUM",
                &[json!([{"t": 2, "v": "5.00"}, {"t": 1, "v": "1.50"}])]
            ),
            json!([{"t": 1, "v": "1.50"}, {"t": 2, "v": "6.50"}])
        );
        assert_eq!(
            call(
                "CUMULATIVE_SUM",
                &[json!([{"t": 1, "value": 2}, {"t": 2, "value": 3}])]
            ),
            json!([{"t": 1, "value": 2}, {"t": 2, "value": 5}])
        );
        assert!(evaluate("CUMULATIVE_SUM", &[json!(["1", 0.5])]).is_err());
    }

    #[test]
    fn buckets() {
        let wb = |v: Value| call("WIDTH_BUCKET", &[v, json!(0), json!(100), json!(4)]);
        assert_eq!(wb(json!(-1)), json!(0));
        assert_eq!(wb(json!(0)), json!(1));
        assert_eq!(wb(json!(24.9)), json!(1));
        assert_eq!(wb(json!(25)), json!(2));
        assert_eq!(wb(json!(99.9)), json!(4));
        assert_eq!(wb(json!(100)), json!(5));
        assert_eq!(wb(Value::Null), Value::Null);
        // Counted the other way when low > high.
        assert_eq!(
            call("WIDTH_BUCKET", &[json!(90), json!(100), json!(0), json!(4)]),
            json!(1)
        );
        assert!(evaluate("WIDTH_BUCKET", &[json!(1), json!(1), json!(1), json!(4)]).is_err());

        assert_eq!(
            call("HISTOGRAM", &[json!([1, 2, 2, 3, 4, null, "x"]), json!(3)]),
            json!([
                {"min": 1, "max": 2, "count": 1},
                {"min": 2, "max": 3, "count": 2},
                {"min": 3, "max": 4, "count": 2},
            ])
        );
        assert_eq!(
            call(
                "HISTOGRAM",
                &[
                    json!([5, 120, 300, 999, 1000, 2000]),
                    json!([0, 100, 250, 1000])
                ]
            ),
            json!([
                {"min": 0, "max": 100, "count": 1},
                {"min": 100, "max": 250, "count": 1},
                {"min": 250, "max": 1000, "count": 3},
            ])
        );
        assert_eq!(
            call("HISTOGRAM", &[json!([5, 5]), json!(4)]),
            json!([{"min": 5, "max": 5, "count": 2}])
        );
        assert_eq!(call("HISTOGRAM", &[json!([]), json!(4)]), json!([]));
        assert_eq!(
            call(
                "HISTOGRAM",
                &[json!([0.5, 9]), json!(2), json!(0), json!(10)]
            ),
            json!([{"min": 0, "max": 5, "count": 1}, {"min": 5, "max": 10, "count": 1}])
        );
        assert!(evaluate("HISTOGRAM", &[json!([1]), json!([3, 1])]).is_err());
    }

    #[test]
    fn sessions() {
        let events = json!([
            {"at": "2026-12-01T10:00:00Z", "p": "/"},
            {"at": "2026-12-01T10:10:00Z", "p": "/a"},
            {"at": "2026-12-01T11:00:00Z", "p": "/b"},
            {"at": "2026-12-01T10:05:00Z", "p": "/c"},
            {"p": "/no-time"}
        ]);
        let s = call("SESSIONIZE", &[events, json!("30m"), json!("at")]);
        assert_eq!(s.as_array().unwrap().len(), 2);
        assert_eq!(s[0]["start"], json!("2026-12-01T10:00:00Z"));
        assert_eq!(s[0]["end"], json!("2026-12-01T10:10:00Z"));
        assert_eq!(s[0]["duration"], json!(600_000));
        assert_eq!(s[0]["count"], json!(3));
        assert_eq!(s[0]["events"][1]["p"], json!("/c"));
        assert_eq!(s[1]["count"], json!(1));
        // Milliseconds, the default time keys, a gap in ms.
        let s = call(
            "SESSIONIZE",
            &[json!([{"t": 0}, {"t": 100}, {"t": 301}]), json!(200)],
        );
        assert_eq!(s.as_array().unwrap().len(), 2);
        assert_eq!(call("SESSIONIZE", &[json!([]), json!("5m")]), json!([]));
        assert!(evaluate("SESSIONIZE", &[json!([{"t": "x"}]), json!("5m")]).is_err());
    }

    mod running_sum {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            /// A sliding window summed by adding each value and taking out
            /// the one that leaves (card #1176): once the large values have
            /// left the window, the sum of the small ones is exact, however
            /// large the others were (up to 1e18, past what a float holds
            /// to the unit).
            #[test]
            fn a_sliding_sum_does_not_drift(
                big in prop::collection::vec(-1_000_000_000_000_000_000i64..1_000_000_000_000_000_000, 1..30),
                small in prop::collection::vec(-1000i64..1000, 1..40),
                window in 1usize..10,
            ) {
                let values: Vec<i64> = big.iter().chain(&small).copied().collect();
                let mut sum = RunningSum::default();
                for (i, &v) in values.iter().enumerate() {
                    sum.add(v as f64);
                    if i >= window {
                        sum.add(-(values[i - window] as f64));
                    }
                    let start = (i + 1).saturating_sub(window);
                    if start >= big.len() {
                        let exact: i64 = values[start..=i].iter().sum();
                        prop_assert_eq!(sum.value(), exact as f64, "window ending at {}", i);
                    }
                }
            }
        }
    }
}
