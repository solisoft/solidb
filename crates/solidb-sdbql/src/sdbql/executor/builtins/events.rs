//! Product analytics over an array of events: `FUNNEL` (how many actors
//! reach each step of a sequence, in order and in time) and `RETENTION`
//! (cohorts by first period, and how many of each come back in the next
//! ones).
//!
//! Both read events as `SESSIONIZE` does: objects, their time at a path
//! (`t`, `ts`, `time` or `at` by default; a number is milliseconds, text a
//! date), an event without a time left out. The actor is read at the `by`
//! path; an event without one is left out too.

use crate::error::{DbError, DbResult};
use crate::sdbql::executor::helpers::values_equal;
use chrono::{Datelike, NaiveDate};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Most steps a funnel takes.
const MAX_STEPS: usize = 64;
/// Most periods a retention table reports after the first.
const MAX_PERIODS: u64 = 366;

pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    match name {
        "FUNNEL" => funnel(args).map(Some),
        "RETENTION" => retention(args).map(Some),
        _ => Ok(None),
    }
}

fn err(text: String) -> DbError {
    DbError::ExecutionError(text)
}

/// The options object of `name`, its keys checked against `known`.
fn options<'a>(
    name: &str,
    v: Option<&'a Value>,
    known: &[&str],
) -> DbResult<Option<&'a Map<String, Value>>> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(o)) => {
            if let Some(key) = o.keys().find(|k| !known.contains(&k.as_str())) {
                return Err(err(format!(
                    "{name}: unknown option '{key}' (known: {})",
                    known.join(", ")
                )));
            }
            Ok(Some(o))
        }
        Some(_) => Err(err(format!(
            "{name}: options must be an object, like {{by: \"user_id\"}}"
        ))),
    }
}

/// An option that names a field (a path), absent or null being `None`.
fn text_option<'a>(
    name: &str,
    opts: Option<&'a Map<String, Value>>,
    key: &str,
) -> DbResult<Option<&'a str>> {
    match opts.and_then(|o| o.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.as_str())),
        Some(_) => Err(err(format!(
            "{name}: option '{key}' must be the name of a field, as text"
        ))),
    }
}

/// A step option, absent or null being `None`.
fn step_option<'a>(
    name: &str,
    opts: Option<&'a Map<String, Value>>,
    key: &str,
) -> DbResult<Option<Step<'a>>> {
    match opts.and_then(|o| o.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Step::parse(name, v).map(Some),
    }
}

/// One step of a funnel, or what selects the events of a retention table:
/// text is the event's type (the `field` option, `type` by default), an
/// object the fields an event must hold with those values.
enum Step<'a> {
    Type(&'a str),
    Fields(&'a Map<String, Value>),
}

impl<'a> Step<'a> {
    fn parse(name: &str, v: &'a Value) -> DbResult<Self> {
        match v {
            Value::String(s) => Ok(Self::Type(s)),
            Value::Object(o) => Ok(Self::Fields(o)),
            other => Err(err(format!(
                "{name}: a step is an event type (text) or an object of fields to match, not {}",
                super::misc::type_name(other)
            ))),
        }
    }

    fn matches(&self, event: &Value, field: &str) -> bool {
        match self {
            Self::Type(ty) => {
                super::misc::lookup_path(event, field).and_then(Value::as_str) == Some(*ty)
            }
            Self::Fields(fields) => fields.iter().all(|(path, want)| {
                super::misc::lookup_path(event, path).is_some_and(|got| values_equal(got, want))
            }),
        }
    }
}

/// An event with its time and its place in the input.
struct Timed<'a> {
    ms: i64,
    at: usize,
    event: &'a Value,
}

/// Where an event's time is looked for when no `time` option names it.
const TIME_FIELDS: [&str; 4] = ["t", "ts", "time", "at"];

/// The events of `events` that hold a time, in the order given. An event
/// without one is left out; when none of them has one the field is
/// misnamed, and that is an error rather than a table of zeros.
fn timed<'a>(name: &str, events: &'a [Value], path: Option<&str>) -> DbResult<Vec<Timed<'a>>> {
    let mut out = Vec::with_capacity(events.len());
    let mut objects = 0_usize;
    for (at, event) in events.iter().enumerate() {
        match event {
            Value::Null => continue,
            Value::Object(_) => objects += 1,
            other => {
                return Err(err(format!(
                    "{name}: event {at} is not an object but {}",
                    super::misc::type_name(other)
                )))
            }
        }
        // The first of the usual fields that holds something: `{t: null,
        // ts: 5}` is timed by `ts`.
        let raw = match path {
            Some(p) => super::misc::lookup_path(event, p).filter(|v| !v.is_null()),
            None => TIME_FIELDS
                .iter()
                .find_map(|k| event.get(*k).filter(|v| !v.is_null())),
        };
        let Some(raw) = raw else {
            continue;
        };
        let ms = match raw {
            Value::Number(n) => n
                .as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.floor() as i64)
                .unwrap_or(0),
            other => crate::sdbql::executor::utils::parse_datetime(other)
                .map_err(|_| {
                    err(format!(
                        "{name}: event {at} has a time that is neither milliseconds nor a date: \
                         {other}"
                    ))
                })?
                .timestamp_millis(),
        };
        out.push(Timed { ms, at, event });
    }
    if out.is_empty() && objects > 0 {
        return Err(err(match path {
            Some(path) => format!("{name}: no event has a time at '{path}'"),
            None => format!(
                "{name}: no event has a time at {}: name its field with the option 'time'",
                TIME_FIELDS.join(", ")
            ),
        }));
    }
    Ok(out)
}

/// The timed events of each actor, in time order (then input order), the
/// actors in the order they are first met. Without `by` every event is the
/// one actor's.
fn by_actor<'a>(events: Vec<Timed<'a>>, by: Option<&str>) -> Vec<Vec<Timed<'a>>> {
    let mut actors: Vec<Vec<Timed<'a>>> = Vec::new();
    match by {
        None => {
            if !events.is_empty() {
                actors.push(events);
            }
        }
        Some(path) => {
            let mut index: HashMap<String, usize> = HashMap::new();
            for e in events {
                let Some(key) = super::misc::lookup_path(e.event, path).filter(|k| !k.is_null())
                else {
                    continue;
                };
                // Text and numbers apart: the user "1" is not the user 1.
                let key = key.to_string();
                let slot = *index.entry(key).or_insert_with(|| {
                    actors.push(Vec::new());
                    actors.len() - 1
                });
                actors[slot].push(e);
            }
        }
    }
    for events in &mut actors {
        if !events.windows(2).all(|w| w[0].ms <= w[1].ms) {
            events.sort_by_key(|e| (e.ms, e.at));
        }
    }
    actors
}

fn ratio(part: u64, whole: u64) -> Value {
    if whole == 0 {
        Value::Null
    } else {
        super::stats::float_or_null(Some(part as f64 / whole as f64))
    }
}

/// `FUNNEL(events, steps, [window], [options])`: how many actors reach each
/// step, `[{step, index, count, rate, step_rate}]`.
///
/// An actor reaches step `k` when its events hold the first `k` steps in
/// order, all of them within `window` (an interval like `"7d"`, or
/// milliseconds; no limit when absent) of the event that matched the first
/// step. Any event of the first step may start the sequence; other events
/// in between are ignored. `rate` is the share of the actors of the first
/// step, `step_rate` of those of the step before. Options: `by` (the
/// actor's path; without it the events are one actor's), `time` (the time's
/// path), `field` (where a text step is read, `type` by default).
fn funnel(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "FUNNEL";
    if args.len() < 2 || args.len() > 4 {
        return Err(err(format!(
            "{NAME} requires 2-4 arguments: events, steps, [window (like '7d')], [options]"
        )));
    }
    let events = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::Array(a) => a,
        _ => return Err(err(format!("{NAME}: expects an array of events"))),
    };
    let steps_given = match &args[1] {
        Value::Array(s) if !s.is_empty() && s.len() <= MAX_STEPS => s,
        _ => {
            return Err(err(format!(
                "{NAME}: steps must be an array of 1 to {MAX_STEPS} steps, like [\"visit\", \
                 \"signup\"]"
            )))
        }
    };
    let steps = steps_given
        .iter()
        .map(|s| Step::parse(NAME, s))
        .collect::<DbResult<Vec<_>>>()?;
    let window = match args.get(2) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(super::timeseries::parse_interval_ms(s)?),
        Some(v) => Some(super::array::as_int(v).filter(|w| *w >= 0).ok_or_else(|| {
            err(format!(
                "{NAME}: the window is an interval like '7d' or milliseconds >= 0"
            ))
        })?),
    };
    let opts = options(NAME, args.get(3), &["by", "time", "field"])?;
    let by = text_option(NAME, opts, "by")?;
    let field = text_option(NAME, opts, "field")?.unwrap_or("type");
    let actors = by_actor(timed(NAME, events, text_option(NAME, opts, "time")?)?, by);

    // reached[k]: actors whose sequence got at least to step k + 1.
    let mut reached = vec![0u64; steps.len()];
    // starts[k]: the time of the first-step event of the latest sequence
    // that got to step k + 1 (the latest leaves the most of the window).
    let mut starts: Vec<Option<i64>> = vec![None; steps.len()];
    for events in &actors {
        starts.fill(None);
        for e in events {
            // From the last step down: one event moves a sequence by one
            // step, even when two steps in a row match it.
            for k in (0..steps.len()).rev() {
                if !steps[k].matches(e.event, field) {
                    continue;
                }
                if k == 0 {
                    starts[0] = Some(e.ms);
                } else if let Some(start) = starts[k - 1] {
                    if window.is_none_or(|w| e.ms - start <= w) {
                        starts[k] = Some(start);
                    }
                }
            }
        }
        let level = starts
            .iter()
            .rposition(Option::is_some)
            .map_or(0, |k| k + 1);
        for count in &mut reached[..level] {
            *count += 1;
        }
    }

    Ok(Value::Array(
        steps_given
            .iter()
            .enumerate()
            .map(|(k, step)| {
                json!({
                    "step": step,
                    "index": k + 1,
                    "count": reached[k],
                    "rate": ratio(reached[k], reached[0]),
                    "step_rate": ratio(reached[k], reached[k.saturating_sub(1)]),
                })
            })
            .collect(),
    ))
}

/// The calendar unit a retention table is cut in.
#[derive(Clone, Copy)]
enum Period {
    Day,
    Week,
    Month,
}

impl Period {
    fn parse(name: &str, v: &Value) -> DbResult<Self> {
        let unit = v.as_str().map(str::to_ascii_lowercase);
        match unit.as_deref() {
            Some("day" | "days") => Ok(Self::Day),
            Some("week" | "weeks") => Ok(Self::Week),
            Some("month" | "months") => Ok(Self::Month),
            _ => Err(err(format!(
                "{name}: the period is \"day\", \"week\" or \"month\""
            ))),
        }
    }

    /// The number of the period `day` falls in: consecutive periods have
    /// consecutive numbers. Weeks start on Monday.
    fn index(self, day: NaiveDate) -> i64 {
        match self {
            Self::Day => i64::from(day.num_days_from_ce()),
            // Day 1 of the calendar (0001-01-01) is a Monday.
            Self::Week => i64::from(day.num_days_from_ce() - 1).div_euclid(7),
            Self::Month => i64::from(day.year()) * 12 + i64::from(day.month0()),
        }
    }

    /// The first day of period `index`.
    fn start(self, index: i64) -> Option<NaiveDate> {
        match self {
            Self::Day => NaiveDate::from_num_days_from_ce_opt(i32::try_from(index).ok()?),
            Self::Week => NaiveDate::from_num_days_from_ce_opt(i32::try_from(index * 7 + 1).ok()?),
            Self::Month => NaiveDate::from_ymd_opt(
                i32::try_from(index.div_euclid(12)).ok()?,
                u32::try_from(index.rem_euclid(12)).ok()? + 1,
                1,
            ),
        }
    }
}

/// `RETENTION(events, period, options)`: the actors grouped by the period
/// (`"day"`, `"week"`, `"month"`) of their first event, and how many of
/// each cohort are active in that period and in each of the next ones:
/// `[{cohort, size, retained, rates}]`, the cohorts in time order, `cohort`
/// the first day of its period (`"2026-11-02"`), `retained[k]` the actors
/// active `k` periods later and `rates[k]` their share of the cohort.
///
/// A cohort is reported up to the last period the events reach, `periods`
/// (12 by default) at most. Options: `by` (the actor's path, required),
/// `time` (the time's path), `timezone` (the calendar the periods are cut
/// in, UTC by default), `first` (the step that starts an actor's cohort —
/// its first event by default), `returning` (the step that counts as
/// activity — any event by default), `field` (where a text step is read,
/// `type` by default).
fn retention(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "RETENTION";
    if args.len() != 3 {
        return Err(err(format!(
            "{NAME} requires 3 arguments: events, period (\"day\", \"week\", \"month\"), \
             options ({{by: \"user_id\"}} at least)"
        )));
    }
    let events = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::Array(a) => a,
        _ => return Err(err(format!("{NAME}: expects an array of events"))),
    };
    let period = Period::parse(NAME, &args[1])?;
    let opts = options(
        NAME,
        args.get(2),
        &[
            "by",
            "time",
            "timezone",
            "first",
            "returning",
            "field",
            "periods",
        ],
    )?;
    let Some(by) = text_option(NAME, opts, "by")? else {
        return Err(err(format!(
            "{NAME}: the option 'by' (the actor's path, like \"user_id\") is required"
        )));
    };
    let field = text_option(NAME, opts, "field")?.unwrap_or("type");
    let tz: chrono_tz::Tz = match opts.and_then(|o| o.get("timezone")) {
        None | Some(Value::Null) => chrono_tz::UTC,
        Some(Value::String(tz)) => tz
            .parse()
            .map_err(|_| err(format!("{NAME}: unknown timezone '{tz}'")))?,
        Some(_) => {
            return Err(err(format!(
                "{NAME}: option 'timezone' is the name of a time zone, as text (\"Europe/Paris\")"
            )))
        }
    };
    let periods = match opts.and_then(|o| o.get("periods")) {
        None | Some(Value::Null) => 12,
        Some(v) => super::array::as_count(v)
            .filter(|n| (1..=MAX_PERIODS).contains(n))
            .ok_or_else(|| {
                err(format!(
                    "{NAME}: option 'periods' must be an integer from 1 to {MAX_PERIODS}"
                ))
            })?,
    } as i64;
    let first = step_option(NAME, opts, "first")?;
    let returning = step_option(NAME, opts, "returning")?;

    let actors = by_actor(
        timed(NAME, events, text_option(NAME, opts, "time")?)?,
        Some(by),
    );
    let index_of = |ms: i64| -> DbResult<i64> {
        let day = chrono::DateTime::from_timestamp_millis(ms)
            .ok_or_else(|| err(format!("{NAME}: {ms} is not a time")))?
            .with_timezone(&tz)
            .date_naive();
        Ok(period.index(day))
    };

    // The last period any event reaches: later ones are not known yet.
    let mut horizon = i64::MIN;
    // Per cohort: its size, and the actors active k periods later.
    let mut cohorts: std::collections::BTreeMap<i64, (u64, Vec<u64>)> =
        std::collections::BTreeMap::new();
    let mut active = Vec::new();
    for events in &actors {
        let mut cohort = None;
        active.clear();
        for e in events {
            let at = index_of(e.ms)?;
            horizon = horizon.max(at);
            if cohort.is_none() && first.as_ref().is_none_or(|s| s.matches(e.event, field)) {
                cohort = Some(at);
            }
            let Some(start) = cohort else {
                continue;
            };
            let later = at - start;
            if later <= periods && returning.as_ref().is_none_or(|s| s.matches(e.event, field)) {
                active.push(later as usize);
            }
        }
        let Some(start) = cohort else {
            continue;
        };
        let (size, retained) = cohorts
            .entry(start)
            .or_insert_with(|| (0, vec![0; periods as usize + 1]));
        *size += 1;
        active.sort_unstable();
        active.dedup();
        for k in &active {
            retained[*k] += 1;
        }
    }

    let mut out = Vec::with_capacity(cohorts.len());
    for (start, (size, mut retained)) in cohorts {
        retained.truncate((horizon - start).clamp(0, periods) as usize + 1);
        let rates: Vec<Value> = retained.iter().map(|n| ratio(*n, size)).collect();
        let label = period
            .start(start)
            .map(|d| d.format("%Y-%m-%d").to_string())
            .ok_or_else(|| err(format!("{NAME}: a date is out of range")))?;
        out.push(json!({
            "cohort": label,
            "size": size,
            "retained": retained,
            "rates": rates,
        }));
    }
    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args).unwrap().unwrap()
    }

    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 24 * HOUR;

    fn ev(user: &str, ty: &str, t: i64) -> Value {
        json!({"user": user, "type": ty, "t": t})
    }

    fn counts(v: &Value) -> Vec<u64> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|s| s["count"].as_u64().unwrap())
            .collect()
    }

    #[test]
    fn funnel_counts_actors_step_by_step() {
        let events = json!([
            ev("a", "visit", 0),
            ev("a", "signup", HOUR),
            ev("a", "purchase", 2 * HOUR),
            ev("b", "visit", 0),
            ev("b", "signup", HOUR),
            ev("c", "visit", 0),
            // d never visited: a signup alone starts nothing.
            ev("d", "signup", 0),
            ev("d", "purchase", HOUR),
        ]);
        let out = call(
            "FUNNEL",
            &[
                events,
                json!(["visit", "signup", "purchase"]),
                Value::Null,
                json!({"by": "user"}),
            ],
        );
        assert_eq!(counts(&out), vec![3, 2, 1]);
        assert_eq!(out[0]["step"], json!("visit"));
        assert_eq!(out[0]["index"], json!(1));
        assert_eq!(out[0]["rate"], json!(1.0));
        assert_eq!(out[0]["step_rate"], json!(1.0));
        assert_eq!(out[2]["rate"].as_f64().unwrap(), 1.0 / 3.0);
        assert_eq!(out[2]["step_rate"], json!(0.5));
    }

    #[test]
    fn funnel_window_runs_from_the_first_step() {
        // Signup 3 hours after the visit: outside a 2-hour window…
        let late = json!([ev("a", "visit", 0), ev("a", "signup", 3 * HOUR)]);
        let steps = json!(["visit", "signup"]);
        let opts = json!({"by": "user"});
        assert_eq!(
            counts(&call(
                "FUNNEL",
                &[late.clone(), steps.clone(), json!("2h"), opts.clone()]
            )),
            vec![1, 0]
        );
        assert_eq!(
            counts(&call(
                "FUNNEL",
                &[late, steps.clone(), json!(4 * HOUR), opts.clone()]
            )),
            vec![1, 1]
        );
        // …but a second visit restarts it.
        let again = json!([
            ev("a", "visit", 0),
            ev("a", "visit", 2 * HOUR),
            ev("a", "signup", 3 * HOUR),
        ]);
        assert_eq!(
            counts(&call("FUNNEL", &[again, steps, json!("2h"), opts])),
            vec![1, 1]
        );
    }

    #[test]
    fn funnel_wants_the_order_and_reads_unsorted_events() {
        let steps = json!(["visit", "signup"]);
        let opts = json!({"by": "user"});
        // Signup before the visit: not a conversion.
        let backwards = json!([ev("a", "signup", 0), ev("a", "visit", HOUR)]);
        assert_eq!(
            counts(&call(
                "FUNNEL",
                &[backwards, steps.clone(), Value::Null, opts.clone()]
            )),
            vec![1, 0]
        );
        // The same events given out of order are sorted by time first.
        let shuffled = json!([ev("a", "signup", HOUR), ev("a", "visit", 0)]);
        assert_eq!(
            counts(&call("FUNNEL", &[shuffled, steps, Value::Null, opts])),
            vec![1, 1]
        );
    }

    #[test]
    fn funnel_repeated_step_needs_two_events() {
        let steps = json!(["view", "view"]);
        let once = json!([ev("a", "view", 0)]);
        let twice = json!([ev("a", "view", 0), ev("a", "view", 1)]);
        assert_eq!(counts(&call("FUNNEL", &[once, steps.clone()])), vec![1, 0]);
        assert_eq!(counts(&call("FUNNEL", &[twice, steps])), vec![1, 1]);
    }

    #[test]
    fn funnel_steps_as_fields_and_paths() {
        let events = json!([
            {"u": 1, "at": "2026-11-02T10:00:00Z", "name": "open", "props": {"plan": "free"}},
            {"u": 1, "at": "2026-11-02T11:00:00Z", "name": "pay", "props": {"plan": "pro"}},
            {"u": 2, "at": "2026-11-02T10:00:00Z", "name": "open", "props": {"plan": "free"}},
            {"u": 2, "at": "2026-11-02T11:00:00Z", "name": "pay", "props": {"plan": "free"}},
            // No actor, no time: left out.
            {"at": "2026-11-02T10:00:00Z", "name": "open"},
            {"u": 3, "name": "open"},
        ]);
        let out = call(
            "FUNNEL",
            &[
                events,
                json!(["open", {"name": "pay", "props.plan": "pro"}]),
                json!("1d"),
                json!({"by": "u", "field": "name"}),
            ],
        );
        assert_eq!(counts(&out), vec![2, 1]);
        assert_eq!(out[1]["step"], json!({"name": "pay", "props.plan": "pro"}));
    }

    #[test]
    fn funnel_without_actors_and_errors() {
        let out = call("FUNNEL", &[json!([]), json!(["a", "b"])]);
        assert_eq!(counts(&out), vec![0, 0]);
        assert_eq!(out[0]["rate"], Value::Null);
        assert_eq!(call("FUNNEL", &[Value::Null, json!(["a"])]), Value::Null);
        assert!(evaluate("FUNNEL", &[json!([])]).is_err());
        assert!(evaluate("FUNNEL", &[json!([]), json!([])]).is_err());
        assert!(evaluate("FUNNEL", &[json!([]), json!([1])]).is_err());
        assert!(evaluate("FUNNEL", &[json!([1]), json!(["a"])]).is_err());
        assert!(evaluate("FUNNEL", &[json!([]), json!(["a"]), json!("soon")]).is_err());
        assert!(evaluate(
            "FUNNEL",
            &[json!([]), json!(["a"]), Value::Null, json!({"per": "u"})]
        )
        .is_err());
        assert!(evaluate(
            "FUNNEL",
            &[
                json!([{"t": "not a date", "type": "a"}]),
                json!(["a"]),
                Value::Null,
            ]
        )
        .is_err());
        // Events with no time anywhere: the field is misnamed, which is
        // said rather than answered with zeros.
        let untimed = json!([{"type": "a", "when": 5}, {"type": "b", "when": 9}]);
        let why = |args: &[Value]| evaluate("FUNNEL", args).unwrap_err().to_string();
        let said = why(&[untimed.clone(), json!(["a", "b"])]);
        assert!(
            said.contains("no event has a time at t, ts, time, at"),
            "{said}"
        );
        let said = why(&[
            untimed.clone(),
            json!(["a", "b"]),
            Value::Null,
            json!({"time": "at"}),
        ]);
        assert!(said.contains("no event has a time at 'at'"), "{said}");
        // Named, it is read; and a usual field that is null does not hide
        // the next one.
        let named = json!({"time": "when"});
        let out = call("FUNNEL", &[untimed, json!(["a", "b"]), Value::Null, named]);
        assert_eq!(counts(&out), vec![1, 1]);
        let out = call(
            "FUNNEL",
            &[json!([{"type": "a", "t": null, "ts": 5}]), json!(["a"])],
        );
        assert_eq!(counts(&out), vec![1]);
        let said = why(&[json!([]), json!(["a"]), Value::Null, json!({"by": ""})]);
        assert!(
            said.contains("option 'by' must be the name of a field"),
            "{said}"
        );
        // A window in milliseconds may be a whole float (`ROUND(x)`).
        let events = json!([ev("u", "a", 0), ev("u", "b", 500)]);
        let out = call(
            "FUNNEL",
            &[events.clone(), json!(["a", "b"]), json!(1000.0)],
        );
        assert_eq!(counts(&out), vec![1, 1]);
        assert!(evaluate("FUNNEL", &[events, json!(["a", "b"]), json!(1000.5)]).is_err());
    }

    /// Monday 2026-11-02 00:00 UTC.
    const MONDAY: i64 = 1_793_577_600_000;

    #[test]
    fn retention_by_week() {
        assert_eq!(
            chrono::DateTime::from_timestamp_millis(MONDAY)
                .unwrap()
                .to_rfc3339(),
            "2026-11-02T00:00:00+00:00"
        );
        let events = json!([
            // a: weeks 0, 1 and 2.
            ev("a", "open", MONDAY),
            ev("a", "open", MONDAY + 8 * DAY),
            ev("a", "open", MONDAY + 15 * DAY),
            // b: week 0 (twice) and week 2.
            ev("b", "open", MONDAY + DAY),
            ev("b", "open", MONDAY + 2 * DAY),
            ev("b", "open", MONDAY + 14 * DAY),
            // c: arrives in week 1, back in week 2.
            ev("c", "open", MONDAY + 7 * DAY),
            ev("c", "open", MONDAY + 20 * DAY),
        ]);
        let out = call("RETENTION", &[events, json!("week"), json!({"by": "user"})]);
        assert_eq!(
            out,
            json!([
                {"cohort": "2026-11-02", "size": 2, "retained": [2, 1, 2], "rates": [1.0, 0.5, 1.0]},
                {"cohort": "2026-11-09", "size": 1, "retained": [1, 1], "rates": [1.0, 1.0]},
            ])
        );
    }

    #[test]
    fn retention_by_day_month_and_timezone() {
        let events = json!([
            ev("a", "open", MONDAY),
            ev("a", "open", MONDAY + DAY),
            ev("b", "open", MONDAY + 30 * DAY),
        ]);
        let by = json!({"by": "user"});
        let days = call(
            "RETENTION",
            &[
                events.clone(),
                json!("day"),
                json!({"by": "user", "periods": 2}),
            ],
        );
        assert_eq!(days[0]["cohort"], json!("2026-11-02"));
        assert_eq!(days[0]["retained"], json!([1, 1, 0]));
        assert_eq!(days[1]["cohort"], json!("2026-12-02"));
        assert_eq!(days[1]["retained"], json!([1]));
        let months = call("RETENTION", &[events.clone(), json!("month"), by]);
        assert_eq!(
            months,
            json!([
                {"cohort": "2026-11-01", "size": 1, "retained": [1, 0], "rates": [1.0, 0.0]},
                {"cohort": "2026-12-01", "size": 1, "retained": [1], "rates": [1.0]},
            ])
        );
        // Midnight UTC on Monday is still Sunday in New York: another week.
        let ny = call(
            "RETENTION",
            &[
                events,
                json!("week"),
                json!({"by": "user", "timezone": "America/New_York"}),
            ],
        );
        assert_eq!(ny[0]["cohort"], json!("2026-10-26"));
        assert_eq!(
            ny[0]["retained"].as_array().unwrap()[..2],
            [json!(1), json!(1)]
        );
    }

    #[test]
    fn retention_first_and_returning_steps() {
        let events = json!([
            ev("a", "visit", MONDAY - 7 * DAY),
            ev("a", "signup", MONDAY),
            ev("a", "visit", MONDAY + DAY),
            ev("a", "purchase", MONDAY + 7 * DAY),
            ev("b", "signup", MONDAY),
            ev("b", "visit", MONDAY + 7 * DAY),
            // c never signed up: in no cohort.
            ev("c", "visit", MONDAY),
            ev("c", "purchase", MONDAY + 7 * DAY),
        ]);
        let out = call(
            "RETENTION",
            &[
                events,
                json!("week"),
                json!({"by": "user", "first": "signup", "returning": "purchase"}),
            ],
        );
        assert_eq!(
            out,
            json!([
                {"cohort": "2026-11-02", "size": 2, "retained": [0, 1], "rates": [0.0, 0.5]},
            ])
        );
    }

    #[test]
    fn retention_errors() {
        let by = json!({"by": "user"});
        assert_eq!(
            call("RETENTION", &[Value::Null, json!("week"), by.clone()]),
            Value::Null
        );
        assert_eq!(
            call("RETENTION", &[json!([]), json!("week"), by.clone()]),
            json!([])
        );
        assert!(evaluate("RETENTION", &[json!([]), json!("week")]).is_err());
        assert!(evaluate("RETENTION", &[json!([]), json!("week"), json!({})]).is_err());
        assert!(evaluate("RETENTION", &[json!([]), json!("7d"), by.clone()]).is_err());
        assert!(evaluate(
            "RETENTION",
            &[json!([]), json!("week"), json!({"by": "u", "periods": 0})]
        )
        .is_err());
        assert!(evaluate(
            "RETENTION",
            &[
                json!([]),
                json!("week"),
                json!({"by": "u", "timezone": "Mars/Base"})
            ]
        )
        .is_err());
        assert!(evaluate("RETENTION", &[json!({}), json!("week"), by]).is_err());
    }
}
