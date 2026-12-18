//! Scalar analytics over arrays. Keep pivot keys typed and column names explicit.
use super::super::{
    exact_sum::ExactSum,
    helpers::{get_field_ref, hash_value, values_equal},
};
use crate::error::{DbError, DbResult};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

fn error(msg: &str) -> DbError {
    DbError::ExecutionError(msg.into())
}
// Limit the extra copies produced by a sparse input with a large fill or key.
fn copy_cost(v: &Value) -> usize {
    std::mem::size_of::<Value>()
        + match v {
            Value::Array(a) => a.iter().map(copy_cost).sum(),
            Value::Object(o) => o.iter().map(|(k, v)| k.len() + copy_cost(v)).sum(),
            Value::String(s) => s.len(),
            _ => 0usize,
        }
}
fn number(v: &Value) -> DbResult<f64> {
    v.as_f64().ok_or_else(|| error("Expected a numeric value"))
}

pub(super) fn evaluate(name: &str, args: &[Value]) -> DbResult<Value> {
    match (name, args) {
        ("PIVOT", [Value::Array(rows), Value::String(r), Value::String(c), Value::String(v)]) => {
            pivot(rows, r, c, Some(v))
        }
        ("CROSS_TAB", [Value::Array(rows), Value::String(r), Value::String(c)]) => {
            pivot(rows, r, c, None)
        }
        ("UNPIVOT", [Value::Array(rows)]) => {
            let mut bytes = 0usize;
            let mut out = Vec::new();
            for row in rows {
                let (Some(key), Some(values)) =
                    (row.get("key"), row.get("values").and_then(Value::as_object))
                else {
                    return Err(error("UNPIVOT expects rows with key and values"));
                };
                bytes = bytes.saturating_add(values.len().saturating_mul(copy_cost(key)));
                if bytes > 32 * 1024 * 1024 {
                    return Err(error("UNPIVOT exceeds the repeated key limit"));
                }
                for (column, value) in values {
                    out.push(json!({"key":key,"column":column,"value":value}));
                }
            }
            Ok(out.into())
        }
        ("MOVING_SUM", [Value::Array(values), width]) => {
            let w = width
                .as_u64()
                .and_then(|w| usize::try_from(w).ok())
                .filter(|w| *w > 0)
                .ok_or_else(|| error("MOVING_SUM expects a positive integer window"))?;
            let mut sum = ExactSum::default();
            let mut count = 0usize;
            let mut out = Vec::with_capacity(values.len());
            for (i, v) in values.iter().enumerate() {
                if i >= w && !values[i - w].is_null() {
                    sum.add(-number(&values[i - w])?);
                    count -= 1;
                }
                if !v.is_null() {
                    sum.add(number(v)?);
                    count += 1;
                }
                out.push(if count == 0 {
                    Value::Null
                } else {
                    sum.value().into()
                });
            }
            Ok(out.into())
        }
        ("WEIGHTED_PERCENTILE", [Value::Array(v), Value::Array(w), p]) if v.len() == w.len() => {
            let p = number(p)?;
            if !(0.0..=100.0).contains(&p) {
                return Err(error("Percentile must be in 0..100"));
            }
            let mut pairs = Vec::new();
            let mut total = ExactSum::default();
            for (x, y) in v.iter().zip(w) {
                let (x, y) = (number(x)?, number(y)?);
                if y < 0.0 {
                    return Err(error("Weights cannot be negative"));
                }
                if y > 0.0 {
                    pairs.push((x, y));
                    total.add(y);
                }
            }
            if !total.value().is_finite() {
                return Err(error("Weight sum overflow"));
            }
            pairs.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            // Multiply before dividing to keep exact frequency boundaries
            // such as seven out of a hundred on the lower observation.
            let product = total.value() * p;
            let threshold = if product.is_finite() {
                product / 100.0
            } else {
                total.value() * (p / 100.0)
            };
            let mut running = ExactSum::default();
            for &(x, y) in &pairs {
                running.add(y);
                if p < 100.0 && running.value() >= threshold {
                    return Ok(x.into());
                }
            }
            Ok(pairs.last().map(|p| Value::from(p.0)).unwrap_or_default())
        }
        ("GAP_FILL", [Value::Array(points), interval, fill @ ..]) if fill.len() <= 1 => {
            let step = match interval {
                Value::String(s) => super::timeseries::parse_interval_ms(s)?,
                _ => interval.as_i64().unwrap_or_default(),
            };
            if step <= 0 {
                return Err(error("GAP_FILL expects a positive interval"));
            }
            let mut sorted = Vec::with_capacity(points.len());
            for point in points {
                let (Some(t), Some(v)) = (point["t"].as_i64(), point.get("v")) else {
                    return Err(error("GAP_FILL expects {t: integer, v: value}"));
                };
                sorted.push((t, v));
            }
            sorted.sort_unstable_by_key(|p| p.0);
            let mut out = Vec::new();
            let mut last = None::<i64>;
            let mut generated = 0;
            let cost = fill.first().map_or(0, copy_cost);
            for (t, v) in sorted {
                if let Some(prev) = last {
                    let delta = t.abs_diff(prev);
                    if delta == 0 || !delta.is_multiple_of(step as u64) {
                        return Err(error(
                            "GAP_FILL expects distinct timestamps aligned to one interval",
                        ));
                    }
                    let gaps = delta / step as u64 - 1;
                    if gaps >= (100_000 - out.len()) as u64 {
                        return Err(error("GAP_FILL exceeds 100000 points"));
                    }
                    generated += gaps as usize;
                    if cost.saturating_mul(generated) > 32 * 1024 * 1024 {
                        return Err(error("GAP_FILL exceeds the repeated fill limit"));
                    }
                    let mut at = prev;
                    for _ in 0..gaps {
                        at += step;
                        out.push(json!({"t":at,"v":fill.first()}));
                    }
                }
                out.push(json!({"t":t,"v":v}));
                last = Some(t);
            }
            Ok(out.into())
        }
        _ => Err(error(&format!("{name}: invalid argument types or count"))),
    }
}

fn pivot(rows: &[Value], row: &str, col: &str, value: Option<&str>) -> DbResult<Value> {
    let mut groups: Vec<(&Value, BTreeMap<&str, ExactSum>)> = Vec::new();
    let mut buckets: HashMap<u64, Vec<usize>> = HashMap::new();
    for doc in rows {
        let key = get_field_ref(doc, row).ok_or_else(|| error("Missing pivot row key"))?;
        let column = get_field_ref(doc, col)
            .and_then(Value::as_str)
            .ok_or_else(|| error("Pivot columns must be strings"))?;
        let ids = buckets.entry(hash_value(key)).or_default();
        let id = ids
            .iter()
            .copied()
            .find(|&i| values_equal(groups[i].0, key))
            .unwrap_or_else(|| {
                let i = groups.len();
                groups.push((key, BTreeMap::new()));
                ids.push(i);
                i
            });
        let cell = groups[id].1.entry(column).or_default();
        if let Some(field) = value {
            let Some(Value::Number(n)) = get_field_ref(doc, field) else {
                return Err(error("PIVOT expects numeric cell values"));
            };
            cell.add_number(n)
        } else {
            cell.add_i64(1)
        }
    }
    Ok(Value::Array(
        groups
            .into_iter()
            .map(|(key, cells)| {
                let values = Value::Object(
                    cells
                        .into_iter()
                        .map(|(k, s)| {
                            (
                                k.to_owned(),
                                s.integer().unwrap_or_else(|| s.value().into()),
                            )
                        })
                        .collect(),
                );
                json!({"key":key,"values":values})
            })
            .collect(),
    ))
}
