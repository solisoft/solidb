use serde_json::Value;
use std::borrow::Cow;

/// Append `n` as AQL prints it: an integral finite float prints without a
/// fractional part (`2.0` → `"2"`), everything else as serde_json does.
#[inline]
fn write_number(out: &mut String, n: &serde_json::Number) {
    use std::fmt::Write;
    if n.is_f64() {
        if let Some(f) = n.as_f64() {
            // Below 2^53 every integral f64 is exactly representable as i64.
            if f.is_finite() && f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 {
                let _ = write!(out, "{}", f as i64);
                return;
            }
        }
    }
    let _ = write!(out, "{}", n);
}

/// Append the string form of `v`: strings verbatim, null as nothing,
/// numbers per `write_number`, arrays and objects as JSON.
#[inline]
pub fn write_value(out: &mut String, v: &Value) {
    match v {
        Value::String(s) => out.push_str(s),
        Value::Number(n) => write_number(out, n),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Null => {}
        other => out.push_str(&serde_json::to_string(other).unwrap_or_default()),
    }
}

/// String form of `v` (see [`write_value`]).
#[inline]
pub fn stringify(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => {
            let mut out = String::new();
            write_value(&mut out, other);
            out
        }
    }
}

/// Like [`stringify`], but borrows when `v` already is a string.
#[inline]
pub fn text_of(v: &Value) -> Cow<'_, str> {
    match v {
        Value::String(s) => Cow::Borrowed(s.as_str()),
        other => Cow::Owned(stringify(other)),
    }
}
