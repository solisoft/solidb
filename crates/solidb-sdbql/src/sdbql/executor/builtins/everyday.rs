//! What queries otherwise write by hand every time: `SAFE_DIV`,
//! `COALESCE_EMPTY`, `BLANK_TO_NULL`, `COMPACT`, `FLATTEN_OBJECT`,
//! `UNFLATTEN_OBJECT`, and for network logs `IS_IP`, `IS_IPV6`,
//! `CIDR_CONTAINS`.

use crate::error::{DbError, DbResult};
use crate::sdbql::executor::helpers::evaluate_binary_op;
use crate::sdbql::BinaryOperator;
use serde_json::{Map, Value};
use std::net::{IpAddr, Ipv6Addr};

/// The names this module answers.
pub const NAMES: &[&str] = &[
    "SAFE_DIV",
    "COALESCE_EMPTY",
    "BLANK_TO_NULL",
    "COMPACT",
    "FLATTEN_OBJECT",
    "UNFLATTEN_OBJECT",
    "IS_IP",
    "IS_IPV6",
    "CIDR_CONTAINS",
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
        _ => return Ok(None),
    }))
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
}
