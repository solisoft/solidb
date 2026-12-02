//! Laws that hold for every input, checked on generated ones (card #1176).
//!
//! Each property is a law the code relies on somewhere else: the index
//! codec has to sort as SDBQL compares, a hash has to agree with equality,
//! a merge has to give what one pass gives. A failure prints the smallest
//! input proptest could shrink it to; keep it as a fixed case next to the
//! fix (proptest also stores the seed under `proptest-regressions/`, which
//! is committed).
//!
//! `PROPTEST_CASES` raises the number of cases (256 by default).

use std::cmp::Ordering;

use proptest::prelude::*;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};
use solidb_sdbql::sdbql::executor::builtins::{decimal, everyday};
use solidb_sdbql::sdbql::executor::{compare_values, hash_value, values_equal};
use solidb_sdbql::storage::codec::{decode_key, encode_key};
use solidb_sdbql::storage::Collection;
use solidb_types::ExactSum;

// ---------------------------------------------------------------- values

/// Strings with the awkward characters: empty, NUL, accents, astral.
fn text() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        "[a-c]{0,4}",
        "[a-c\u{0}é\u{1F980}]{0,5}",
        any::<String>().prop_map(|s| s.chars().take(8).collect()),
    ]
}

/// Numbers as JSON holds them: small and large integers, floats, -0.0.
fn number() -> impl Strategy<Value = Value> {
    prop_oneof![
        (-20i64..20).prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        (-1e6f64..1e6).prop_map(|f| json!(f)),
        any::<f64>()
            .prop_filter("finite", |f| f.is_finite())
            .prop_map(|f| json!(f)),
        Just(json!(-0.0)),
        Just(json!(0.0)),
        // Neighbours around 2^53, where an i64 stops fitting an f64.
        (-3i64..3).prop_map(|d| Value::from((1i64 << 53) + d)),
    ]
}

fn scalar() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        number(),
        text().prop_map(Value::String),
    ]
}

/// Any JSON value, nested a few levels.
fn value() -> impl Strategy<Value = Value> {
    scalar().prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::btree_map("[a-c]{0,2}", inner, 0..4)
                .prop_map(|m| Value::Object(m.into_iter().collect::<Map<_, _>>())),
        ]
    })
}

// ------------------------------------------------- comparison and hashing

proptest! {
    /// SORT and every ordered structure lean on compare_values being a
    /// total order that agrees with `==`.
    #[test]
    fn compare_values_is_a_total_order_that_agrees_with_equality(
        a in value(), b in value(), c in value()
    ) {
        let ab = compare_values(&a, &b);
        prop_assert_eq!(ab, compare_values(&b, &a).reverse(), "antisymmetric");
        prop_assert_eq!(compare_values(&a, &a), Ordering::Equal, "reflexive");
        if ab != Ordering::Greater && compare_values(&b, &c) != Ordering::Greater {
            prop_assert_ne!(compare_values(&a, &c), Ordering::Greater, "transitive");
        }
        prop_assert_eq!(ab == Ordering::Equal, values_equal(&a, &b), "== and SORT agree");
    }

    /// COLLECT, DISTINCT and the hash joins group by hash_value: values
    /// that are equal must hash alike.
    #[test]
    fn equal_values_hash_alike(a in value(), b in value()) {
        if values_equal(&a, &b) {
            prop_assert_eq!(hash_value(&a), hash_value(&b));
        }
    }
}

// ------------------------------------------------------------ index keys

/// The bytes a persistent index stores for `values`, before the document
/// key: what a range scan walks in order.
fn index_key(values: &[Value]) -> Vec<u8> {
    Collection::idx_entry_key("i", values, "")
}

fn index_order_law(a: &[Value], b: &[Value]) -> Result<(), TestCaseError> {
    let want = a
        .iter()
        .zip(b)
        .map(|(x, y)| compare_values(x, y))
        .find(|o| *o != Ordering::Equal)
        .unwrap_or(Ordering::Equal);
    prop_assert_eq!(index_key(a).cmp(&index_key(b)), want, "{:?} vs {:?}", a, b);
    Ok(())
}

proptest! {
    /// A range or SORT served by a persistent index reads its entries in
    /// key order, so that order must be SDBQL's, field after field, and
    /// equal keys must mean equal values (or a unique index refuses a value
    /// SDBQL calls different, and accepts one it calls the same).
    #[test]
    fn index_keys_sort_as_sdbql_compares(
        a in prop::collection::vec(scalar(), 1..3),
        b in prop::collection::vec(scalar(), 1..3),
    ) {
        let n = a.len().min(b.len());
        index_order_law(&a[..n], &b[..n])?;
    }

    #[test]
    fn index_keys_decode_to_their_value(v in value()) {
        let back = decode_key(&encode_key(&v)).expect("decodes");
        prop_assert!(values_equal(&back, &v), "{:?} came back as {:?}", v, back);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
    /// The same law on every value: -0.0, integers beyond 2^53, arrays,
    /// objects and NUL included (card #1190, codec version 2).
    #[test]
    fn index_keys_sort_as_sdbql_compares_on_every_value(
        a in prop::collection::vec(value(), 1..3),
        b in prop::collection::vec(value(), 1..3),
    ) {
        let n = a.len().min(b.len());
        index_order_law(&a[..n], &b[..n])?;
    }
}

// -------------------------------------------------------------- decimals

/// Decimals of up to 18 digits, 0 to 6 of them after the point, either sign.
fn dec() -> impl Strategy<Value = Decimal> {
    (any::<i64>(), 0u32..7).prop_map(|(m, scale)| Decimal::new(m % 1_000_000_000_000_000, scale))
}

fn call_dec(name: &str, args: &[Value]) -> Value {
    decimal::evaluate(name, args)
        .expect("no error")
        .expect("a DEC_ function")
}

fn as_decimal(v: &Value) -> Decimal {
    v.as_str().expect("decimal text").parse().expect("parses")
}

proptest! {
    /// DEC_ADD, DEC_SUB and DEC_MUL are rust_decimal's exact arithmetic,
    /// whatever the text form ("2.50", "-0.0") of their arguments.
    #[test]
    fn dec_arithmetic_is_exact(a in dec(), b in dec()) {
        let (ta, tb) = (Value::String(a.to_string()), Value::String(b.to_string()));
        prop_assert_eq!(as_decimal(&call_dec("DEC_ADD", &[ta.clone(), tb.clone()])), a + b);
        prop_assert_eq!(as_decimal(&call_dec("DEC_SUB", &[ta.clone(), tb.clone()])), a - b);
        if let Some(p) = a.checked_mul(b) {
            prop_assert_eq!(as_decimal(&call_dec("DEC_MUL", &[ta, tb])), p);
        }
    }

    /// SORT DEC_KEY(x) sorts as the decimals do, and equal decimals
    /// ("2.5", "2.50") share a key.
    #[test]
    fn dec_key_sorts_as_the_decimals(a in dec(), b in dec()) {
        let key = |d: Decimal| call_dec("DEC_KEY", &[Value::String(d.to_string())]);
        let (ka, kb) = (key(a), key(b));
        prop_assert_eq!(ka.as_str().unwrap().cmp(kb.as_str().unwrap()), a.cmp(&b), "{} vs {}", a, b);
    }
}

// ---------------------------------------------------------------- semver

fn version() -> impl Strategy<Value = String> {
    let core = (0u64..4, 0u64..4, 0u64..12);
    let pre = prop::option::of(prop::collection::vec(
        prop_oneof!["[a-c]{1,3}", (0u64..12).prop_map(|n| n.to_string())],
        1..3,
    ));
    let build = prop::option::of("[a-z0-9]{1,4}");
    (core, pre, build).prop_map(|((x, y, z), pre, build)| {
        let mut s = format!("{x}.{y}.{z}");
        if let Some(p) = pre {
            s.push('-');
            s.push_str(&p.join("."));
        }
        if let Some(b) = build {
            s.push('+');
            s.push_str(&b);
        }
        s
    })
}

fn semver_cmp(a: &str, b: &str) -> i64 {
    everyday::evaluate("SEMVER_COMPARE", &[json!(a), json!(b)])
        .unwrap()
        .unwrap()
        .as_i64()
        .expect("both versions parse")
}

proptest! {
    /// SEMVER_COMPARE is a total preorder (build metadata ties), which
    /// SORT and MAX over versions need.
    #[test]
    fn semver_compare_is_a_total_order(a in version(), b in version(), c in version()) {
        prop_assert_eq!(semver_cmp(&a, &b), -semver_cmp(&b, &a));
        if semver_cmp(&a, &b) <= 0 && semver_cmp(&b, &c) <= 0 {
            prop_assert!(semver_cmp(&a, &c) <= 0, "{} <= {} <= {}", a, b, c);
        }
        let strip = |s: &str| s.split('+').next().unwrap().to_string();
        prop_assert_eq!(semver_cmp(&a, &strip(&a)), 0, "build metadata is ignored");
    }
}

// ------------------------------------------------------- object functions

fn call(name: &str, args: &[Value]) -> Value {
    everyday::evaluate(name, args).unwrap().unwrap()
}

/// Objects whose flattened keys cannot collide: no separator in the keys,
/// and no empty object (FLATTEN_OBJECT keeps `{}` as a value, which
/// UNFLATTEN_OBJECT gives back as is).
fn plain_object() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        (-5i64..5).prop_map(Value::from),
        "[xy]{0,2}".prop_map(Value::String)
    ];
    leaf.prop_recursive(3, 16, 3, |inner| {
        prop::collection::btree_map("[a-c]{1,2}", inner, 1..4)
            .prop_map(|m| Value::Object(m.into_iter().collect::<Map<_, _>>()))
    })
    .prop_filter("an object", Value::is_object)
}

proptest! {
    #[test]
    fn unflatten_undoes_flatten(o in plain_object()) {
        let flat = call("FLATTEN_OBJECT", std::slice::from_ref(&o));
        prop_assert!(flat.as_object().unwrap().values().all(|v| !v.is_object()));
        prop_assert_eq!(call("UNFLATTEN_OBJECT", &[flat]), o);
    }

    /// RFC 7386: an empty patch changes nothing, a patch applied twice is
    /// applied once, and the patch's non-null leaves are in the result.
    #[test]
    fn merge_patch_laws(doc in plain_object(), patch in plain_object()) {
        prop_assert_eq!(call("MERGE_PATCH", &[doc.clone(), json!({})]), doc.clone());
        let once = call("MERGE_PATCH", &[doc.clone(), patch.clone()]);
        prop_assert_eq!(call("MERGE_PATCH", &[once.clone(), patch.clone()]), once.clone());
        for (k, v) in patch.as_object().unwrap() {
            if !v.is_null() && !v.is_object() {
                prop_assert_eq!(&once[k], v);
            }
        }
    }

    /// RFC 6902: adding a member and removing it gives the document back;
    /// a `test` of a value that is there passes.
    #[test]
    fn json_patch_add_then_remove_is_identity(doc in plain_object(), v in scalar()) {
        let path = "/zz_new";
        let ops = json!([{"op": "add", "path": path, "value": v}, {"op": "test", "path": path, "value": v}, {"op": "remove", "path": path}]);
        prop_assert_eq!(call("JSON_PATCH", &[doc.clone(), ops]), doc);
    }
}

// ------------------------------------------------------------- exact sums

/// Doubles m · 2^e on a grid fine enough to be exact in an i128 scaled by
/// 2^40, so the true sum is known exactly.
fn grid_double() -> impl Strategy<Value = (i128, f64)> {
    (-(1i64 << 40)..(1i64 << 40), -40i32..30).prop_map(|(m, e)| {
        let scaled = (m as i128) << (e + 40);
        (scaled, m as f64 * 2f64.powi(e))
    })
}

proptest! {
    /// SUM and AVG are exactly rounded: the result is the true sum rounded
    /// once, whatever the order and however the shards split the rows.
    #[test]
    fn exact_sum_is_the_rounded_true_sum(
        xs in prop::collection::vec(grid_double(), 0..60),
        split in any::<prop::sample::Index>(),
    ) {
        let truth: i128 = xs.iter().map(|(s, _)| s).sum();
        let want = truth as f64 / 2f64.powi(40);

        let mut one = ExactSum::default();
        for (_, x) in &xs {
            one.add(*x);
        }
        prop_assert_eq!(one.value(), want);

        let cut = if xs.is_empty() { 0 } else { split.index(xs.len() + 1) };
        let (mut left, mut right) = (ExactSum::default(), ExactSum::default());
        for (_, x) in &xs[cut..] {
            right.add(*x);
        }
        for (_, x) in xs[..cut].iter().rev() {
            left.add(*x);
        }
        left.merge(&right);
        prop_assert_eq!(left.value(), want);

        let mut sliced = ExactSum::default();
        sliced.add_slice(&xs.iter().map(|(_, x)| *x).collect::<Vec<_>>());
        prop_assert_eq!(sliced.value(), want);
    }
}

fn call_date(name: &str, args: &[Value]) -> Value {
    solidb_sdbql::sdbql::executor::builtins::datetime::evaluate(name, args)
        .expect("no error")
        .expect("a date function")
}

proptest! {
    /// DATE_ADD of n units then DATE_DIFF in the same unit gives n back, for
    /// the units of fixed length; adding then subtracting returns the start
    /// (card #1176).
    #[test]
    fn date_add_then_diff_gives_the_amount_back(
        ms in 0i64..4_102_444_800_000,
        n in -100_000i64..100_000,
        unit in prop::sample::select(vec!["milliseconds", "seconds", "minutes", "hours", "days", "weeks"]),
    ) {
        let start = call_date("DATE_ISO8601", &[json!(ms)]);
        let later = call_date("DATE_ADD", &[start.clone(), json!(n), json!(unit)]);
        let diff = call_date("DATE_DIFF", &[start.clone(), later.clone(), json!(unit)]);
        prop_assert_eq!(diff.as_f64().map(|d| d.round() as i64), Some(n), "{} + {} {}", start, n, unit);
        let back = call_date("DATE_SUBTRACT", &[later, json!(n), json!(unit)]);
        prop_assert_eq!(
            call_date("DATE_TIMESTAMP", &[back]),
            call_date("DATE_TIMESTAMP", &[start])
        );
    }
}
