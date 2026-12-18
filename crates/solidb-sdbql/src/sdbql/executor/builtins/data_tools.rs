//! Strict conversions, JSON edits and keyed array comparisons.
use super::super::helpers::{compare_values, get_field_ref, hash_value, values_equal};
use crate::error::{DbError, DbResult};
use serde_json::{json, Value};
use std::collections::HashMap;

fn bad(msg: &str) -> DbError {
    DbError::ExecutionError(msg.into())
}

pub(super) fn evaluate(name: &str, args: &[Value]) -> DbResult<Value> {
    match (name, args) {
        ("TRY_CAST", [v, Value::String(kind), fallback @ ..]) if fallback.len() <= 1 => {
            let text = v.as_str().map(str::trim);
            let result = match kind.to_ascii_lowercase().as_str() {
                "int" | "integer" => match v {
                    Value::Number(n) if n.is_i64() || n.is_u64() => Some(v.clone()),
                    Value::Number(n) => n
                        .as_f64()
                        .filter(|x| x.fract() == 0. && x.abs() < 9007199254740992.)
                        .map(|n| Value::from(n as i64)),
                    _ => text.and_then(|s| {
                        s.parse::<i64>()
                            .map(Value::from)
                            .or_else(|_| s.parse::<u64>().map(Value::from))
                            .ok()
                    }),
                },
                "number" | "float" => {
                    if v.is_number() {
                        Some(v.clone())
                    } else {
                        text.and_then(|s| s.parse::<serde_json::Number>().ok())
                            .map(Value::Number)
                    }
                }
                "boolean" | "bool" => match v {
                    Value::Bool(_) => Some(v.clone()),
                    _ => match text.map(str::to_ascii_lowercase).as_deref() {
                        Some("true") => Some(true.into()),
                        Some("false") => Some(false.into()),
                        _ => None,
                    },
                },
                "string" => match v {
                    Value::String(_) => Some(v.clone()),
                    Value::Bool(_) | Value::Number(_) => Some(v.to_string().into()),
                    _ => None,
                },
                "json" => text.and_then(|s| serde_json::from_str(s).ok()),
                _ => {
                    return Err(bad(
                        "TRY_CAST expects integer, number, boolean, string or json",
                    ))
                }
            };
            Ok(result.unwrap_or_else(|| fallback.first().cloned().unwrap_or_default()))
        }
        ("JSON_DIFF", [old, new]) => {
            let mut ops = Vec::new();
            diff(old, new, "", 0, &mut ops)?;
            Ok(ops.into())
        }
        ("JSON_PATH", [doc, Value::String(path)]) => path_matches(doc, path),
        ("ARRAY_CHANGES_BY", [Value::Array(old), Value::Array(new), fields]) => {
            changes(old, new, fields)
        }
        ("MERGE_INTERVALS", [Value::Array(ranges), rest @ ..])
            if matches!(rest, [] | [Value::Bool(_)]) =>
        {
            merge_intervals(ranges, rest != [Value::Bool(false)])
        }
        _ => Err(bad(&format!("{name}: invalid argument types or count"))),
    }
}

fn diff(a: &Value, b: &Value, path: &str, depth: usize, out: &mut Vec<Value>) -> DbResult<()> {
    if depth > 128 {
        return Err(bad("JSON_DIFF nesting limit exceeded"));
    }
    if let (Value::Object(a), Value::Object(b)) = (a, b) {
        // The shared patch reader treats "/" as the root. Preserve the
        // document when its top-level empty key changes, including deletion.
        if path.is_empty() && a.get("") != b.get("") {
            out.push(json!({"op":"replace","path":"","value":b}));
            return Ok(());
        }
        let child = |k: &str| format!("{path}/{}", k.replace('~', "~0").replace('/', "~1"));
        for (k, v) in a {
            if let Some(next) = b.get(k) {
                diff(v, next, &child(k), depth + 1, out)?
            } else {
                out.push(json!({"op":"remove","path":child(k)}))
            }
        }
        for (k, v) in b {
            if !a.contains_key(k) {
                out.push(json!({"op":"add","path":child(k),"value":v}))
            }
        }
    } else if a != b {
        out.push(json!({"op":"replace","path":path,"value":b}));
    }
    Ok(())
}

// Every step descends once. No recursive descent or expression evaluation.
fn path_matches(doc: &Value, path: &str) -> DbResult<Value> {
    let invalid = || bad("JSON_PATH expects $, .key, [index], [\"key\"] or [*]");
    let mut path = path.strip_prefix('$').ok_or_else(invalid)?;
    let mut current = vec![doc];
    while !path.is_empty() {
        let mut next = Vec::new();
        if let Some(rest) = path.strip_prefix("[*]") {
            path = rest;
            for v in current {
                match v {
                    Value::Object(m) => next.extend(m.values()),
                    Value::Array(a) => next.extend(a),
                    _ => {}
                }
            }
        } else if let Some(rest) = path.strip_prefix('[') {
            if rest.starts_with('"') {
                let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<String>();
                let key = stream.next().ok_or_else(invalid)?.map_err(|_| invalid())?;
                path = rest[stream.byte_offset()..]
                    .strip_prefix(']')
                    .ok_or_else(invalid)?;
                next.extend(current.into_iter().filter_map(|v| v.get(&key)));
            } else {
                let (index, tail) = rest.split_once(']').ok_or_else(invalid)?;
                let i = index.parse::<usize>().map_err(|_| invalid())?;
                path = tail;
                next.extend(current.into_iter().filter_map(|v| v.get(i)));
            }
        } else if let Some(rest) = path.strip_prefix('.') {
            let end = rest.find(['.', '[']).unwrap_or(rest.len());
            let key = &rest[..end];
            if key.is_empty()
                || !key
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
            {
                return Err(invalid());
            }
            path = &rest[end..];
            next.extend(current.into_iter().filter_map(|v| v.get(key)));
        } else {
            return Err(invalid());
        }
        current = next;
    }
    Ok(Value::Array(current.into_iter().cloned().collect()))
}

fn changes(old: &[Value], new: &[Value], fields: &Value) -> DbResult<Value> {
    let invalid =
        || bad("ARRAY_CHANGES_BY requires unique, present, non-null keys and nonempty field paths");
    let paths = fields
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(fields));
    if paths.is_empty() {
        return Err(invalid());
    }
    let paths = paths
        .iter()
        .map(|p| {
            p.as_str()
                .filter(|s| s.split('.').all(|c| !c.is_empty()))
                .ok_or_else(invalid)
        })
        .collect::<DbResult<Vec<_>>>()?;
    let key = |v: &Value| {
        paths
            .iter()
            .map(|p| {
                get_field_ref(v, p)
                    .filter(|k| !k.is_null())
                    .cloned()
                    .ok_or_else(invalid)
            })
            .collect::<DbResult<Vec<_>>>()
            .map(Value::Array)
    };
    let mut index: HashMap<u64, Vec<(Value, usize)>> = HashMap::new();
    for (i, v) in old.iter().enumerate() {
        let k = key(v)?;
        let bucket = index.entry(hash_value(&k)).or_default();
        if bucket.iter().any(|(x, _)| values_equal(x, &k)) {
            return Err(invalid());
        }
        bucket.push((k, i));
    }
    let mut seen: HashMap<u64, Vec<Value>> = HashMap::new();
    let mut matched = vec![false; old.len()];
    let (mut added, mut updated) = (vec![], vec![]);
    for v in new {
        let k = key(v)?;
        let h = hash_value(&k);
        let bucket = seen.entry(h).or_default();
        if bucket.iter().any(|x| values_equal(x, &k)) {
            return Err(invalid());
        }
        let mut hits = index
            .get(&h)
            .into_iter()
            .flatten()
            .filter(|(x, _)| values_equal(x, &k));
        if let Some((_, i)) = hits.next() {
            if hits.next().is_some() || matched[*i] {
                return Err(invalid());
            }
            matched[*i] = true;
            if !values_equal(&old[*i], v) {
                updated.push(json!({"before":old[*i],"after":v}))
            }
        } else {
            added.push(v)
        }
        bucket.push(k);
    }
    let removed: Vec<_> = old
        .iter()
        .zip(matched)
        .filter_map(|(v, hit)| (!hit).then_some(v))
        .collect();
    Ok(json!({"added":added,"removed":removed,"updated":updated}))
}

fn merge_intervals(ranges: &[Value], touching: bool) -> DbResult<Value> {
    let invalid = || bad("MERGE_INTERVALS expects ordered pairs of numbers or ISO calendar dates");
    let mut pairs = Vec::new();
    let numeric = ranges.first().is_none_or(|v| v[0].is_number());
    for r in ranges {
        let [a, b] = r.as_array().ok_or_else(invalid)?.as_slice() else {
            return Err(invalid());
        };
        for v in [a, b] {
            if if numeric {
                !v.is_number()
            } else {
                !v.as_str().is_some_and(|s| {
                    s.len() == 10
                        && s.parse::<chrono::NaiveDate>()
                            .is_ok_and(|d| d.to_string() == s)
                })
            } {
                return Err(invalid());
            }
        }
        if compare_values(a, b).is_gt() {
            return Err(invalid());
        }
        pairs.push((a, b));
    }
    pairs.sort_by(|x, y| compare_values(x.0, y.0));
    let mut merged: Vec<[&Value; 2]> = vec![];
    for (a, b) in pairs {
        if let Some([_, end]) = merged.last_mut() {
            let order = compare_values(a, end);
            if order.is_lt() || (touching && order.is_eq()) {
                if compare_values(b, end).is_gt() {
                    *end = b
                }
                continue;
            }
        }
        merged.push([a, b])
    }
    Ok(json!(merged))
}
