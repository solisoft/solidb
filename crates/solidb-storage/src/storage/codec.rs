//! The order-preserving key codec of the regular indexes (hash,
//! persistent, bloom, cuckoo), and of the equality hash joins.
//!
//! Byte order of `encode_key(a)` and `encode_key(b)` is SDBQL's order of `a`
//! and `b` (`compare_values`), and equal keys are equal values
//! (`values_equal`). No key is the prefix of another, so an entry key
//! `idx:<name>:<hex(v1)>_<hex(v2)>:<doc>` sorts by its values whatever
//! follows them. Each type opens with its rank, as `compare_values` ranks
//! them:
//!
//! - `01` null, `02 00|01` false/true;
//! - `03` + the number as a sortable f64. A number of magnitude 2^53 or more
//!   is the f64 at or below it, then on two bytes what the integer exceeds
//!   it by: integers beyond 2^53 (snowflake ids) stay apart, and every key
//!   of that range has the same length. `-0.0` is `0`;
//! - `04` + the UTF-8 bytes, `00` written `01 01` and `01` written `01 02`,
//!   then `00`;
//! - `05` + each element's key, then `00` (shorter arrays first, as
//!   `compare_values` has it);
//! - `06` + each key as `01 <escaped bytes> 00`, then `00`, then each
//!   value's key in key order, then `00`.
//!
//! Version 2 of the codec (card #1190). Version 1 put `-0.0` apart from `0`,
//! gave integers beyond 2^53 their f64 (two different ids one key), did not
//! escape NUL, and wrote arrays and objects as JSON text (`[10]` before
//! `[9]`, `[1]` apart from `[1.0]`). Every other value has the same key in
//! both; `index_codec_migration` rebuilds the indexes holding one that does
//! not.

use serde_json::Value;

/// The codec version new indexes are built with ([`crate::storage::index::Index::codec`]).
pub const CODEC_VERSION: u8 = 2;

/// 2^53: from here up an f64 no longer holds every integer.
const EXACT_LIMIT: f64 = 9_007_199_254_740_992.0;

/// Encode a value into a binary-comparable key.
pub fn encode_key(value: &Value) -> Vec<u8> {
    let mut key = Vec::with_capacity(match value {
        Value::String(s) => s.len() + 2,
        _ => 11,
    });
    encode_into(value, &mut key);
    key
}

fn encode_into(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Null => out.push(0x01),
        Value::Bool(b) => {
            out.push(0x02);
            out.push(u8::from(*b));
        }
        Value::Number(n) => {
            out.push(0x03);
            encode_number(n, out);
        }
        Value::String(s) => {
            out.push(0x04);
            encode_text(s, out);
        }
        Value::Array(items) => {
            out.push(0x05);
            for item in items {
                encode_into(item, out);
            }
            out.push(0x00);
        }
        Value::Object(map) => {
            out.push(0x06);
            for key in map.keys() {
                out.push(0x01);
                encode_text(key, out);
            }
            out.push(0x00);
            for value in map.values() {
                encode_into(value, out);
            }
            out.push(0x00);
        }
    }
}

/// The text's bytes with `00` and `01` escaped, then `00`.
fn encode_text(text: &str, out: &mut Vec<u8>) {
    for b in text.bytes() {
        match b {
            0x00 => out.extend_from_slice(&[0x01, 0x01]),
            0x01 => out.extend_from_slice(&[0x01, 0x02]),
            b => out.push(b),
        }
    }
    out.push(0x00);
}

fn encode_number(n: &serde_json::Number, out: &mut Vec<u8>) {
    let (f, rest) = if let Some(i) = n.as_i64() {
        integer_parts(i128::from(i))
    } else if let Some(u) = n.as_u64() {
        integer_parts(i128::from(u))
    } else {
        (n.as_f64().unwrap_or(0.0), 0)
    };
    // -0.0 == 0 in SDBQL: one key.
    let f = if f == 0.0 { 0.0 } else { f };
    out.extend_from_slice(&encode_f64(f));
    if f.abs() >= EXACT_LIMIT {
        out.extend_from_slice(&rest.to_be_bytes());
    }
}

/// The f64 at or below `i`, and what `i` exceeds it by (below 2^12 for any
/// i64 or u64).
fn integer_parts(i: i128) -> (f64, u16) {
    let mut f = i as f64;
    if f as i128 > i {
        f = next_below(f);
    }
    let rest = i - f as i128;
    (f, u16::try_from(rest).unwrap_or(u16::MAX))
}

/// The largest f64 below `f` (`f` non-zero and finite).
fn next_below(f: f64) -> f64 {
    let bits = f.to_bits();
    if f > 0.0 {
        f64::from_bits(bits - 1)
    } else {
        f64::from_bits(bits + 1)
    }
}

/// Decode a key back into a value: numbers come back as the f64 they are,
/// or the integer, beyond 2^53. `None` for bytes no key has.
pub fn decode_key(bytes: &[u8]) -> Option<Value> {
    let mut at = 0;
    let value = decode_at(bytes, &mut at)?;
    (at == bytes.len()).then_some(value)
}

fn decode_at(bytes: &[u8], at: &mut usize) -> Option<Value> {
    let tag = *bytes.get(*at)?;
    *at += 1;
    Some(match tag {
        0x01 => Value::Null,
        0x02 => {
            let b = *bytes.get(*at)?;
            *at += 1;
            Value::Bool(b == 0x01)
        }
        0x03 => {
            let raw: [u8; 8] = bytes.get(*at..*at + 8)?.try_into().ok()?;
            *at += 8;
            let f = decode_f64(raw);
            if f.abs() >= EXACT_LIMIT {
                let rest: [u8; 2] = bytes.get(*at..*at + 2)?.try_into().ok()?;
                *at += 2;
                let rest = u16::from_be_bytes(rest);
                // Only an integer of an i64 or a u64 has a remainder; any
                // other f64 of this range is the value itself (and bytes
                // no key holds, such as an infinity, are refused).
                if rest == 0 || f.abs() > 18_446_744_073_709_551_616.0 {
                    if rest != 0 {
                        return None;
                    }
                    serde_json::Number::from_f64(f).map(Value::Number)?
                } else {
                    let i = (f as i128).checked_add(i128::from(rest))?;
                    if let Ok(i) = i64::try_from(i) {
                        Value::from(i)
                    } else {
                        Value::from(u64::try_from(i).ok()?)
                    }
                }
            } else {
                serde_json::Number::from_f64(f).map(Value::Number)?
            }
        }
        0x04 => Value::String(decode_text(bytes, at)?),
        0x05 => {
            let mut items = Vec::new();
            while *bytes.get(*at)? != 0x00 {
                items.push(decode_at(bytes, at)?);
            }
            *at += 1;
            Value::Array(items)
        }
        0x06 => {
            let mut keys = Vec::new();
            while *bytes.get(*at)? == 0x01 {
                *at += 1;
                keys.push(decode_text(bytes, at)?);
            }
            if *bytes.get(*at)? != 0x00 {
                return None;
            }
            *at += 1;
            let mut map = serde_json::Map::new();
            for key in keys {
                map.insert(key, decode_at(bytes, at)?);
            }
            if *bytes.get(*at)? != 0x00 {
                return None;
            }
            *at += 1;
            Value::Object(map)
        }
        _ => return None,
    })
}

/// Text written by [`encode_text`], from `at` through its closing `00`.
pub(crate) fn decode_text(bytes: &[u8], at: &mut usize) -> Option<String> {
    let mut out = Vec::new();
    loop {
        match *bytes.get(*at)? {
            0x00 => {
                *at += 1;
                break;
            }
            0x01 => {
                let escaped = *bytes.get(*at + 1)?;
                out.push(match escaped {
                    0x01 => 0x00,
                    0x02 => 0x01,
                    _ => return None,
                });
                *at += 2;
            }
            b => {
                out.push(b);
                *at += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Whether a key written by version 1 of the codec decodes to a value
/// whose version 2 key differs: `-0.0`, a number of magnitude 2^53 or more,
/// a string holding `00` or `01`, an array or an object. `bytes` is one
/// value's key (one field of a compound entry).
pub fn v1_key_differs(bytes: &[u8]) -> bool {
    match bytes {
        [0x03, raw @ ..] if raw.len() == 8 => {
            let raw: [u8; 8] = raw.try_into().expect("eight bytes");
            let f = decode_f64(raw);
            (f == 0.0 && f.is_sign_negative()) || f.abs() >= EXACT_LIMIT
        }
        // `04 <utf-8> 00`: any other 00, or a 01, is in the text.
        [0x04, body @ .., 0x00] => body.iter().any(|b| *b <= 0x01),
        [0x05, ..] => true,
        _ => false,
    }
}

/// Encode f64 to binary-comparable bytes
fn encode_f64(val: f64) -> [u8; 8] {
    let mut bits = val.to_bits();
    if bits & 0x8000_0000_0000_0000 != 0 {
        bits = !bits;
    } else {
        bits ^= 0x8000_0000_0000_0000;
    }
    bits.to_be_bytes()
}

/// Decode binary-comparable bytes to f64
fn decode_f64(arr: [u8; 8]) -> f64 {
    let mut bits = u64::from_be_bytes(arr);
    if bits & 0x8000_0000_0000_0000 != 0 {
        bits ^= 0x8000_0000_0000_0000;
    } else {
        bits = !bits;
    }
    f64::from_bits(bits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_encode_decode_null() {
        let value = Value::Null;
        let encoded = encode_key(&value);
        let decoded = decode_key(&encoded);
        assert_eq!(decoded, Some(Value::Null));
    }

    #[test]
    fn test_encode_decode_bool() {
        let true_val = Value::Bool(true);
        let false_val = Value::Bool(false);

        let encoded_true = encode_key(&true_val);
        let encoded_false = encode_key(&false_val);

        assert_eq!(decode_key(&encoded_true), Some(Value::Bool(true)));
        assert_eq!(decode_key(&encoded_false), Some(Value::Bool(false)));

        // false should sort before true
        assert!(encoded_false < encoded_true);
    }

    #[test]
    fn test_encode_decode_numbers() {
        let values = vec![
            json!(-100.5),
            json!(-1),
            json!(0),
            json!(1),
            json!(42),
            json!(100.5),
            json!(1000000),
        ];

        for v in &values {
            let encoded = encode_key(v);
            let decoded = decode_key(&encoded);
            // Numbers might have precision differences, check approximately
            assert!(decoded.is_some());
            if let (Some(orig), Some(dec)) = (v.as_f64(), decoded.as_ref().and_then(|d| d.as_f64()))
            {
                assert!((orig - dec).abs() < 1e-10);
            }
        }
    }

    #[test]
    fn test_encode_decode_strings() {
        let values = vec!["", "hello", "world", "abc123", "🦀 Rust"];

        for s in values {
            let value = Value::String(s.to_string());
            let encoded = encode_key(&value);
            let decoded = decode_key(&encoded);
            assert_eq!(decoded, Some(Value::String(s.to_string())));
        }
    }

    #[test]
    fn test_encode_decode_array() {
        let value = json!([1, 2, 3]);
        let encoded = encode_key(&value);
        let decoded = decode_key(&encoded);
        assert!(decoded.is_some());
    }

    #[test]
    fn test_encode_decode_object() {
        let value = json!({"key": "value"});
        let encoded = encode_key(&value);
        let decoded = decode_key(&encoded);
        assert!(decoded.is_some());
    }

    /// The cases card #1190 found, each now in SDBQL's order.
    #[test]
    fn version_2_orders_as_sdbql() {
        let k = |v: Value| encode_key(&v);
        assert_eq!(k(json!(-0.0)), k(json!(0)));
        assert_eq!(k(json!(1)), k(json!(1.0)));
        assert!(k(json!(9007199254740992u64)) < k(json!(9007199254740993u64)));
        assert_eq!(k(json!(9007199254740992u64)), k(json!(9007199254740992.0)));
        assert!(k(json!(-9007199254740993i64)) < k(json!(-9007199254740992i64)));
        assert!(k(json!(u64::MAX - 1)) < k(json!(u64::MAX)));
        assert!(k(json!(i64::MIN)) < k(json!(i64::MIN + 1)));
        assert!(k(json!([9])) < k(json!([10])));
        assert_eq!(k(json!([1, {"a": 2}])), k(json!([1.0, {"a": 2.0}])));
        assert!(k(json!([1])) < k(json!([1, null])));
        assert!(k(json!("a")) < k(json!("a\u{0}b")));
        assert!(k(json!("a\u{0}")) < k(json!("a\u{1}")));
        assert!(k(json!({"a": 2})) < k(json!({"b": 1})));
        assert!(k(json!({"a": 1})) < k(json!({"a": 1, "b": 0})));
        assert!(k(json!([{"z": 1}])) < k(json!({})));
        for v in [
            json!(9007199254740993u64),
            json!(-9007199254740993i64),
            json!(u64::MAX),
            json!("x\u{0}\u{1}y"),
            json!([[1.5, "a"], {"k": [null]}]),
        ] {
            assert_eq!(decode_key(&encode_key(&v)), Some(v.clone()), "{v}");
        }
        assert!(v1_key_differs(&[0x05, b'[', b']', 0x00]));
        assert!(!v1_key_differs(&encode_key(&json!("plain"))));
        assert!(!v1_key_differs(&encode_key(&json!(12.5))));
    }

    /// Integers no f64 holds, around every power of two up to 2^64: each has
    /// its own key, in order, and comes back exactly. Off by one step, an
    /// index silently misses a document or returns another's.
    #[test]
    fn integers_past_an_f64_keep_their_order_and_value() {
        let mut ints: Vec<i128> = Vec::new();
        for power in 52..=64 {
            for d in -5i128..=5 {
                ints.push((1i128 << power) + d);
                ints.push(-(1i128 << power) + d);
            }
        }
        ints.retain(|i| i64::try_from(*i).is_ok() || u64::try_from(*i).is_ok());
        ints.sort_unstable();
        ints.dedup();
        let value = |i: i128| match i64::try_from(i) {
            Ok(i) => json!(i),
            Err(_) => json!(i as u64),
        };
        let keys: Vec<Vec<u8>> = ints.iter().map(|i| encode_key(&value(*i))).collect();
        for (n, pair) in keys.windows(2).enumerate() {
            assert!(pair[0] < pair[1], "{} and {}", ints[n], ints[n + 1]);
        }
        for (i, key) in ints.iter().zip(&keys) {
            let back = decode_key(key).unwrap();
            let same = back == value(*i) || back.as_f64() == Some(*i as f64);
            assert!(same, "{i} came back as {back}");
            // One that is no f64 comes back as the integer.
            if (*i as f64) as i128 != *i {
                assert_eq!(back, value(*i));
            }
        }
        // Past every integer: the f64 itself, and never with a remainder.
        for f in [2f64.powi(64), 2f64.powi(70), -(2f64.powi(64)), 1e300] {
            let mut key = encode_key(&json!(f));
            assert_eq!(decode_key(&key), Some(json!(f)));
            *key.last_mut().unwrap() = 1;
            assert_eq!(decode_key(&key), None, "{f}");
        }
    }

    /// Found by the `index_codec` fuzz target (card #1178): a number key
    /// whose f64 lies past every integer, with a remainder, overflowed the
    /// addition. Bytes no key holds decode to nothing.
    #[test]
    fn decoding_foreign_bytes_never_panics() {
        let crash = [
            0x03, 0xff, 0x00, 0x00, 0x01, 0x00, 0x60, 0xff, 0xd1, 0xd1, 0xd1, 0xd1, 0xd1, 0x00,
        ];
        assert_eq!(decode_key(&crash), None);
        let mut infinity = vec![0x03];
        infinity.extend_from_slice(&encode_f64(f64::INFINITY));
        infinity.extend_from_slice(&[0x00, 0x07]);
        assert_eq!(decode_key(&infinity), None);
    }

    #[test]
    fn test_sort_order_types() {
        // Sort order: Null < Bool < Number < String < Complex
        let null = encode_key(&Value::Null);
        let bool_val = encode_key(&Value::Bool(false));
        let number = encode_key(&json!(0));
        let string = encode_key(&json!("a"));
        let array = encode_key(&json!([]));

        assert!(null < bool_val);
        assert!(bool_val < number);
        assert!(number < string);
        assert!(string < array);
    }

    #[test]
    fn test_sort_order_numbers() {
        let neg_big = encode_key(&json!(-1000));
        let neg_small = encode_key(&json!(-1));
        let zero = encode_key(&json!(0));
        let pos_small = encode_key(&json!(1));
        let pos_big = encode_key(&json!(1000));

        assert!(neg_big < neg_small);
        assert!(neg_small < zero);
        assert!(zero < pos_small);
        assert!(pos_small < pos_big);
    }

    #[test]
    fn test_sort_order_strings() {
        let a = encode_key(&json!("a"));
        let b = encode_key(&json!("b"));
        let aa = encode_key(&json!("aa"));
        let ab = encode_key(&json!("ab"));

        assert!(a < aa);
        assert!(a < b);
        assert!(aa < ab);
        assert!(ab < b);
    }

    #[test]
    fn test_decode_empty() {
        assert_eq!(decode_key(&[]), None);
    }

    #[test]
    fn test_decode_invalid_type() {
        assert_eq!(decode_key(&[0xFF]), None);
    }

    #[test]
    fn test_decode_truncated_bool() {
        // Only type byte, no value byte
        assert_eq!(decode_key(&[0x02]), None);
    }

    #[test]
    fn test_decode_truncated_number() {
        // Type byte but not enough bytes for f64
        assert_eq!(decode_key(&[0x03, 0x00, 0x00]), None);
    }

    #[test]
    fn test_f64_roundtrip() {
        let values = vec![-1.0, 0.0, 1.0, std::f64::consts::PI, -std::f64::consts::E];
        for v in values {
            let encoded = encode_f64(v);
            let decoded = decode_f64(encoded);
            assert!((v - decoded).abs() < 1e-15);
        }
    }
}
