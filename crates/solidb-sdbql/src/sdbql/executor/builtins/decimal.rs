//! Exact decimals for money (card #1139): `DEC_ADD`, `DEC_SUB`, `DEC_MUL`,
//! `DEC_DIV`, `DEC_ROUND`, `DEC_CMP` and `DEC_SUM`.
//!
//! A decimal is written as text (`"19.90"`), or as an integer; it is never a
//! float, since `0.1` already is not 0.1 once it is one. Results are text,
//! computed with up to 28 significant digits: an operation that needs more
//! is an error, never a silent rounding. The scale of a result is the one
//! the operation gives (`"19.90" + "0.10"` is `"20.00"`); `DEC_ROUND` sets
//! it.

use crate::error::{DbError, DbResult};
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::Value;

/// The names this module answers.
pub const NAMES: &[&str] = &[
    "DEC_ADD",
    "DEC_SUB",
    "DEC_MUL",
    "DEC_DIV",
    "DEC_ROUND",
    "DEC_CMP",
    "DEC_SUM",
];

/// A decimal from a value: text (`"19.90"`, `"-3"`, `"1.5e3"`) or an
/// integer. `None` for null. A float is refused: say how to pass it.
pub fn parse(name: &str, value: &Value) -> DbResult<Option<Decimal>> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => text_to_decimal(text).map(Some).ok_or_else(|| {
            DbError::ExecutionError(format!(
                "{name}: '{text}' is not a decimal (like \"19.90\")"
            ))
        }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Some(Decimal::from(i)))
            } else if let Some(u) = n.as_u64() {
                Ok(Some(Decimal::from(u)))
            } else {
                Err(DbError::ExecutionError(format!(
                    "{name}: {n} is a float, which holds no exact decimal; pass decimals as \
                     text (\"19.90\"), or TO_STRING({n}) to take the float's shortest form"
                )))
            }
        }
        other => Err(DbError::ExecutionError(format!(
            "{name}: expects a decimal as text (\"19.90\") or an integer, not {other}"
        ))),
    }
}

/// `"19.90"`, `"+3"`, `"-0.5"`, `"1.5e3"`; nothing else (no spaces inside,
/// no `,`, no `"1_000"`).
pub fn text_to_decimal(text: &str) -> Option<Decimal> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    let plain = t
        .strip_prefix(['+', '-'])
        .unwrap_or(t)
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b'.');
    if plain {
        if t.matches('.').count() > 1 || !t.bytes().any(|b| b.is_ascii_digit()) {
            return None;
        }
        return Decimal::from_str_exact(t.strip_prefix('+').unwrap_or(t)).ok();
    }
    if t.contains(['e', 'E']) {
        return Decimal::from_scientific(t.strip_prefix('+').unwrap_or(t)).ok();
    }
    None
}

fn text(d: Decimal) -> Value {
    Value::String(d.to_string())
}

fn overflow(name: &str) -> DbError {
    DbError::ExecutionError(format!(
        "{name}: the result needs more than 28 significant digits"
    ))
}

/// A rounding mode by the names `ROUND` takes; `half_even` (banker's) by
/// default.
fn strategy(name: &str, mode: Option<&Value>) -> DbResult<RoundingStrategy> {
    let Some(mode) = mode.filter(|m| !m.is_null()) else {
        return Ok(RoundingStrategy::MidpointNearestEven);
    };
    let m = mode.as_str().ok_or_else(|| {
        DbError::ExecutionError(format!("{name}: the rounding mode must be text"))
    })?;
    Ok(match m.to_ascii_lowercase().as_str() {
        "half_even" | "bankers" => RoundingStrategy::MidpointNearestEven,
        "half_up" => RoundingStrategy::MidpointAwayFromZero,
        "half_down" => RoundingStrategy::MidpointTowardZero,
        "up" => RoundingStrategy::AwayFromZero,
        "down" | "trunc" => RoundingStrategy::ToZero,
        "ceil" | "ceiling" => RoundingStrategy::ToPositiveInfinity,
        "floor" => RoundingStrategy::ToNegativeInfinity,
        other => {
            return Err(DbError::ExecutionError(format!(
                "{name}: unknown rounding mode '{other}' (half_even, half_up, half_down, up, \
                 down, ceil, floor)"
            )))
        }
    })
}

/// A scale: the digits after the point, 0 to 28.
fn scale(name: &str, value: Option<&Value>) -> DbResult<u32> {
    match value.and_then(Value::as_u64) {
        Some(s) if s <= 28 => Ok(s as u32),
        _ => Err(DbError::ExecutionError(format!(
            "{name}: the scale must be an integer from 0 to 28 (digits after the point)"
        ))),
    }
}

fn arity(name: &str, expected: &str) -> DbError {
    DbError::ExecutionError(format!("{name} takes {expected}"))
}

/// The sum of the decimals of `values`, nulls skipped.
pub fn sum_values<'a>(
    name: &str,
    values: impl IntoIterator<Item = &'a Value>,
) -> DbResult<Decimal> {
    let mut total = Decimal::ZERO;
    for v in values {
        if let Some(d) = parse(name, v)? {
            total = total.checked_add(d).ok_or_else(|| overflow(name))?;
        }
    }
    Ok(total)
}

pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    match name {
        // Null in, null out, as the arithmetic operators.
        "DEC_ADD" | "DEC_MUL" => {
            if args.len() < 2 {
                return Err(arity(name, "two decimals or more"));
            }
            let mut acc: Option<Decimal> = None;
            for a in args {
                let Some(d) = parse(name, a)? else {
                    return Ok(Some(Value::Null));
                };
                acc = Some(match acc {
                    None => d,
                    Some(x) if name == "DEC_ADD" => {
                        x.checked_add(d).ok_or_else(|| overflow(name))?
                    }
                    Some(x) => x.checked_mul(d).ok_or_else(|| overflow(name))?,
                });
            }
            Ok(Some(acc.map(text).unwrap_or(Value::Null)))
        }
        "DEC_SUB" => {
            if args.len() != 2 {
                return Err(arity(name, "2 decimals: a, b (a - b)"));
            }
            let (Some(a), Some(b)) = (parse(name, &args[0])?, parse(name, &args[1])?) else {
                return Ok(Some(Value::Null));
            };
            Ok(Some(text(a.checked_sub(b).ok_or_else(|| overflow(name))?)))
        }
        // The scale is required: a division need not end ("1" / "3").
        "DEC_DIV" => {
            if args.len() < 3 || args.len() > 4 {
                return Err(arity(name, "3-4 arguments: a, b, scale, [mode]"));
            }
            let s = scale(name, args.get(2))?;
            let mode = strategy(name, args.get(3))?;
            let (Some(a), Some(b)) = (parse(name, &args[0])?, parse(name, &args[1])?) else {
                return Ok(Some(Value::Null));
            };
            if b.is_zero() {
                return Err(DbError::ExecutionError(format!("{name}: division by zero")));
            }
            let q = a.checked_div(b).ok_or_else(|| overflow(name))?;
            Ok(Some(text(q.round_dp_with_strategy(s, mode))))
        }
        "DEC_ROUND" => {
            if args.len() < 2 || args.len() > 3 {
                return Err(arity(name, "2-3 arguments: a, scale, [mode]"));
            }
            let s = scale(name, args.get(1))?;
            let mode = strategy(name, args.get(2))?;
            let Some(a) = parse(name, &args[0])? else {
                return Ok(Some(Value::Null));
            };
            // Always that many digits after the point: "20" → "20.00".
            let mut r = a.round_dp_with_strategy(s, mode);
            r.rescale(s);
            Ok(Some(text(r)))
        }
        "DEC_CMP" => {
            if args.len() != 2 {
                return Err(arity(name, "2 decimals: a, b"));
            }
            let (Some(a), Some(b)) = (parse(name, &args[0])?, parse(name, &args[1])?) else {
                return Ok(Some(Value::Null));
            };
            Ok(Some(Value::from(a.cmp(&b) as i64)))
        }
        "DEC_SUM" => {
            if args.len() != 1 {
                return Err(arity(name, "1 array"));
            }
            match &args[0] {
                Value::Null => Ok(Some(Value::Null)),
                Value::Array(items) => Ok(Some(text(sum_values(name, items)?))),
                other => Err(DbError::ExecutionError(format!(
                    "{name}: expects an array, not {other}"
                ))),
            }
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args).unwrap().unwrap()
    }

    #[test]
    fn sums_are_exact() {
        assert_eq!(call("DEC_ADD", &[json!("0.1"), json!("0.2")]), json!("0.3"));
        assert_eq!(
            call("DEC_ADD", &[json!("19.90"), json!("0.10")]),
            json!("20.00")
        );
        assert_eq!(
            call("DEC_ADD", &[json!("1"), json!(2), json!("-0.5")]),
            json!("2.5")
        );
        assert_eq!(
            call("DEC_SUB", &[json!("10"), json!("0.01")]),
            json!("9.99")
        );
        assert_eq!(call("DEC_MUL", &[json!("19.90"), json!(3)]), json!("59.70"));
        assert_eq!(
            call("DEC_MUL", &[json!("19.90"), json!("0.2")]),
            json!("3.980")
        );
        assert_eq!(
            call("DEC_ADD", &[json!("1.5e3"), json!("+1")]),
            json!("1501")
        );
        // Ten thousand times 0.01: one hundred, to the cent.
        let cents: Vec<Value> = (0..10_000).map(|_| json!("0.01")).collect();
        assert_eq!(call("DEC_SUM", &[Value::Array(cents)]), json!("100.00"));
        assert_eq!(
            call("DEC_SUM", &[json!(["1.10", null, "2"])]),
            json!("3.10")
        );
    }

    #[test]
    fn nulls_pass_and_floats_are_refused() {
        assert_eq!(call("DEC_ADD", &[json!("1"), Value::Null]), Value::Null);
        assert_eq!(call("DEC_ROUND", &[Value::Null, json!(2)]), Value::Null);
        assert!(evaluate("DEC_ADD", &[json!(0.1), json!("1")]).is_err());
        for bad in ["", "1,5", "1.2.3", "abc", "1 000", ".", "-"] {
            assert!(
                evaluate("DEC_ADD", &[json!(bad), json!("1")]).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn division_and_rounding() {
        assert_eq!(
            call("DEC_DIV", &[json!("1"), json!("3"), json!(4)]),
            json!("0.3333")
        );
        assert_eq!(
            call("DEC_DIV", &[json!("2"), json!("3"), json!(2)]),
            json!("0.67")
        );
        // Half a cent, in each mode.
        let r = |a: &str, mode: &str| call("DEC_ROUND", &[json!(a), json!(2), json!(mode)]);
        assert_eq!(
            call("DEC_ROUND", &[json!("0.125"), json!(2)]),
            json!("0.12")
        );
        assert_eq!(r("0.125", "half_even"), json!("0.12"));
        assert_eq!(r("0.135", "half_even"), json!("0.14"));
        assert_eq!(r("0.125", "half_up"), json!("0.13"));
        assert_eq!(r("-0.125", "half_up"), json!("-0.13"));
        assert_eq!(r("0.125", "half_down"), json!("0.12"));
        assert_eq!(r("0.121", "up"), json!("0.13"));
        assert_eq!(r("0.129", "down"), json!("0.12"));
        assert_eq!(r("-0.121", "ceil"), json!("-0.12"));
        assert_eq!(r("-0.121", "floor"), json!("-0.13"));
        // The scale is kept: "20" → "20.00".
        assert_eq!(call("DEC_ROUND", &[json!("20"), json!(2)]), json!("20.00"));
        assert!(evaluate("DEC_DIV", &[json!("1"), json!("0"), json!(2)]).is_err());
        assert!(evaluate("DEC_DIV", &[json!("1"), json!("3")]).is_err());
        assert!(evaluate("DEC_ROUND", &[json!("1"), json!(2), json!("nope")]).is_err());
    }

    #[test]
    fn an_invoice_by_the_cent() {
        // 3 × 19.90 excl. tax, VAT 20 %, total.
        let net = call("DEC_MUL", &[json!("19.90"), json!(3)]);
        let vat = call(
            "DEC_ROUND",
            &[call("DEC_MUL", &[net.clone(), json!("0.20")]), json!(2)],
        );
        let total = call("DEC_ADD", &[net.clone(), vat.clone()]);
        assert_eq!(
            (net, vat, total),
            (json!("59.70"), json!("11.94"), json!("71.64"))
        );
    }

    #[test]
    fn comparison_and_overflow() {
        assert_eq!(call("DEC_CMP", &[json!("2.50"), json!("2.5")]), json!(0));
        assert_eq!(call("DEC_CMP", &[json!("10"), json!("9.99")]), json!(1));
        assert_eq!(call("DEC_CMP", &[json!("-1"), json!("0")]), json!(-1));
        let big = "9".repeat(28);
        assert!(evaluate("DEC_MUL", &[json!(big.clone()), json!(big)]).is_err());
    }
}
