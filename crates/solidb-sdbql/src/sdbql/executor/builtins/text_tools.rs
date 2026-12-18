//! Text, interchange and array editing helpers. Templates never evaluate SDBQL.
use super::super::helpers::get_field_ref;
use super::string::{cached_regex_with, RegexKind};
use crate::error::{DbError, DbResult};
use serde_json::Value;
use std::cmp::Ordering;
use unicode_normalization::UnicodeNormalization;

fn error(msg: &str) -> DbError {
    DbError::ExecutionError(msg.into())
}
fn scalar(v: &Value) -> DbResult<String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Null => Ok(String::new()),
        Value::Number(_) | Value::Bool(_) => Ok(v.to_string()),
        _ => Err(error("Expected a scalar value")),
    }
}
fn natural(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    while let (Some(x), Some(y)) = (a.first(), b.first()) {
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let (left, tail) = a.split_at(a.iter().take_while(|c| c.is_ascii_digit()).count());
            let (right, rest) = b.split_at(b.iter().take_while(|c| c.is_ascii_digit()).count());
            let trim = |s: &[u8]| s.iter().take_while(|&&c| c == b'0').count();
            let l = &left[trim(left)..];
            let r = &right[trim(right)..];
            let order = l.len().cmp(&r.len()).then(l.cmp(r));
            if !order.is_eq() {
                return order;
            }
            a = tail;
            b = rest;
        } else if x == y {
            a = &a[1..];
            b = &b[1..]
        } else {
            return x.cmp(y);
        }
    }
    a.len().cmp(&b.len())
}

fn compact(v: &Value, drop: &[Value], depth: usize) -> DbResult<Value> {
    if depth > 128 {
        return Err(error("OBJECT_COMPACT nesting limit exceeded"));
    }
    let remove = |v: &Value| {
        drop.iter().any(|mode| match mode.as_str() {
            Some("null") => v.is_null(),
            Some("blank") => v.as_str().is_some_and(|s| s.trim().is_empty()),
            Some("array") => v.as_array().is_some_and(Vec::is_empty),
            Some("object") => v.as_object().is_some_and(serde_json::Map::is_empty),
            _ => false,
        })
    };
    Ok(match v {
        Value::Object(m) => {
            let mut out = serde_json::Map::new();
            for (k, v) in m {
                let v = compact(v, drop, depth + 1)?;
                if !remove(&v) {
                    out.insert(k.clone(), v);
                }
            }
            Value::Object(out)
        }
        // Array indexes are stable, even for empty members.
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|v| compact(v, drop, depth + 1))
                .collect::<DbResult<_>>()?,
        ),
        _ => v.clone(),
    })
}

fn build_url(obj: &serde_json::Map<String, Value>) -> DbResult<Value> {
    let bad = || {
        error("BUILD_URL expects a valid HTTP(S) scheme, host and optional port, path, params and fragment")
    };
    let field = |k: &str| match obj.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        _ => Err(bad()),
    };
    let scheme = field("scheme")?.unwrap_or("https");
    if !matches!(scheme, "http" | "https") {
        return Err(bad());
    }
    let host = field("host")?.ok_or_else(bad)?;
    if host.contains(['/', '\\', '@', '?', '#'])
        || (host.contains(':') && !(host.starts_with('[') && host.ends_with(']')))
    {
        return Err(bad());
    }
    let mut url = url::Url::parse(&format!("{scheme}://{host}/")).map_err(|_| bad())?;
    if let Some(port) = obj.get("port").filter(|p| !p.is_null()) {
        let n = port
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(bad)?;
        url.set_port(Some(n)).map_err(|_| bad())?;
    }
    if let Some(path) = field("path")? {
        url.set_path(path)
    }
    if let Some(params) = obj.get("params").filter(|p| !p.is_null()) {
        for (k, v) in params.as_object().ok_or_else(bad)? {
            for val in v
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_else(|| std::slice::from_ref(v))
            {
                url.query_pairs_mut().append_pair(k, &scalar(val)?);
            }
        }
    } else {
        url.set_query(field("query")?)
    }
    url.set_fragment(field("fragment")?);
    Ok(url.to_string().into())
}

pub(super) fn evaluate(name: &str, args: &[Value]) -> DbResult<Value> {
    use Value::{Array as A, String as S};
    let invalid = || error(&format!("{name}: invalid argument types, count or option"));
    match (name, args) {
        ("NORMALIZE_UNICODE", [S(text), rest @ ..]) => Ok(Value::String(match rest {
            [] => text.nfc().collect(),
            [S(form)] => match form.to_ascii_uppercase().as_str() {
                "NFC" => text.nfc().collect(),
                "NFD" => text.nfd().collect(),
                "NFKC" => text.nfkc().collect(),
                "NFKD" => text.nfkd().collect(),
                _ => return Err(invalid()),
            },
            _ => return Err(invalid()),
        })),
        ("CASEFOLD", [S(text)]) => Ok(caseless::default_case_fold_str(text).into()),
        ("REGEX_CAPTURE", [S(text), S(pattern), rest @ ..])
            if matches!(rest, [] | [Value::Bool(_)]) =>
        {
            let re = cached_regex_with(pattern, rest == [Value::Bool(true)], RegexKind::Regex)?;
            if !re.capture_names().any(|n| n.is_some()) {
                return Err(error("REGEX_CAPTURE requires at least one named capture"));
            }
            let Some(m) = re.captures(text) else {
                return Ok(Value::Null);
            };
            Ok(Value::Object(
                re.capture_names()
                    .flatten()
                    .map(|key| {
                        (
                            key.into(),
                            m.name(key).map(|s| s.as_str().into()).unwrap_or_default(),
                        )
                    })
                    .collect(),
            ))
        }
        ("PARSE_CSV", [S(text), rest @ ..]) => {
            let mut reader = csv::ReaderBuilder::new()
                .has_headers(false)
                .delimiter(delimiter(rest)?)
                .from_reader(text.as_bytes());
            let mut result = vec![];
            for row in reader.records() {
                let record = row.map_err(|e| error(&format!("PARSE_CSV: {e}")))?;
                result.push(A(record.iter().map(Value::from).collect()));
            }
            Ok(A(result))
        }
        ("TO_CSV", [A(rows), rest @ ..]) => {
            let mut w = csv::WriterBuilder::new()
                .delimiter(delimiter(rest)?)
                .from_writer(Vec::new());
            for row in rows {
                let fields = row
                    .as_array()
                    .filter(|a| !a.is_empty())
                    .ok_or_else(invalid)?;
                let record = fields.iter().map(scalar).collect::<DbResult<Vec<_>>>()?;
                w.write_record(record)
                    .map_err(|e| error(&format!("TO_CSV: {e}")))?;
            }
            Ok(String::from_utf8(w.into_inner().map_err(|_| invalid())?)
                .map_err(|_| invalid())?
                .into())
        }
        ("BUILD_URL", [Value::Object(obj)]) => build_url(obj),
        ("TEMPLATE", [S(text), obj @ Value::Object(_)]) => {
            let mut output = String::new();
            let mut tail = text.as_str();
            while let Some((prefix, rest)) = tail.split_once("{{") {
                let (key, suffix) = rest.split_once("}}").ok_or_else(invalid)?;
                let val = get_field_ref(obj, key.trim())
                    .ok_or_else(|| error("TEMPLATE missing placeholder value"))?;
                let replacement = scalar(val)?;
                if output.len() + prefix.len() + replacement.len() + suffix.len() > 16 * 1024 * 1024
                {
                    return Err(error("TEMPLATE output exceeds 16 MiB"));
                }
                output.push_str(prefix);
                output.push_str(&replacement);
                tail = suffix;
            }
            output.push_str(tail);
            Ok(output.into())
        }
        ("OBJECT_COMPACT", [obj @ Value::Object(_), rest @ ..]) => {
            let flags = match rest {
                [] => &[
                    Value::from("null"),
                    Value::from("blank"),
                    Value::from("array"),
                    Value::from("object"),
                ][..],
                [A(flags)]
                    if flags.iter().all(|v| {
                        matches!(v.as_str(), Some("null" | "blank" | "object" | "array"))
                    }) =>
                {
                    flags
                }
                _ => return Err(invalid()),
            };
            compact(obj, flags, 0)
        }
        ("ARRAY_INSERT_AT" | "ARRAY_MOVE", [A(rows), at, last]) => {
            let index = |v: &Value| {
                v.as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(invalid)
            };
            let mut out = rows.clone();
            let at = index(at)?;
            if name == "ARRAY_MOVE" {
                let to = index(last)?;
                if at >= rows.len() || to >= rows.len() {
                    return Err(invalid());
                }
                let v = out.remove(at);
                out.insert(to, v);
            } else {
                if at > out.len() {
                    return Err(invalid());
                }
                out.insert(at, last.clone());
            }
            Ok(A(out))
        }
        ("NATURAL_SORT", [A(items)]) => {
            let mut strings = items
                .iter()
                .map(|v| v.as_str().ok_or_else(invalid))
                .collect::<DbResult<Vec<_>>>()?;
            strings.sort_by(|x, y| natural(x, y));
            Ok(Value::from(strings))
        }
        ("TRUNCATE_WORDS", [S(text), count, rest @ ..]) => {
            let suffix = match rest {
                [] => "…",
                [S(s)] => s.as_str(),
                _ => return Err(invalid()),
            };
            let count = count
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(invalid)?;
            if count == 0 {
                return Ok("".into());
            }
            let mut words = text.split_whitespace();
            let kept = words.by_ref().take(count).collect::<Vec<_>>().join(" ");
            Ok(if words.next().is_some() {
                format!("{kept}{suffix}").into()
            } else {
                text.clone().into()
            })
        }
        _ => Err(invalid()),
    }
}
fn delimiter(args: &[Value]) -> DbResult<u8> {
    match args {
        [] => Ok(b','),
        [Value::String(s)] if s.len() == 1 && !s.contains(['"', '\r', '\n', '\0']) => {
            Ok(s.as_bytes()[0])
        }
        _ => Err(error(
            "CSV delimiter must be one ASCII byte other than quote, NUL or line breaks",
        )),
    }
}
