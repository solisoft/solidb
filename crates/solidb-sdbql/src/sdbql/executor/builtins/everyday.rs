//! What queries otherwise write by hand every time: `SAFE_DIV`,
//! `COALESCE_EMPTY`, `BLANK_TO_NULL`, `COMPACT`, `FLATTEN_OBJECT`,
//! `UNFLATTEN_OBJECT`, for network logs `IS_IP`, `IS_IPV6`,
//! `CIDR_CONTAINS`; patches `JSON_PATCH` (RFC 6902), `MERGE_PATCH` (RFC
//! 7386) and `RENAME_KEYS`; `UUIDV7_TIMESTAMP`, `ULID_TIMESTAMP`;
//! `SEMVER_COMPARE`, `SEMVER_SATISFIES`; phone numbers `NORMALIZE_PHONE`,
//! `IS_PHONE`, `PHONE_COUNTRY` (libphonenumber's numbering plans).

use crate::error::{DbError, DbResult};
use crate::sdbql::executor::helpers::evaluate_binary_op;
use crate::sdbql::BinaryOperator;
use serde_json::{Map, Value};
use std::net::{IpAddr, Ipv6Addr};

/// The names this module answers.
pub const NAMES: &[&str] = &[
    "TRY_CAST",
    "JSON_DIFF",
    "JSON_PATH",
    "ARRAY_CHANGES_BY",
    "MERGE_INTERVALS",
    "NORMALIZE_UNICODE",
    "CASEFOLD",
    "REGEX_CAPTURE",
    "PARSE_CSV",
    "TO_CSV",
    "BUILD_URL",
    "TEMPLATE",
    "OBJECT_COMPACT",
    "ARRAY_INSERT_AT",
    "ARRAY_MOVE",
    "NATURAL_SORT",
    "TRUNCATE_WORDS",
    "PIVOT",
    "CROSS_TAB",
    "UNPIVOT",
    "MOVING_SUM",
    "WEIGHTED_PERCENTILE",
    "GAP_FILL",
    "SAFE_DIV",
    "COALESCE_EMPTY",
    "BLANK_TO_NULL",
    "COMPACT",
    "FLATTEN_OBJECT",
    "UNFLATTEN_OBJECT",
    "IS_IP",
    "IS_IPV6",
    "CIDR_CONTAINS",
    "JSON_PATCH",
    "MERGE_PATCH",
    "RENAME_KEYS",
    "UUIDV7_TIMESTAMP",
    "ULID_TIMESTAMP",
    "SEMVER_COMPARE",
    "SEMVER_SATISFIES",
    "NORMALIZE_PHONE",
    "IS_PHONE",
    "PHONE_COUNTRY",
];

/// Deepest nesting FLATTEN_OBJECT, UNFLATTEN_OBJECT and COMPACT walk.
const MAX_DEPTH: usize = 256;

fn arity(name: &str, expected: &str) -> DbError {
    DbError::ExecutionError(format!("{name} requires {expected}"))
}

fn too_deep(name: &str) -> DbError {
    DbError::ExecutionError(format!("{name}: nested more than {MAX_DEPTH} levels"))
}

pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    Ok(Some(match name {
        "PIVOT" | "CROSS_TAB" | "UNPIVOT" | "MOVING_SUM" | "WEIGHTED_PERCENTILE" | "GAP_FILL" => {
            super::analysis_tools::evaluate(name, args)?
        }
        "NORMALIZE_UNICODE" | "CASEFOLD" | "REGEX_CAPTURE" | "PARSE_CSV" | "TO_CSV"
        | "BUILD_URL" | "TEMPLATE" | "OBJECT_COMPACT" | "ARRAY_INSERT_AT" | "ARRAY_MOVE"
        | "NATURAL_SORT" | "TRUNCATE_WORDS" => super::text_tools::evaluate(name, args)?,
        "TRY_CAST" | "JSON_DIFF" | "JSON_PATH" | "ARRAY_CHANGES_BY" | "MERGE_INTERVALS" => {
            super::data_tools::evaluate(name, args)?
        }
        // SAFE_DIV(a, b, [fallback]): a / b, or the fallback (null by
        // default) when b is 0 or either is not a number. Unlike `/`, a
        // null is not read as 0: `null / 5` is 0, SAFE_DIV(null, 5) is not.
        "SAFE_DIV" => {
            if args.len() < 2 || args.len() > 3 {
                return Err(arity(name, "2-3 arguments: a, b, [fallback]"));
            }
            let fallback = args.get(2).cloned().unwrap_or(Value::Null);
            match (&args[0], &args[1]) {
                (Value::Number(_), Value::Number(b)) if b.as_f64() != Some(0.0) => {
                    match evaluate_binary_op(&args[0], &BinaryOperator::Divide, &args[1])? {
                        Value::Null => fallback,
                        q => q,
                    }
                }
                _ => fallback,
            }
        }
        // The first argument that holds something: not null, not a string
        // of spaces only, not [] or {}.
        "COALESCE_EMPTY" => args
            .iter()
            .find(|v| !is_empty(v))
            .cloned()
            .unwrap_or(Value::Null),
        "BLANK_TO_NULL" => {
            if args.len() != 1 {
                return Err(arity(name, "1 argument"));
            }
            match &args[0] {
                Value::String(s) if s.trim().is_empty() => Value::Null,
                other => other.clone(),
            }
        }
        // COMPACT(array | object, [recursive]): without its nulls.
        "COMPACT" => {
            if args.is_empty() || args.len() > 2 {
                return Err(arity(name, "1-2 arguments: array or object, [recursive]"));
            }
            let recursive = args.get(1).is_some_and(crate::sdbql::executor::to_bool);
            match &args[0] {
                v @ (Value::Array(_) | Value::Object(_)) => compact(v.clone(), recursive, 0)?,
                Value::Null => Value::Null,
                other => {
                    return Err(DbError::ExecutionError(format!(
                        "{name}: expects an array or an object, not {}",
                        super::misc::type_name(other)
                    )))
                }
            }
        }
        "FLATTEN_OBJECT" | "UNFLATTEN_OBJECT" => {
            if args.is_empty() || args.len() > 2 {
                return Err(arity(name, "1-2 arguments: object, [separator]"));
            }
            let sep = match args.get(1) {
                None | Some(Value::Null) => ".",
                Some(Value::String(s)) if !s.is_empty() => s.as_str(),
                Some(_) => {
                    return Err(DbError::ExecutionError(format!(
                        "{name}: the separator must be a non-empty string"
                    )))
                }
            };
            let obj = match &args[0] {
                Value::Null => return Ok(Some(Value::Null)),
                Value::Object(o) => o,
                other => {
                    return Err(DbError::ExecutionError(format!(
                        "{name}: expects an object, not {}",
                        super::misc::type_name(other)
                    )))
                }
            };
            if name == "FLATTEN_OBJECT" {
                let mut out = Map::new();
                flatten_into(&mut out, None, obj, sep, 0)?;
                Value::Object(out)
            } else {
                unflatten(obj, sep)?
            }
        }
        // IS_IP(text, [version]): an IPv4 (dotted, no leading zeros) or
        // IPv6 address; `version` 4 or 6 asks for one of them.
        "IS_IP" | "IS_IPV6" => {
            let version = if name == "IS_IPV6" {
                if args.len() != 1 {
                    return Err(arity(name, "1 argument"));
                }
                Some(6)
            } else {
                if args.is_empty() || args.len() > 2 {
                    return Err(arity(name, "1-2 arguments: text, [version: 4 or 6]"));
                }
                match args.get(1) {
                    None | Some(Value::Null) => None,
                    Some(v) => match v.as_u64() {
                        Some(4) => Some(4),
                        Some(6) => Some(6),
                        _ => {
                            return Err(DbError::ExecutionError(format!(
                                "{name}: the version is 4 or 6"
                            )))
                        }
                    },
                }
            };
            let ip = args[0].as_str().and_then(parse_ip);
            Value::Bool(match (ip, version) {
                (None, _) => false,
                (Some(_), None) => true,
                (Some(ip), Some(4)) => ip.is_ipv4(),
                (Some(ip), _) => ip.is_ipv6(),
            })
        }
        // CIDR_CONTAINS(cidr | [cidr, …], ip): whether the address is in
        // the network (in one of them). An IPv4 network holds the
        // IPv4-mapped IPv6 form of its addresses (::ffff:10.0.0.1). An
        // address that does not parse is in none; a network that does not
        // parse is an error.
        "CIDR_CONTAINS" => {
            if args.len() != 2 {
                return Err(arity(name, "2 arguments: cidr (or an array of them), ip"));
            }
            if args[0].is_null() || args[1].is_null() {
                return Ok(Some(Value::Null));
            }
            let networks: Vec<(IpAddr, u8)> = match &args[0] {
                Value::String(s) => vec![parse_cidr(name, s)?],
                Value::Array(items) => items
                    .iter()
                    .map(|item| match item {
                        Value::String(s) => parse_cidr(name, s),
                        other => Err(DbError::ExecutionError(format!(
                            "{name}: a network is text like \"10.0.0.0/8\", not {other}"
                        ))),
                    })
                    .collect::<DbResult<_>>()?,
                other => {
                    return Err(DbError::ExecutionError(format!(
                        "{name}: a network is text like \"10.0.0.0/8\", not {other}"
                    )))
                }
            };
            let Some(ip) = args[1].as_str().and_then(parse_ip) else {
                return Ok(Some(Value::Bool(false)));
            };
            Value::Bool(
                networks
                    .iter()
                    .any(|(net, bits)| in_network(*net, *bits, ip)),
            )
        }
        // JSON_PATCH(doc, [ops]): RFC 6902, all or nothing; a failed
        // `test` or a missing path is an error (TRY() turns it into null).
        "JSON_PATCH" => {
            if args.len() != 2 {
                return Err(arity(name, "2 arguments: document, operations"));
            }
            if args[0].is_null() {
                return Ok(Some(Value::Null));
            }
            json_patch(&args[0], &args[1])?
        }
        // MERGE_PATCH(doc, patch): RFC 7386; a null in the patch removes.
        "MERGE_PATCH" => {
            if args.len() != 2 {
                return Err(arity(name, "2 arguments: document, patch"));
            }
            merge_patch(&args[0], &args[1], 0)?
        }
        // RENAME_KEYS(obj, {old: "new", …}): top-level keys; a key that is
        // absent is ignored; a new name already taken is overwritten.
        "RENAME_KEYS" => {
            if args.len() != 2 {
                return Err(arity(name, "2 arguments: object, {old: new}"));
            }
            let renames = args[1].as_object().ok_or_else(|| {
                DbError::ExecutionError(format!(
                    "{name}: the renames are an object, like {{\"old\": \"new\"}}"
                ))
            })?;
            match &args[0] {
                Value::Null => Value::Null,
                Value::Object(o) => {
                    let mut out = Map::with_capacity(o.len());
                    for (k, v) in o {
                        let key = match renames.get(k) {
                            Some(Value::String(new)) => new.clone(),
                            Some(Value::Null) | None => k.clone(),
                            Some(other) => {
                                return Err(DbError::ExecutionError(format!(
                                    "{name}: a new name is text, not {other}"
                                )))
                            }
                        };
                        out.insert(key, v.clone());
                    }
                    Value::Object(out)
                }
                other => {
                    return Err(DbError::ExecutionError(format!(
                        "{name}: expects an object, not {}",
                        super::misc::type_name(other)
                    )))
                }
            }
        }
        // When a UUIDv7 or a ULID was made, in milliseconds; null for text
        // that is not one (a UUIDv4 has no time).
        "UUIDV7_TIMESTAMP" | "ULID_TIMESTAMP" => {
            if args.len() != 1 {
                return Err(arity(name, "1 argument"));
            }
            let Some(text) = args[0].as_str() else {
                return Ok(Some(Value::Null));
            };
            let ms = if name == "ULID_TIMESTAMP" {
                ulid::Ulid::from_string(text.trim())
                    .ok()
                    .map(|u| u.timestamp_ms())
            } else {
                uuid::Uuid::parse_str(text.trim())
                    .ok()
                    .filter(|u| u.get_version_num() == 7)
                    .map(|u| (u128::from_be_bytes(*u.as_bytes()) >> 80) as u64)
            };
            ms.map_or(Value::Null, Value::from)
        }
        // SEMVER_COMPARE(a, b): -1, 0, 1 by SemVer 2.0 precedence; null when
        // either is not a version.
        "SEMVER_COMPARE" => {
            if args.len() != 2 {
                return Err(arity(name, "2 versions"));
            }
            match (
                args[0].as_str().and_then(super::semver::parse),
                args[1].as_str().and_then(super::semver::parse),
            ) {
                (Some(a), Some(b)) => Value::from(a.cmp(&b) as i64),
                _ => Value::Null,
            }
        }
        // SEMVER_SATISFIES(version, range): npm ranges. A version that does
        // not parse satisfies nothing; a range that does not is an error.
        "SEMVER_SATISFIES" => {
            if args.len() != 2 {
                return Err(arity(name, "2 arguments: version, range"));
            }
            let range = args[1].as_str().ok_or_else(|| {
                DbError::ExecutionError(format!("{name}: the range is text, like \"^1.2.0\""))
            })?;
            match args[0].as_str().and_then(super::semver::parse) {
                None if args[0].is_null() => Value::Null,
                None => Value::Bool(false),
                Some(v) => Value::Bool(
                    super::semver::satisfies(&v, range)
                        .map_err(|e| DbError::ExecutionError(format!("{name}: {e}")))?,
                ),
            }
        }
        // NORMALIZE_PHONE(text, [country], [format]) (card #1146): the
        // number in E.164 ("+33612345678") by libphonenumber's plans, or
        // null when it is not a valid number. `country` (ISO, "FR") reads a
        // number written without its +code; `format` is "e164" (default),
        // "international", "national" or "rfc3966".
        "NORMALIZE_PHONE" | "IS_PHONE" | "PHONE_COUNTRY" => {
            let most = if name == "NORMALIZE_PHONE" { 3 } else { 2 };
            if args.is_empty() || args.len() > most {
                return Err(arity(
                    name,
                    if most == 3 {
                        "1-3 arguments: text, [country like \"FR\"], [format]"
                    } else {
                        "1-2 arguments: text, [country like \"FR\"]"
                    },
                ));
            }
            let country = match args.get(1) {
                None | Some(Value::Null) => None,
                Some(Value::String(c)) => Some(
                    c.trim()
                        .to_ascii_uppercase()
                        .parse::<phonenumber::country::Id>()
                        .map_err(|_| {
                            DbError::ExecutionError(format!(
                                "{name}: '{c}' is not a country code (ISO 3166, like \"FR\")"
                            ))
                        })?,
                ),
                Some(other) => {
                    return Err(DbError::ExecutionError(format!(
                        "{name}: the country is an ISO code like \"FR\", not {other}"
                    )))
                }
            };
            let mode = match args
                .get(2)
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase)
            {
                None => phonenumber::Mode::E164,
                Some(m) => match m.as_str() {
                    "e164" => phonenumber::Mode::E164,
                    "international" => phonenumber::Mode::International,
                    "national" => phonenumber::Mode::National,
                    "rfc3966" => phonenumber::Mode::Rfc3966,
                    _ => {
                        return Err(DbError::ExecutionError(format!(
                            "{name}: unknown format '{m}' (e164, international, national, rfc3966)"
                        )))
                    }
                },
            };
            let text = match &args[0] {
                Value::Null => return Ok(Some(Value::Null)),
                Value::String(t) => t.clone(),
                Value::Number(n) => n.to_string(),
                _ => {
                    return Ok(Some(if name == "IS_PHONE" {
                        Value::Bool(false)
                    } else {
                        Value::Null
                    }))
                }
            };
            // Bounded: libphonenumber refuses longer input anyway.
            let number = (text.len() <= 250)
                .then(|| phonenumber::parse(country, &text).ok())
                .flatten()
                .filter(phonenumber::is_valid);
            match name {
                "IS_PHONE" => Value::Bool(number.is_some()),
                "PHONE_COUNTRY" => number
                    .and_then(|n| n.country().id())
                    .map_or(Value::Null, |id| Value::String(id.as_ref().to_string())),
                _ => number.map_or(Value::Null, |n| {
                    Value::String(n.format().mode(mode).to_string())
                }),
            }
        }
        _ => return Ok(None),
    }))
}

fn json_patch(doc: &Value, ops: &Value) -> DbResult<Value> {
    const NAME: &str = "JSON_PATCH";
    let list = ops.as_array().ok_or_else(|| {
        DbError::ExecutionError(format!(
            "{NAME}: the operations are an array, like [{{op: \"replace\", path: \"/a\", value: 1}}]"
        ))
    })?;
    let mut out = doc.clone();
    for (i, op) in list.iter().enumerate() {
        let parsed: solidb_types::PatchOperation = serde_json::from_value(op.clone())
            .map_err(|e| DbError::ExecutionError(format!("{NAME}: operation {i}: {e}")))?;
        use solidb_types::PatchOperation as Op;
        let paths: Vec<&str> = match &parsed {
            Op::Add { path, .. }
            | Op::Remove { path }
            | Op::Replace { path, .. }
            | Op::Test { path, .. } => {
                vec![path]
            }
            Op::Copy { from, path } | Op::Move { from, path } => vec![from, path],
        };
        if let Some(bad) = paths.iter().find(|p| !p.is_empty() && !p.starts_with('/')) {
            return Err(DbError::ExecutionError(format!(
                "{NAME}: operation {i}: '{bad}' is not a JSON Pointer (it starts with /)"
            )));
        }
        // The whole document, for `add` and `replace` at "".
        match &parsed {
            Op::Add { path, value } | Op::Replace { path, value } if path.is_empty() => {
                out = value.clone();
                continue;
            }
            _ => {}
        }
        solidb_types::apply_patch(&mut out, &vec![parsed])
            .map_err(|e| DbError::ExecutionError(format!("{NAME}: operation {i} ({op}): {e}")))?;
    }
    Ok(out)
}

fn merge_patch(target: &Value, patch: &Value, depth: usize) -> DbResult<Value> {
    if depth > MAX_DEPTH {
        return Err(too_deep("MERGE_PATCH"));
    }
    let Value::Object(changes) = patch else {
        return Ok(patch.clone());
    };
    let mut out = match target {
        Value::Object(o) => o.clone(),
        _ => Map::new(),
    };
    for (k, v) in changes {
        if v.is_null() {
            out.remove(k);
        } else {
            let merged = merge_patch(out.get(k).unwrap_or(&Value::Null), v, depth + 1)?;
            out.insert(k.clone(), merged);
        }
    }
    Ok(Value::Object(out))
}

fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

fn compact(v: Value, recursive: bool, depth: usize) -> DbResult<Value> {
    if depth > MAX_DEPTH {
        return Err(too_deep("COMPACT"));
    }
    let inner = |v: Value| -> DbResult<Value> {
        if recursive {
            compact(v, true, depth + 1)
        } else {
            Ok(v)
        }
    };
    Ok(match v {
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .filter(|v| !v.is_null())
                .map(inner)
                .collect::<DbResult<_>>()?,
        ),
        Value::Object(o) => Value::Object(
            o.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| Ok((k, inner(v)?)))
                .collect::<DbResult<_>>()?,
        ),
        other => other,
    })
}

/// Nested objects become `a.b.c` keys; arrays, scalars and empty objects
/// are values (so UNFLATTEN_OBJECT gives the object back).
fn flatten_into(
    out: &mut Map<String, Value>,
    prefix: Option<&str>,
    obj: &Map<String, Value>,
    sep: &str,
    depth: usize,
) -> DbResult<()> {
    if depth > MAX_DEPTH {
        return Err(too_deep("FLATTEN_OBJECT"));
    }
    for (k, v) in obj {
        let key = match prefix {
            Some(p) => format!("{p}{sep}{k}"),
            None => k.clone(),
        };
        match v {
            Value::Object(inner) if !inner.is_empty() => {
                flatten_into(out, Some(&key), inner, sep, depth + 1)?
            }
            other => {
                out.insert(key, other.clone());
            }
        }
    }
    Ok(())
}

fn unflatten(obj: &Map<String, Value>, sep: &str) -> DbResult<Value> {
    let conflict = |key: &str| {
        DbError::ExecutionError(format!(
            "UNFLATTEN_OBJECT: '{key}' is both a value and an object"
        ))
    };
    let mut root = Map::new();
    for (key, value) in obj {
        let parts: Vec<&str> = key.split(sep).collect();
        if parts.len() > MAX_DEPTH {
            return Err(too_deep("UNFLATTEN_OBJECT"));
        }
        let (last, path) = parts.split_last().expect("split gives one part at least");
        let mut node = &mut root;
        for (i, part) in path.iter().enumerate() {
            let slot = node
                .entry(part.to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            node = match slot {
                Value::Object(o) => o,
                _ => return Err(conflict(&parts[..=i].join(sep))),
            };
        }
        match (node.get_mut(*last), value) {
            // `{"a": {}, "a.b": 1}`: the empty object takes the key.
            (Some(Value::Object(existing)), Value::Object(new)) => {
                for (k, v) in new {
                    if existing.contains_key(k) {
                        return Err(conflict(key));
                    }
                    existing.insert(k.clone(), v.clone());
                }
            }
            (Some(_), _) => return Err(conflict(key)),
            (None, v) => {
                node.insert(last.to_string(), v.clone());
            }
        }
    }
    Ok(Value::Object(root))
}

/// An IPv4 address the strict way (`IS_IPV4`'s: no leading zeros), or an
/// IPv6 address.
fn parse_ip(s: &str) -> Option<IpAddr> {
    if let Some(v4) = super::string::parse_ipv4(s) {
        return Some(IpAddr::V4(std::net::Ipv4Addr::from(v4)));
    }
    s.parse::<Ipv6Addr>().ok().map(IpAddr::V6)
}

/// `10.0.0.0/8`, `2001:db8::/32`, or one address (all its bits).
fn parse_cidr(name: &str, s: &str) -> DbResult<(IpAddr, u8)> {
    let bad = || {
        DbError::ExecutionError(format!(
            "{name}: '{s}' is not a network (like \"10.0.0.0/8\" or \"2001:db8::/32\")"
        ))
    };
    let (addr, bits) = match s.trim().split_once('/') {
        Some((a, b)) => (a, Some(b)),
        None => (s.trim(), None),
    };
    let ip = parse_ip(addr).ok_or_else(bad)?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let bits = match bits {
        None => max,
        Some(b) => b.parse::<u8>().ok().filter(|b| *b <= max).ok_or_else(bad)?,
    };
    Ok((ip, bits))
}

fn in_network(net: IpAddr, bits: u8, ip: IpAddr) -> bool {
    match (net, ip) {
        (IpAddr::V4(n), IpAddr::V4(a)) => {
            prefix_eq(u32::from(n) as u128, u32::from(a) as u128, bits, 32)
        }
        (IpAddr::V4(n), IpAddr::V6(a)) => a
            .to_ipv4_mapped()
            .is_some_and(|a| prefix_eq(u32::from(n) as u128, u32::from(a) as u128, bits, 32)),
        (IpAddr::V6(n), IpAddr::V6(a)) => prefix_eq(u128::from(n), u128::from(a), bits, 128),
        (IpAddr::V6(n), IpAddr::V4(a)) => {
            prefix_eq(u128::from(n), u128::from(a.to_ipv6_mapped()), bits, 128)
        }
    }
}

/// Whether the first `bits` of two `width`-bit addresses are equal.
fn prefix_eq(a: u128, b: u128, bits: u8, width: u32) -> bool {
    if bits == 0 {
        return true;
    }
    let shift = width - u32::from(bits);
    (a >> shift) == (b >> shift)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args).unwrap().unwrap()
    }

    #[test]
    fn safe_div() {
        assert_eq!(call("SAFE_DIV", &[json!(6), json!(3)]), json!(2));
        assert_eq!(call("SAFE_DIV", &[json!(1), json!(4)]), json!(0.25));
        assert_eq!(call("SAFE_DIV", &[json!(1), json!(0)]), Value::Null);
        assert_eq!(
            call("SAFE_DIV", &[json!(1), json!(0.0), json!(0)]),
            json!(0)
        );
        assert_eq!(
            call("SAFE_DIV", &[Value::Null, json!(5), json!(0)]),
            json!(0)
        );
        assert_eq!(call("SAFE_DIV", &[json!(5), Value::Null]), Value::Null);
        assert_eq!(
            call("SAFE_DIV", &[json!("5"), json!(1), json!(-1)]),
            json!(-1)
        );
        assert!(evaluate("SAFE_DIV", &[json!(1)]).is_err());
    }

    #[test]
    fn empties() {
        assert_eq!(
            call(
                "COALESCE_EMPTY",
                &[json!("  "), Value::Null, json!(""), json!("Ann")]
            ),
            json!("Ann")
        );
        assert_eq!(
            call("COALESCE_EMPTY", &[json!([]), json!({}), json!(0)]),
            json!(0)
        );
        assert_eq!(call("COALESCE_EMPTY", &[json!(false)]), json!(false));
        assert_eq!(call("COALESCE_EMPTY", &[json!(" ")]), Value::Null);
        assert_eq!(call("BLANK_TO_NULL", &[json!(" \t")]), Value::Null);
        assert_eq!(call("BLANK_TO_NULL", &[json!(" a ")]), json!(" a "));
        assert_eq!(call("BLANK_TO_NULL", &[json!(3)]), json!(3));
    }

    #[test]
    fn compact() {
        assert_eq!(call("COMPACT", &[json!([1, null, 2])]), json!([1, 2]));
        assert_eq!(
            call("COMPACT", &[json!({"a": 1, "b": null, "c": {"d": null}})]),
            json!({"a": 1, "c": {"d": null}})
        );
        assert_eq!(
            call(
                "COMPACT",
                &[
                    json!({"a": [1, null], "b": null, "c": {"d": null}}),
                    json!(true)
                ]
            ),
            json!({"a": [1], "c": {}})
        );
        assert_eq!(call("COMPACT", &[Value::Null]), Value::Null);
        assert!(evaluate("COMPACT", &[json!(1)]).is_err());
    }

    #[test]
    fn flatten_round_trip() {
        let doc = json!({"a": {"b": 1, "c": {"d": [1, 2]}}, "e": "x", "f": {}});
        let flat = call("FLATTEN_OBJECT", std::slice::from_ref(&doc));
        assert_eq!(flat, json!({"a.b": 1, "a.c.d": [1, 2], "e": "x", "f": {}}));
        assert_eq!(call("UNFLATTEN_OBJECT", &[flat]), doc);
        assert_eq!(
            call("FLATTEN_OBJECT", &[json!({"a": {"b": 1}}), json!("__")]),
            json!({"a__b": 1})
        );
        assert_eq!(
            call(
                "UNFLATTEN_OBJECT",
                &[json!({"a/b": 1, "a/c": 2}), json!("/")]
            ),
            json!({"a": {"b": 1, "c": 2}})
        );
        assert!(evaluate("UNFLATTEN_OBJECT", &[json!({"a": 1, "a.b": 2})]).is_err());
        assert!(evaluate("UNFLATTEN_OBJECT", &[json!({"a.b": 2, "a": 1})]).is_err());
    }

    #[test]
    fn addresses() {
        assert_eq!(call("IS_IP", &[json!("10.1.2.3")]), json!(true));
        assert_eq!(call("IS_IP", &[json!("2001:db8::1")]), json!(true));
        assert_eq!(
            call("IS_IP", &[json!("2001:db8::1"), json!(4)]),
            json!(false)
        );
        assert_eq!(call("IS_IP", &[json!("10.01.2.3")]), json!(false));
        assert_eq!(call("IS_IP", &[json!(12)]), json!(false));
        assert_eq!(call("IS_IPV6", &[json!("::1")]), json!(true));
        assert_eq!(call("IS_IPV6", &[json!("1.2.3.4")]), json!(false));
        let inside = |cidr: Value, ip: &str| call("CIDR_CONTAINS", &[cidr, json!(ip)]);
        assert_eq!(inside(json!("10.0.0.0/8"), "10.200.3.4"), json!(true));
        assert_eq!(inside(json!("10.0.0.0/8"), "11.0.0.1"), json!(false));
        assert_eq!(
            inside(json!("192.168.1.0/24"), "192.168.1.255"),
            json!(true)
        );
        assert_eq!(inside(json!("192.168.1.0/24"), "192.168.2.0"), json!(false));
        assert_eq!(inside(json!("0.0.0.0/0"), "8.8.8.8"), json!(true));
        assert_eq!(inside(json!("10.0.0.0/8"), "::ffff:10.0.0.1"), json!(true));
        assert_eq!(inside(json!("2001:db8::/32"), "2001:db8:1::5"), json!(true));
        assert_eq!(inside(json!("2001:db8::/32"), "2001:db9::5"), json!(false));
        assert_eq!(inside(json!("1.2.3.4"), "1.2.3.4"), json!(true));
        assert_eq!(
            inside(json!(["10.0.0.0/8", "172.16.0.0/12"]), "172.20.1.1"),
            json!(true)
        );
        assert_eq!(inside(json!("10.0.0.0/8"), "nope"), json!(false));
        assert!(evaluate("CIDR_CONTAINS", &[json!("10.0.0.0/33"), json!("1.1.1.1")]).is_err());
        assert!(evaluate("CIDR_CONTAINS", &[json!("nope"), json!("1.1.1.1")]).is_err());
    }

    #[test]
    fn patches() {
        let doc = json!({"a": 1, "b": {"c": [1, 2]}, "d": "x"});
        assert_eq!(
            call(
                "JSON_PATCH",
                &[
                    doc.clone(),
                    json!([
                        {"op": "replace", "path": "/a", "value": 2},
                        {"op": "add", "path": "/b/c/-", "value": 3},
                        {"op": "remove", "path": "/d"},
                        {"op": "copy", "from": "/a", "path": "/e"},
                        {"op": "test", "path": "/e", "value": 2}
                    ])
                ]
            ),
            json!({"a": 2, "b": {"c": [1, 2, 3]}, "e": 2})
        );
        assert_eq!(
            call(
                "JSON_PATCH",
                &[
                    doc.clone(),
                    json!([{"op": "replace", "path": "", "value": 7}])
                ]
            ),
            json!(7)
        );
        for bad in [
            json!([{"op": "test", "path": "/a", "value": 9}]),
            json!([{"op": "remove", "path": "/zz"}]),
            json!([{"op": "nope", "path": "/a"}]),
            json!([{"op": "remove", "path": "a"}]),
        ] {
            assert!(
                evaluate("JSON_PATCH", &[doc.clone(), bad.clone()]).is_err(),
                "{bad}"
            );
        }
        assert_eq!(
            call(
                "MERGE_PATCH",
                &[
                    json!({"a": "b", "c": {"d": "e", "f": "g"}}),
                    json!({"a": "z", "c": {"f": null}})
                ]
            ),
            json!({"a": "z", "c": {"d": "e"}})
        );
        assert_eq!(
            call("MERGE_PATCH", &[json!({"a": 1}), json!([1])]),
            json!([1])
        );
        assert_eq!(
            call("MERGE_PATCH", &[json!(null), json!({"a": {"b": null}})]),
            json!({"a": {}})
        );
        assert_eq!(
            call(
                "RENAME_KEYS",
                &[
                    json!({"fname": "Ann", "x": 1, "y": 2}),
                    json!({"fname": "first_name", "x": "y", "zz": "q"})
                ]
            ),
            json!({"first_name": "Ann", "y": 2})
        );
    }

    #[test]
    fn id_times_and_versions() {
        let u = uuid::Uuid::now_v7();
        let ms = call("UUIDV7_TIMESTAMP", &[json!(u.to_string())])
            .as_u64()
            .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert!(now - ms < 5_000, "{ms} vs {now}");
        assert_eq!(
            call(
                "UUIDV7_TIMESTAMP",
                &[json!("0190163d-8694-739b-aea5-966c26f8ad91")]
            ),
            json!(1_718_360_049_300u64)
        );
        assert_eq!(
            call(
                "UUIDV7_TIMESTAMP",
                &[json!(uuid::Uuid::new_v4().to_string())]
            ),
            Value::Null
        );
        assert_eq!(call("UUIDV7_TIMESTAMP", &[json!("nope")]), Value::Null);
        assert_eq!(
            call("ULID_TIMESTAMP", &[json!("01ARZ3NDEKTSV4RRFFQ69G5FAV")]),
            json!(1_469_922_850_259u64)
        );
        assert_eq!(call("ULID_TIMESTAMP", &[json!("x")]), Value::Null);
        assert_eq!(
            call("SEMVER_COMPARE", &[json!("1.10.0"), json!("1.9.0")]),
            json!(1)
        );
        assert_eq!(
            call("SEMVER_COMPARE", &[json!("v1.0.0+b"), json!("1.0.0")]),
            json!(0)
        );
        assert_eq!(
            call("SEMVER_COMPARE", &[json!("1.0.0-rc.1"), json!("1.0.0")]),
            json!(-1)
        );
        assert_eq!(
            call("SEMVER_COMPARE", &[json!("1.0"), json!("1.0.0")]),
            Value::Null
        );
        assert_eq!(
            call("SEMVER_SATISFIES", &[json!("1.4.2"), json!("^1.2.0")]),
            json!(true)
        );
        assert_eq!(
            call("SEMVER_SATISFIES", &[json!("junk"), json!("^1.2.0")]),
            json!(false)
        );
        assert!(evaluate("SEMVER_SATISFIES", &[json!("1.0.0"), json!("^^")]).is_err());
    }

    #[test]
    fn phones() {
        let n = |args: &[Value]| call("NORMALIZE_PHONE", args);
        // France drops the trunk 0, Italy keeps it.
        assert_eq!(
            n(&[json!("06 12 34 56 78"), json!("FR")]),
            json!("+33612345678")
        );
        assert_eq!(n(&[json!("+33 (0)6 12 34 56 78")]), json!("+33612345678"));
        assert_eq!(
            n(&[json!("06 1234 5678"), json!("IT")]),
            json!("+390612345678")
        );
        assert_eq!(
            n(&[json!("(202) 555-0143"), json!("us")]),
            json!("+12025550143")
        );
        assert_eq!(
            n(&[json!("0612345678"), json!("FR"), json!("international")]),
            json!("+33 6 12 34 56 78")
        );
        assert_eq!(n(&[json!("12"), json!("FR")]), Value::Null);
        assert_eq!(n(&[json!("0612345678")]), Value::Null);
        assert_eq!(call("IS_PHONE", &[json!("+44 20 7946 0958")]), json!(true));
        assert_eq!(call("IS_PHONE", &[json!("hello")]), json!(false));
        assert_eq!(
            call("PHONE_COUNTRY", &[json!("+44 20 7946 0958")]),
            json!("GB")
        );
        assert!(evaluate("NORMALIZE_PHONE", &[json!("1"), json!("XX")]).is_err());
    }
}
