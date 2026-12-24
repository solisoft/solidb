//! More series functions: `LTTB` (downsampling that keeps the shape of a
//! curve), `TIME_WEIGHTED_AVG`, `ZSCORE` and `FORECAST_LINEAR`.
//!
//! They read a series as the rest of the module does: an array of numbers
//! (their position is their time) or of `{t, v}` objects, in time order,
//! times in milliseconds. A time may also be a date as text, which the
//! older functions of the module do not read.

use super::{parse_interval_ms, shaped_points, with_value, Point, RunningSum};
use crate::error::{DbError, DbResult};
use crate::sdbql::executor::builtins::stats::float_or_null;
use crate::sdbql::executor::utils::parse_datetime;
use serde_json::Value;
use std::collections::VecDeque;

/// The points of a series as the module reads them, plus one way to write
/// a time: a date as text (`"2026-12-05T10:00:00Z"`, as documents keep
/// them), read as its milliseconds. Left as a position, as the older
/// functions leave it, such a time would make an average over time one
/// over points without a word. Text that is no date is an error.
fn points<'a>(name: &str, v: &'a Value) -> DbResult<Vec<Point<'a>>> {
    let mut points = shaped_points(name, v)?;
    let mut dated = false;
    for p in &mut points {
        let Value::Object(o) = p.item else { continue };
        // The field the module reads the time at: the first one there.
        let Some(time @ Value::String(text)) = ["t", "ts", "time"].iter().find_map(|k| o.get(*k))
        else {
            continue;
        };
        p.t = parse_datetime(time)
            .map_err(|_| {
                DbError::ExecutionError(format!(
                    "{name}: a point's time is neither milliseconds nor a date: \"{text}\""
                ))
            })?
            .timestamp_millis();
        dated = true;
    }
    if dated && !points.windows(2).all(|w| w[0].t <= w[1].t) {
        points.sort_by_key(|p| p.t);
    }
    Ok(points)
}

pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    match name {
        "LTTB" => lttb(args).map(Some),
        "TIME_WEIGHTED_AVG" => time_weighted_avg(args).map(Some),
        "ZSCORE" => zscore(args).map(Some),
        "FORECAST_LINEAR" => forecast_linear(args).map(Some),
        _ => Ok(None),
    }
}

/// `LTTB(series, n)`: the series reduced to `n` of its points, chosen so
/// that the curve drawn through them looks like the original (Largest
/// Triangle Three Buckets, Steinarsson 2013): the first and the last point,
/// and from each of `n - 2` buckets in between the point that forms the
/// largest triangle with the point kept before it and the average of the
/// next bucket. The points are returned as given; those without a value
/// are left out; a series of `n` points or fewer is returned whole.
fn lttb(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "LTTB";
    if args.len() != 2 {
        return Err(DbError::ExecutionError(format!(
            "{NAME} requires 2 arguments: series, the number of points to keep"
        )));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let n = super::super::array::as_count(&args[1])
        .filter(|n| *n >= 2)
        .ok_or_else(|| {
            DbError::ExecutionError(format!(
                "{NAME}: the number of points to keep is an integer >= 2"
            ))
        })?;
    let n = usize::try_from(n).unwrap_or(usize::MAX);
    let all = points(NAME, &args[0])?;
    let pts: Vec<(&Point<'_>, f64)> = all.iter().filter_map(|p| Some((p, p.v?))).collect();
    let len = pts.len();
    if len <= n {
        return Ok(Value::Array(
            pts.iter().map(|(p, _)| p.item.clone()).collect(),
        ));
    }
    let mut out = Vec::with_capacity(n);
    out.push(pts[0].0.item.clone());
    if n > 2 {
        // Where bucket `i` starts: the `len - 2` points between the first
        // and the last, cut in `n - 2` buckets (each holds at least one, as
        // there are more points than buckets). In integers, so that the
        // last bucket ends exactly at the last point.
        let edge = |i: usize| (i as u128 * (len - 2) as u128 / (n - 2) as u128) as usize + 1;
        let mut kept = 0;
        for i in 0..n - 2 {
            let (start, end) = (edge(i), edge(i + 1));
            // The average of the next bucket (the last point after the
            // last bucket).
            let next = &pts[end..edge(i + 2).min(len)];
            let count = next.len() as f64;
            let avg_t = next.iter().map(|(p, _)| p.t as f64).sum::<f64>() / count;
            let avg_v = next.iter().map(|(_, v)| *v).sum::<f64>() / count;
            let (at, av) = (pts[kept].0.t as f64, pts[kept].1);
            let mut best = start;
            let mut largest = -1.0;
            for (j, (p, v)) in pts.iter().enumerate().take(end).skip(start) {
                let area = ((at - avg_t) * (v - av) - (at - p.t as f64) * (avg_v - av)).abs();
                if area > largest {
                    largest = area;
                    best = j;
                }
            }
            out.push(pts[best].0.item.clone());
            kept = best;
        }
    }
    out.push(pts[len - 1].0.item.clone());
    Ok(Value::Array(out))
}

/// `TIME_WEIGHTED_AVG(series, [method], [end])`: the average of a value
/// over time rather than over its points, each value weighing as long as it
/// lasted — what a gauge sampled at uneven intervals averaged.
///
/// `"locf"` (the default) holds each value until the next point; `"linear"`
/// joins the points with straight lines. The last value lasts until `end`
/// (milliseconds or a date) when one is given, and weighs nothing otherwise. Points
/// without a value are skipped; a series that covers no time (a single
/// point) averages its values; an empty one is null.
fn time_weighted_avg(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "TIME_WEIGHTED_AVG";
    if args.is_empty() || args.len() > 3 {
        return Err(DbError::ExecutionError(format!(
            "{NAME} requires 1-3 arguments: series, [method ('locf' or 'linear')], [end]"
        )));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let linear = match args.get(1) {
        None | Some(Value::Null) => false,
        Some(Value::String(m)) if m.eq_ignore_ascii_case("locf") => false,
        Some(Value::String(m)) if m.eq_ignore_ascii_case("linear") => true,
        Some(_) => {
            return Err(DbError::ExecutionError(format!(
                "{NAME}: the method is 'locf' or 'linear'"
            )))
        }
    };
    let pts: Vec<(i64, f64)> = points(NAME, &args[0])?
        .iter()
        .filter_map(|p| Some((p.t, p.v?)))
        .collect();
    let (Some(first), Some(last)) = (pts.first(), pts.last()) else {
        return Ok(Value::Null);
    };
    let end = match args.get(2) {
        None | Some(Value::Null) => last.0,
        Some(v) => {
            let end = match v {
                Value::String(_) => parse_datetime(v).ok().map(|at| at.timestamp_millis()),
                v => v
                    .as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.floor() as i64),
            }
            .ok_or_else(|| {
                DbError::ExecutionError(format!(
                    "{NAME}: the end is a time in milliseconds or a date"
                ))
            })?;
            if end < last.0 {
                return Err(DbError::ExecutionError(format!(
                    "{NAME}: the end ({end}) is before the last point ({})",
                    last.0
                )));
            }
            end
        }
    };
    let total = (end - first.0) as f64;
    if total <= 0.0 {
        let mut sum = RunningSum::default();
        for (_, v) in &pts {
            sum.add(*v);
        }
        return Ok(float_or_null(Some(sum.value() / pts.len() as f64)));
    }
    let mut area = RunningSum::default();
    for w in pts.windows(2) {
        let height = if linear {
            (w[0].1 + w[1].1) / 2.0
        } else {
            w[0].1
        };
        area.add(height * (w[1].0 - w[0].0) as f64);
    }
    area.add(last.1 * (end - last.0) as f64);
    Ok(float_or_null(Some(area.value() / total)))
}

/// A count, a mean and the sum of squared deviations from it (`m2`).
#[derive(Clone, Copy, Default)]
struct Stats {
    n: usize,
    mean: f64,
    m2: f64,
}

impl Stats {
    /// Of `values`, in two passes, the mean first and then the deviations
    /// from it: the most exact way, and the one a fresh computation takes.
    fn of(values: impl Iterator<Item = f64> + Clone) -> Self {
        let (n, sum) = values
            .clone()
            .fold((0usize, 0.0), |(n, s), v| (n + 1, s + v));
        if n == 0 {
            return Self::default();
        }
        let mean = sum / n as f64;
        let m2 = values.map(|v| (v - mean).powi(2)).sum();
        Self { n, mean, m2 }
    }

    /// One more value (Welford's update).
    fn add(&mut self, x: f64) {
        self.n += 1;
        let d = x - self.mean;
        self.mean += d / self.n as f64;
        self.m2 += d * (x - self.mean);
    }

    /// One value fewer (Welford's update, reversed).
    fn remove(&mut self, x: f64) {
        if self.n <= 1 {
            *self = Self::default();
            return;
        }
        let d = x - self.mean;
        let mean = self.mean - d / (self.n - 1) as f64;
        self.m2 = (self.m2 - d * (x - mean)).max(0.0);
        self.mean = mean;
        self.n -= 1;
    }

    /// How many standard deviations (of the population) `x` lies from the
    /// mean; `None` with fewer than two values or no spread at all.
    fn score(&self, x: f64) -> Option<f64> {
        if self.n < 2 {
            return None;
        }
        let deviation = (self.m2 / self.n as f64).sqrt();
        (deviation > 0.0 && deviation.is_finite()).then_some((x - self.mean) / deviation)
    }
}

/// The stats of a window that slides: updated in place as values come and
/// go, and computed afresh from the window when a value that leaves took
/// most of the spread with it (the update then keeps the rounding error of
/// the large value, which can outweigh what remains), and after a window's
/// worth of removals so that errors do not pile up. Each value is read again
/// a bounded number of times, so the cost stays linear in the series.
struct SlidingStats {
    stats: Stats,
    removed: usize,
}

/// The share of the spread a removal may take before the stats are
/// computed afresh: past it, the update would lose about 20 bits.
const FRESH_BELOW: f64 = 1e-6;

impl SlidingStats {
    fn new() -> Self {
        Self {
            stats: Stats::default(),
            removed: 0,
        }
    }

    fn remove(&mut self, x: f64, window: &VecDeque<(i64, f64)>) {
        let before = self.stats.m2;
        self.stats.remove(x);
        self.removed += 1;
        let lost_the_spread = before > 0.0 && self.stats.m2 <= before * FRESH_BELOW;
        if lost_the_spread || self.removed >= window.len() {
            self.stats = Stats::of(window.iter().map(|(_, v)| *v));
            self.removed = 0;
        }
    }
}

/// `ZSCORE(series, [window])`: each value as its distance from the mean, in
/// standard deviations (of the population, as `STDDEV`).
///
/// Without a window the mean and the deviation are those of the whole
/// series. With one — a count of points, or an interval like `"7d"` — each
/// point is scored against the points before it in the window, itself
/// excluded: what an anomaly detector asks ("is this far from what came
/// just before?"). The series keeps its shape; a point is null when it has
/// no value, when fewer than two values precede it in the window, or when
/// they do not vary.
fn zscore(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "ZSCORE";
    if args.is_empty() || args.len() > 2 {
        return Err(DbError::ExecutionError(format!(
            "{NAME} requires 1-2 arguments: series, [window (a count or an interval like '7d')]"
        )));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let pts = points(NAME, &args[0])?;
    // The window: at most `count` points, no older than `width`.
    let (count, width) = match args.get(1) {
        None | Some(Value::Null) => {
            let stats = Stats::of(pts.iter().filter_map(|p| p.v));
            return Ok(Value::Array(
                pts.iter()
                    .map(|p| with_value(p, float_or_null(p.v.and_then(|v| stats.score(v)))))
                    .collect(),
            ));
        }
        Some(Value::String(s)) => (usize::MAX, parse_interval_ms(s)?),
        Some(v) => {
            let n = super::super::array::as_count(v)
                .filter(|n| *n >= 2)
                .ok_or_else(|| {
                    DbError::ExecutionError(format!(
                        "{NAME}: the window is a count of points >= 2 or an interval like '7d'"
                    ))
                })?;
            (usize::try_from(n).unwrap_or(usize::MAX), i64::MAX)
        }
    };
    let mut window: VecDeque<(i64, f64)> = VecDeque::new();
    let mut sliding = SlidingStats::new();
    let mut out = Vec::with_capacity(pts.len());
    for p in &pts {
        while window
            .front()
            .is_some_and(|(t, _)| p.t.saturating_sub(*t) > width)
        {
            if let Some((_, old)) = window.pop_front() {
                sliding.remove(old, &window);
            }
        }
        out.push(with_value(
            p,
            float_or_null(p.v.and_then(|v| sliding.stats.score(v))),
        ));
        if let Some(v) = p.v {
            window.push_back((p.t, v));
            sliding.stats.add(v);
            if window.len() > count {
                if let Some((_, old)) = window.pop_front() {
                    sliding.remove(old, &window);
                }
            }
        }
    }
    Ok(Value::Array(out))
}

/// `FORECAST_LINEAR(series, at)`: the value the least-squares line
/// through the series' points gives at a time, or at each time of an array.
/// A time is on the series' axis: milliseconds or a date as text for a
/// series of `{t, v}` objects, a position for an array of numbers (the next
/// one is its length). Null when fewer than two points have a value, or
/// when they all share one time.
fn forecast_linear(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "FORECAST_LINEAR";
    if args.len() != 2 {
        return Err(DbError::ExecutionError(format!(
            "{NAME} requires 2 arguments: series, at (a time or an array of times)"
        )));
    }
    if args[0].is_null() || args[1].is_null() {
        return Ok(Value::Null);
    }
    // A series of bare numbers has positions, not times: a date there
    // would be read as a position billions of steps away. A series that
    // mixes the two has neither.
    let items = args[0].as_array().map_or(&[][..], Vec::as_slice);
    let numbers = items.iter().any(Value::is_number);
    if numbers && items.iter().any(Value::is_object) {
        return Err(DbError::ExecutionError(format!(
            "{NAME}: the series mixes bare numbers and {{t, v}} points; use one or the other"
        )));
    }
    let positions = numbers;
    let pts = points(NAME, &args[0])?;
    let known: Vec<(f64, f64)> = pts
        .iter()
        .filter_map(|p| p.v.map(|v| (p.t as f64, v)))
        .collect();
    // Times measured from the first one, so that milliseconds since 1970
    // keep their digits in the products.
    let origin = known.first().map_or(0.0, |k| k.0);
    let line = (known.len() >= 2).then(|| {
        let n = known.len() as f64;
        let mean_t = known.iter().map(|(t, _)| t - origin).sum::<f64>() / n;
        let mean_v = known.iter().map(|(_, v)| v).sum::<f64>() / n;
        let (mut stt, mut stv) = (0.0, 0.0);
        for (t, v) in &known {
            let dt = t - origin - mean_t;
            stt += dt * dt;
            stv += dt * (v - mean_v);
        }
        (stt > 0.0).then_some((mean_t, mean_v, stv / stt))
    });
    let line = line.flatten();
    let time = |v: &Value| -> DbResult<f64> {
        if positions && v.is_string() {
            return Err(DbError::ExecutionError(format!(
                "{NAME}: the series is an array of numbers, so a time to forecast is a \
                 position (0 for the first value), not text"
            )));
        }
        match v {
            Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
            Value::String(_) => parse_datetime(v).ok().map(|d| d.timestamp_millis() as f64),
            _ => None,
        }
        .ok_or_else(|| {
            DbError::ExecutionError(format!(
                "{NAME}: a time to forecast is a number (milliseconds, or a position for an \
                 array of numbers) or a date"
            ))
        })
    };
    let at = |v: &Value| -> DbResult<Value> {
        if v.is_null() {
            return Ok(Value::Null);
        }
        let t = time(v)?;
        Ok(float_or_null(line.map(|(mean_t, mean_v, slope)| {
            mean_v + slope * (t - origin - mean_t)
        })))
    };
    match &args[1] {
        Value::Array(times) => Ok(Value::Array(
            times.iter().map(at).collect::<DbResult<Vec<_>>>()?,
        )),
        one => at(one),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args).unwrap().unwrap()
    }

    fn near(v: &Value, want: f64) {
        let got = v.as_f64().unwrap_or(f64::NAN);
        assert!((got - want).abs() < 1e-9, "{got} is not {want}");
    }

    #[test]
    fn lttb_keeps_the_ends_and_the_peaks() {
        // A flat line with one spike: the spike must survive.
        let mut series: Vec<Value> = (0..100).map(|i| json!({"t": i, "v": 1.0})).collect();
        series[40] = json!({"t": 40, "v": 50.0});
        let out = call("LTTB", &[Value::Array(series.clone()), json!(10)]);
        let out = out.as_array().unwrap();
        assert_eq!(out.len(), 10);
        assert_eq!(out[0], series[0]);
        assert_eq!(out[9], series[99]);
        assert!(out.contains(&series[40]), "{out:?}");
        // In time order, each point one of the original ones.
        let times: Vec<i64> = out.iter().map(|p| p["t"].as_i64().unwrap()).collect();
        assert!(times.windows(2).all(|w| w[0] < w[1]), "{times:?}");
    }

    #[test]
    fn lttb_on_numbers_and_small_series() {
        let series = json!([0, 0, 0, 9, 0, 0, 0, -9, 0, 0, 0]);
        let out = call("LTTB", &[series.clone(), json!(4)]);
        assert_eq!(out, json!([0, 9, -9, 0]));
        // Two points: the ends.
        assert_eq!(call("LTTB", &[series.clone(), json!(2)]), json!([0, 0]));
        // No more points than asked: the series itself, nulls left out.
        assert_eq!(
            call("LTTB", &[json!([1, null, 3]), json!(5)]),
            json!([1, 3])
        );
        assert_eq!(call("LTTB", &[json!([]), json!(5)]), json!([]));
        assert_eq!(call("LTTB", &[Value::Null, json!(5)]), Value::Null);
        assert!(evaluate("LTTB", &[series.clone(), json!(1)]).is_err());
        assert!(evaluate("LTTB", std::slice::from_ref(&series)).is_err());
        assert!(evaluate("LTTB", &[json!("x"), json!(3)]).is_err());
    }

    #[test]
    fn lttb_every_size_gives_that_many_points() {
        let series: Vec<Value> = (0..57)
            .map(|i| json!({"t": i * 1000, "v": f64::from(i % 9) - 4.0}))
            .collect();
        for n in 2..=57u64 {
            let out = call("LTTB", &[Value::Array(series.clone()), json!(n)]);
            let out = out.as_array().unwrap();
            assert_eq!(out.len() as u64, n);
            assert_eq!(out[0], series[0]);
            assert_eq!(out[out.len() - 1], series[56]);
            let times: Vec<i64> = out.iter().map(|p| p["t"].as_i64().unwrap()).collect();
            assert!(times.windows(2).all(|w| w[0] < w[1]), "n = {n}: {times:?}");
        }
    }

    #[test]
    fn time_weighted_average() {
        // 10 for 1 hour, then 20 for 3 hours, then a last reading.
        let series = json!([
            {"t": 0, "v": 10},
            {"t": 3_600_000, "v": 20},
            {"t": 14_400_000, "v": 99},
        ]);
        near(
            &call("TIME_WEIGHTED_AVG", std::slice::from_ref(&series)),
            17.5,
        );
        near(
            &call("TIME_WEIGHTED_AVG", &[series.clone(), json!("locf")]),
            17.5,
        );
        // Straight lines: (15 × 1 + 59.5 × 3) / 4.
        near(
            &call("TIME_WEIGHTED_AVG", &[series.clone(), json!("linear")]),
            48.375,
        );
        // The last value held for 4 more hours: (10 + 60 + 396) / 8.
        near(
            &call(
                "TIME_WEIGHTED_AVG",
                &[series.clone(), Value::Null, json!(28_800_000)],
            ),
            58.25,
        );
        assert!(evaluate(
            "TIME_WEIGHTED_AVG",
            &[series.clone(), Value::Null, json!(1000)]
        )
        .is_err());
        assert!(evaluate("TIME_WEIGHTED_AVG", &[series, json!("cubic")]).is_err());
    }

    #[test]
    fn time_weighted_average_edges() {
        assert_eq!(call("TIME_WEIGHTED_AVG", &[json!([])]), Value::Null);
        assert_eq!(call("TIME_WEIGHTED_AVG", &[Value::Null]), Value::Null);
        near(
            &call("TIME_WEIGHTED_AVG", &[json!([{"t": 5, "v": 7}])]),
            7.0,
        );
        // Points at the same time cover no time: their plain average.
        near(
            &call(
                "TIME_WEIGHTED_AVG",
                &[json!([{"t": 5, "v": 7}, {"t": 5, "v": 9}])],
            ),
            8.0,
        );
        // Bare numbers are one step apart; the last one weighs nothing.
        near(&call("TIME_WEIGHTED_AVG", &[json!([1, 2, 3])]), 1.5);
        near(
            &call("TIME_WEIGHTED_AVG", &[json!([1, 2, 3]), json!("linear")]),
            2.0,
        );
        // A point without a value is skipped: 10 lasts until t = 2.
        near(
            &call(
                "TIME_WEIGHTED_AVG",
                &[json!([{"t": 0, "v": 10}, {"t": 1, "v": null}, {"t": 2, "v": 0}])],
            ),
            10.0,
        );
    }

    #[test]
    fn times_written_as_dates_are_read() {
        // The same series, its times as milliseconds and as dates.
        let ms = json!([
            {"t": 1_796_464_800_000_i64, "v": 10},
            {"t": 1_796_468_400_000_i64, "v": 20},
            {"t": 1_796_479_200_000_i64, "v": 99},
        ]);
        let dates = json!([
            {"t": "2026-12-05T10:00:00Z", "v": 10},
            {"t": "2026-12-05T11:00:00Z", "v": 20},
            {"t": "2026-12-05T14:00:00Z", "v": 99},
        ]);
        for method in ["locf", "linear"] {
            assert_eq!(
                call("TIME_WEIGHTED_AVG", &[dates.clone(), json!(method)]),
                call("TIME_WEIGHTED_AVG", &[ms.clone(), json!(method)]),
            );
        }
        near(
            &call("TIME_WEIGHTED_AVG", std::slice::from_ref(&dates)),
            17.5,
        );
        // The end as a date too: the last value held for 4 more hours.
        near(
            &call(
                "TIME_WEIGHTED_AVG",
                &[dates.clone(), Value::Null, json!("2026-12-05T18:00:00Z")],
            ),
            58.25,
        );
        // `ts` and `time` as well, and dates out of order are sorted.
        let shuffled = json!([
            {"ts": "2026-12-05T11:00:00Z", "v": 20},
            {"ts": "2026-12-05T14:00:00Z", "v": 99},
            {"ts": "2026-12-05T10:00:00Z", "v": 10},
        ]);
        near(&call("TIME_WEIGHTED_AVG", &[shuffled]), 17.5);
        // A window of time over dates: the third point is scored against
        // the two of the hour before, the fourth has one left.
        let series = json!([
            {"t": "2026-12-05T10:00:00Z", "v": 1},
            {"t": "2026-12-05T10:30:00Z", "v": 3},
            {"t": "2026-12-05T11:00:00Z", "v": 4},
            {"t": "2026-12-05T13:00:00Z", "v": 9},
        ]);
        let out = call("ZSCORE", &[series.clone(), json!("1h")]);
        near(&out[2]["v"], 2.0);
        assert_eq!(out[3]["v"], Value::Null);
        assert_eq!(out[3]["t"], json!("2026-12-05T13:00:00Z"));
        // LTTB gives the points back as they came.
        let out = call("LTTB", &[series.clone(), json!(2)]);
        assert_eq!(out, json!([series[0], series[3]]));
        // Text that is no date is said, not read as a position.
        for name in ["TIME_WEIGHTED_AVG", "ZSCORE"] {
            let why = evaluate(
                name,
                &[json!([{"t": "soon", "v": 1}, {"t": "later", "v": 2}])],
            )
            .unwrap_err()
            .to_string();
            assert!(why.contains("neither milliseconds nor a date"), "{why}");
        }
        assert!(evaluate(
            "TIME_WEIGHTED_AVG",
            &[dates, Value::Null, json!("tomorrow")]
        )
        .is_err());
    }

    #[test]
    fn counts_may_be_whole_floats() {
        let series = json!([1, 5, 2, 8, 3, 9, 4, 7, 2, 6]);
        assert_eq!(
            call("LTTB", &[series.clone(), json!(4.0)]),
            call("LTTB", &[series.clone(), json!(4)])
        );
        assert!(evaluate("LTTB", &[series.clone(), json!(4.5)]).is_err());
        assert_eq!(
            call("ZSCORE", &[series.clone(), json!(3.0)]),
            call("ZSCORE", &[series.clone(), json!(3)])
        );
        assert!(evaluate("ZSCORE", &[series, json!(2.5)]).is_err());
    }

    #[test]
    fn zscore_of_the_whole_series() {
        // Mean 5, population deviation 2.
        let out = call("ZSCORE", &[json!([2, 4, 4, 4, 5, 5, 7, 9])]);
        let want = [-1.5, -0.5, -0.5, -0.5, 0.0, 0.0, 1.0, 2.0];
        for (got, want) in out.as_array().unwrap().iter().zip(want) {
            near(got, want);
        }
        // The shape is kept, a null stays null.
        let out = call(
            "ZSCORE",
            &[json!([{"t": 1, "v": 1}, {"t": 2, "v": null}, {"t": 3, "v": 3}])],
        );
        assert_eq!(
            out,
            json!([{"t": 1, "v": -1.0}, {"t": 2, "v": null}, {"t": 3, "v": 1.0}])
        );
        // Nothing varies, or a single value: no score.
        assert_eq!(
            call("ZSCORE", &[json!([3, 3, 3])]),
            json!([null, null, null])
        );
        assert_eq!(call("ZSCORE", &[json!([3])]), json!([null]));
        assert_eq!(call("ZSCORE", &[json!([])]), json!([]));
        assert_eq!(call("ZSCORE", &[Value::Null]), Value::Null);
    }

    #[test]
    fn zscore_against_what_came_before() {
        // Window of 3: 10 is scored against [1, 2, 3] (mean 2, deviation
        // sqrt(2/3)); the point after it against [2, 3, 10].
        let out = call("ZSCORE", &[json!([1, 2, 3, 10, 3]), json!(3)]);
        let out = out.as_array().unwrap();
        assert_eq!(out[0], Value::Null);
        assert_eq!(out[1], Value::Null);
        near(&out[2], (3.0 - 1.5) / 0.5);
        near(&out[3], 8.0 / (2.0f64 / 3.0).sqrt());
        near(&out[4], (3.0 - 5.0) / (38.0f64 / 3.0).sqrt());
        assert!(evaluate("ZSCORE", &[json!([1, 2]), json!(1)]).is_err());
        assert!(evaluate("ZSCORE", &[json!([1, 2]), json!("soon")]).is_err());
    }

    #[test]
    fn zscore_of_a_window_that_slid_onto_equal_values() {
        // Once the big values have left, the window holds three equal
        // values: they do not vary, so the next point has no score, and
        // the scores are those of a fresh computation.
        let out = call(
            "ZSCORE",
            &[json!([0.1, 1e9, 0.3, 7.7, 7.7, 7.7, 7.8, 7.7]), json!(3)],
        );
        let out = out.as_array().unwrap();
        assert_eq!(out[6], Value::Null, "{out:?}");
        let fresh = |w: &[f64], x: f64| {
            let n = w.len() as f64;
            let mean = w.iter().sum::<f64>() / n;
            let var = w.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n;
            (x - mean) / var.sqrt()
        };
        near(&out[7], fresh(&[7.7, 7.7, 7.8], 7.7));
        near(&out[5], fresh(&[0.3, 7.7, 7.7], 7.7));
    }

    #[test]
    fn sliding_stats_match_a_fresh_computation() {
        // Large values with small differences, and spikes that come and go.
        let values: Vec<f64> = (0..2000)
            .map(|i| {
                let spike = if i % 97 == 0 { 1e12 } else { 0.0 };
                1e6 + f64::from(i * 37 % 101) * 0.25 + spike
            })
            .collect();
        for width in [2, 3, 20, 150] {
            let series = json!(values);
            let out = call("ZSCORE", &[series, json!(width)]);
            let out = out.as_array().unwrap();
            for i in width..values.len() {
                let want = Stats::of(values[i - width..i].iter().copied()).score(values[i]);
                match (want, out[i].as_f64()) {
                    (None, got) => assert_eq!(got, None, "at {i}, width {width}"),
                    (Some(w), Some(g)) => assert!(
                        (w - g).abs() <= 1e-9 * w.abs().max(1.0),
                        "{g} and {w} at {i}, width {width}"
                    ),
                    (Some(w), None) => panic!("null where {w} at {i}, width {width}"),
                }
            }
        }
    }

    #[test]
    fn zscore_with_a_time_window() {
        const H: i64 = 3_600_000;
        let series = json!([
            {"t": 0, "v": 1},
            {"t": H, "v": 3},
            {"t": 2 * H, "v": 2},
            // 10 hours later the first points have left the 2-hour window.
            {"t": 12 * H, "v": 50},
            {"t": 13 * H, "v": 52},
            {"t": 14 * H, "v": 51},
        ]);
        let out = call("ZSCORE", &[series, json!("2h")]);
        let v: Vec<&Value> = out.as_array().unwrap().iter().map(|p| &p["v"]).collect();
        assert_eq!(*v[0], Value::Null);
        assert_eq!(*v[1], Value::Null);
        // Against [1, 3]: mean 2, deviation 1.
        near(v[2], 0.0);
        // Alone in its window, then one value before it: no score.
        assert_eq!(*v[3], Value::Null);
        assert_eq!(*v[4], Value::Null);
        // Against [50, 52].
        near(v[5], 0.0);
    }

    #[test]
    fn forecast_times_follow_the_series() {
        assert!(evaluate(
            "FORECAST_LINEAR",
            &[json!([1, 2, 3]), json!("2026-01-01T00:00:00Z")]
        )
        .is_err());
        assert_eq!(
            call("FORECAST_LINEAR", &[json!([1, 2]), json!([3, null])]),
            json!([4.0, null])
        );
        // Nothing to fit: null, whatever the time.
        assert_eq!(
            call(
                "FORECAST_LINEAR",
                &[json!([]), json!("2026-01-01T00:00:00Z")]
            ),
            Value::Null
        );
        assert_eq!(
            call(
                "FORECAST_LINEAR",
                &[json!([null, null]), json!("2026-01-01")]
            ),
            Value::Null
        );
        assert!(evaluate("FORECAST_LINEAR", &[json!([1, {"t": 5, "v": 2}]), json!(3)]).is_err());
    }

    #[test]
    fn forecast_on_a_line() {
        // 10, 12, 14, 16 at positions 0..3: the next two are 18 and 20.
        assert_eq!(
            call("FORECAST_LINEAR", &[json!([10, 12, 14, 16]), json!([4, 5])]),
            json!([18.0, 20.0])
        );
        assert_eq!(
            call("FORECAST_LINEAR", &[json!([10, 12, 14, 16]), json!(4)]),
            json!(18.0)
        );
        // Times as dates: one more a day.
        let series = json!([
            {"t": "2026-01-01T00:00:00Z", "v": 1},
            {"t": "2026-01-02T00:00:00Z", "v": 2},
            {"t": "2026-01-03T00:00:00Z", "v": 3},
        ]);
        let got = call(
            "FORECAST_LINEAR",
            &[series.clone(), json!("2026-01-10T00:00:00Z")],
        );
        near(&got, 10.0);
        // The same time in milliseconds.
        let ms = 1_768_003_200_000_i64; // 2026-01-10
        near(&call("FORECAST_LINEAR", &[series, json!(ms)]), 10.0);
        // Scattered points: the least-squares line y = 0.5x + 3 of
        // Anscombe's first set, at x = 20.
        let xs = [10, 8, 13, 9, 11, 14, 6, 4, 12, 7, 5];
        let ys = [
            8.04, 6.95, 7.58, 8.81, 8.33, 9.96, 7.24, 4.26, 10.84, 4.82, 5.68,
        ];
        let pts: Vec<Value> = xs
            .iter()
            .zip(ys)
            .map(|(x, y)| json!({"t": x, "v": y}))
            .collect();
        let got = call("FORECAST_LINEAR", &[Value::Array(pts), json!(20)]);
        let want = 3.000_090_909 + 0.500_090_909 * 20.0;
        assert!((got.as_f64().unwrap() - want).abs() < 1e-6, "{got}");
        // Too little to draw a line: null.
        assert_eq!(
            call("FORECAST_LINEAR", &[json!([5]), json!(1)]),
            Value::Null
        );
        assert_eq!(
            call(
                "FORECAST_LINEAR",
                &[json!([{"t": 1, "v": 1}, {"t": 1, "v": 2}]), json!(2)]
            ),
            Value::Null
        );
        assert_eq!(
            call("FORECAST_LINEAR", &[json!([1, null, 3]), json!(3)]),
            json!(4.0)
        );
        assert_eq!(
            call("FORECAST_LINEAR", &[Value::Null, json!(1)]),
            Value::Null
        );
        assert!(evaluate("FORECAST_LINEAR", &[json!([1, 2]), json!("soon")]).is_err());
        assert!(evaluate("FORECAST_LINEAR", &[json!([1, 2])]).is_err());
    }
}
