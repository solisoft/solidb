//! Per-group distributions. No input documents or expanded daily rows are retained.
use super::{datum::Datum, exact_sum::ExactSum};
use crate::error::{DbError, DbResult};
use chrono::{Datelike, Duration, NaiveDate};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy)]
pub(super) enum Period {
    Week,
    Months(u32),
}

impl Period {
    pub fn parse(v: &Value) -> DbResult<Self> {
        match v.as_str() {
            Some("week") => Ok(Self::Week),
            Some("month") => Ok(Self::Months(1)),
            Some("quarter") => Ok(Self::Months(3)),
            Some("semester") => Ok(Self::Months(6)),
            Some("year") => Ok(Self::Months(12)),
            _ => Err(DbError::ExecutionError(
                "SPREAD_SUM expects week, month, quarter, semester or year".into(),
            )),
        }
    }

    fn bounds(self, d: NaiveDate) -> (NaiveDate, NaiveDate) {
        match self {
            Self::Week => {
                let first = d - Duration::days(d.weekday().num_days_from_monday().into());
                (first, first + Duration::weeks(1))
            }
            Self::Months(n) => {
                let first = NaiveDate::from_ymd_opt(d.year(), d.month0() / n * n + 1, 1).unwrap();
                (
                    first,
                    first.checked_add_months(chrono::Months::new(n)).unwrap(),
                )
            }
        }
    }
}

#[derive(Clone)]
pub(super) enum Distribution {
    Facet(HashMap<String, u64>),
    Spread(Spread, HashMap<(NaiveDate, usize), ExactSum>),
}

#[derive(Clone)]
pub(super) struct Spread {
    unit: Period,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    swap: bool,
    fields: Vec<String>,
}

impl Spread {
    pub fn new(options: &[Value], fields: Vec<String>) -> DbResult<Self> {
        let unit = Period::parse(options.first().unwrap_or(&Value::Null))?;
        let from = options.get(1).map(date).transpose()?.flatten();
        let to = options.get(2).map(date).transpose()?.flatten();
        if from.zip(to).is_some_and(|(a, b)| a > b) {
            return Err(DbError::ExecutionError(
                "SPREAD_SUM window ends before it starts".into(),
            ));
        }
        let swap = match options.get(3) {
            None => false,
            Some(v) if v.as_str() == Some("swap") => true,
            _ => {
                return Err(DbError::ExecutionError(
                    "SPREAD_SUM expects 'swap' for reversed dates".into(),
                ))
            }
        };
        Ok(Self {
            unit,
            from,
            to,
            swap,
            fields,
        })
    }
}

fn date(v: &Value) -> DbResult<Option<NaiveDate>> {
    if v.is_null() || v.as_str() == Some("") {
        return Ok(None);
    }
    v.as_str()
        .filter(|s| {
            s.len() == 10
                && s.bytes().enumerate().all(|(i, b)| {
                    if i == 4 || i == 7 {
                        b == b'-'
                    } else {
                        b.is_ascii_digit()
                    }
                })
        })
        .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        .map(Some)
        .ok_or_else(|| DbError::ExecutionError("SPREAD_SUM expects YYYY-MM-DD dates".into()))
}

fn facet_key(v: &Value) -> DbResult<Option<std::borrow::Cow<'_, str>>> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.as_str().into())),
        Value::Number(_) | Value::Bool(_) => Ok(Some(v.to_string().into())),
        _ => Err(DbError::ExecutionError(
            "FACET expects scalars or a flat array".into(),
        )),
    }
}

impl Distribution {
    pub fn push(&mut self, value: Datum<'_>, limit: usize) -> DbResult<usize> {
        match self {
            Self::Facet(counts) => {
                let before = counts.len();
                let mut add = |key: &str| -> DbResult<()> {
                    if let Some(n) = counts.get_mut(key) {
                        *n += 1;
                    } else {
                        if counts.len() >= limit {
                            return Err(DbError::ExecutionError(
                                "FACET exceeded the intermediate row limit".into(),
                            ));
                        }
                        counts.insert(key.to_owned(), 1);
                    }
                    Ok(())
                };
                if let Datum::Str(s) = value {
                    add(s)?
                } else {
                    let v = value.into_value();
                    if let Value::Array(values) = &v {
                        let mut seen = HashSet::new();
                        for v in values {
                            if let Some(k) = facet_key(v)? {
                                if seen.insert(k.clone()) {
                                    add(&k)?
                                }
                            }
                        }
                    } else if let Some(k) = facet_key(&v)? {
                        add(&k)?
                    }
                }
                Ok(counts.len() - before)
            }
            Self::Spread(spec, sums) => {
                let Value::Array(args) = value.into_value() else {
                    return Ok(0);
                };
                let [a, b, amount] = args.as_slice() else {
                    return Ok(0);
                };
                let scalar = amount.as_f64();
                if scalar.is_none() && !spec.fields.iter().any(|name| amount[name].is_number()) {
                    return Ok(0);
                }
                let (a, b) = (date(a)?, date(b)?);
                let Some(mut day) = a.or(b) else { return Ok(0) };
                let mut last = b.unwrap_or(day);
                if day > last {
                    if !spec.swap {
                        return Err(DbError::ExecutionError(
                            "SPREAD_SUM end precedes start".into(),
                        ));
                    }
                    std::mem::swap(&mut day, &mut last);
                }
                // Clip only the visited range. Prorate against the original
                // inclusive interval even when the window covers a single day.
                let days = (last - day).num_days() as f64 + 1.;
                day = day.max(spec.from.unwrap_or(day));
                let end = last.min(spec.to.unwrap_or(last)) + Duration::days(1);
                let before = sums.len();
                while day < end {
                    let (key, next) = spec.unit.bounds(day);
                    let stop = next.min(end);
                    let fraction = (stop - day).num_days() as f64 / days;
                    let mut add = |i: usize, n: f64| -> DbResult<()> {
                        if sums.len() >= limit && !sums.contains_key(&(key, i)) {
                            return Err(DbError::ExecutionError(
                                "SPREAD_SUM exceeded the intermediate row limit".into(),
                            ));
                        }
                        sums.entry((key, i)).or_default().add(n * fraction);
                        Ok(())
                    };
                    if let Some(n) = scalar {
                        add(0, n)?
                    } else {
                        for (i, name) in spec.fields.iter().enumerate() {
                            if let Some(n) = amount[name].as_f64() {
                                add(i, n)?
                            }
                        }
                    }
                    day = stop;
                }
                Ok(sums.len() - before)
            }
        }
    }
    pub fn merge(&mut self, other: Self) -> usize {
        match (self, other) {
            (Self::Facet(a), Self::Facet(b)) => {
                let n = a.len() + b.len();
                for (k, v) in b {
                    *a.entry(k).or_default() += v;
                }
                n - a.len()
            }
            (Self::Spread(_, a), Self::Spread(_, b)) => {
                let n = a.len() + b.len();
                for (k, v) in b {
                    a.entry(k).or_default().merge(&v);
                }
                n - a.len()
            }
            _ => unreachable!("same aggregate at every partition"),
        }
    }
    pub fn finish(self) -> Value {
        Value::Object(match self {
            Self::Facet(m) => m.into_iter().map(|(k, n)| (k, n.into())).collect(),
            Self::Spread(spec, m) => {
                let mut output = serde_json::Map::new();
                for ((date, i), sum) in m {
                    let value = Value::from(sum.value());
                    if spec.fields.is_empty() {
                        output.insert(date.to_string(), value);
                    } else {
                        output.entry(date.to_string()).or_insert(Value::Null)[&spec.fields[i]] =
                            value;
                    }
                }
                output
            }
        })
    }
}
