//! The local engine's contract (card #1248): what the client runs offline
//! answers each query as written below, and refuses what it cannot run with
//! an error that says why.
//!
//! One row per query: `ok(value)` (the first row of the result) or
//! `err(fragment of the message)`. Every row runs and the test lists every
//! row that did not answer as written.

use sdbql_core::{InMemoryDataSource, LocalExecutor};
use serde_json::{json, Value};

enum Expect {
    Ok(Value),
    Err(String),
}

fn ok(v: Value) -> Expect {
    Expect::Ok(v)
}

fn err(fragment: &str) -> Expect {
    Expect::Err(fragment.to_string())
}

/// Equal, numbers compared as numbers (1 and 1.0 are the same answer).
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            (x.as_f64().unwrap() - y.as_f64().unwrap()).abs() < 1e-9
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same(a, b))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        _ => a == b,
    }
}

fn executor() -> LocalExecutor<InMemoryDataSource> {
    let mut ds = InMemoryDataSource::new();
    ds.add_collection(
        "users",
        vec![
            json!({"_key": "1", "name": "Alice", "age": 30, "city": "Paris", "tags": ["a", "b"]}),
            json!({"_key": "2", "name": "Bob", "age": 25, "city": "Lyon", "tags": []}),
            json!({"_key": "3", "name": "Carol", "age": 35, "city": "Paris", "tags": ["b"]}),
        ],
    );
    ds.add_collection(
        "orders",
        vec![
            json!({"_key": "o1", "user": "1", "total": 10}),
            json!({"_key": "o2", "user": "1", "total": 5}),
            json!({"_key": "o3", "user": "9", "total": 7}),
        ],
    );
    LocalExecutor::new(ds)
}

fn check(rows: &[(&str, Expect)]) {
    let ex = executor();
    let mut wrong = Vec::new();
    for (q, expect) in rows {
        let got = ex.execute(q, None).map_err(|e| e.to_string());
        match (expect, got) {
            (Expect::Ok(want), Ok(rows)) => {
                let one = rows.into_iter().next().unwrap_or(Value::Null);
                if !same(&one, want) {
                    wrong.push(format!("{q}\n    want {want}\n    got  {one}"));
                }
            }
            (Expect::Ok(want), Err(e)) => {
                wrong.push(format!("{q}\n    want {want}\n    got error {e}"))
            }
            (Expect::Err(fragment), Err(e)) => {
                if !e.contains(fragment.as_str()) {
                    wrong.push(format!(
                        "{q}\n    want an error with {fragment:?}\n    got error {e}"
                    ));
                }
            }
            (Expect::Err(fragment), Ok(rows)) => wrong.push(format!(
                "{q}\n    want an error with {fragment:?}\n    got {}",
                Value::Array(rows)
            )),
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} rows:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}

#[test]
fn queries_answer_as_the_server_would() {
    check(&[
        // Clauses.
        ("FOR u IN users FILTER u.age > 26 SORT u.age DESC RETURN u.name", ok(json!("Carol"))),
        ("RETURN (FOR u IN users SORT u.name LIMIT 1, 2 RETURN u.name)", ok(json!(["Bob", "Carol"]))),
        ("RETURN (FOR u IN users LET n = UPPER(u.name) FILTER n != 'BOB' SORT n RETURN n)", ok(json!(["ALICE", "CAROL"]))),
        ("RETURN (FOR x IN [3, 1, 2] SORT x RETURN x)", ok(json!([1, 2, 3]))),
        ("FOR u IN nobody RETURN u", err("nobody")),
        // The order of a JOIN's rows is not fixed.
        ("RETURN SORTED((FOR u IN users JOIN orders ON u._key == orders.user RETURN orders._key))", ok(json!(["o1", "o2"]))),
        ("RETURN LENGTH(FOR u IN users LEFT JOIN orders ON u._key == orders.user RETURN u._key)", ok(json!(4))),
        ("FOR u IN users JOIN nowhere ON u._key == nowhere.x RETURN u", err("nowhere")),
        ("RETURN (FOR u IN users COLLECT city = u.city WITH COUNT INTO n SORT city RETURN [city, n])", ok(json!([["Lyon", 1], ["Paris", 2]]))),
        ("RETURN (FOR u IN users COLLECT city = u.city INTO g SORT city RETURN LENGTH(g))", ok(json!([1, 2]))),
        ("RETURN (FOR u IN users COLLECT city = u.city AGGREGATE total = SUM(u.age), n = COUNT(), lo = MIN(u.age), hi = MAX(u.age), avg = AVG(u.age), names = PUSH(u.name), d = COUNT_DISTINCT(u.city), m = MEDIAN(u.age), v = VARIANCE(u.age), s = STDDEV_SAMP(u.age), us = SORTED_UNIQUE(u.city) SORT city RETURN [city, total, n, lo, hi, avg, LENGTH(names), d, m, v, us])", ok(json!([["Lyon", 25, 1, 25, 25, 25, 1, 1, 25, 0, ["Lyon"]], ["Paris", 65, 2, 30, 35, 32.5, 2, 1, 32.5, 6.25, ["Paris"]]]))),
        ("FOR u IN users COLLECT AGGREGATE x = WEIRD(u.age) RETURN x", err("Unknown aggregate function: WEIRD")),
        ("RETURN (FOR u IN users COLLECT AGGREGATE n = COUNT(u.nothing), m = LENGTH() RETURN [n, m])", ok(json!([[0, 3]]))),
        // Writes and graphs are the server's.
        ("INSERT {a: 1} INTO users", err("INSERT not supported in local queries")),
        ("FOR u IN users UPDATE u WITH {a: 1} IN users", err("UPDATE not supported in local queries")),
        ("FOR u IN users REMOVE u IN users", err("REMOVE not supported in local queries")),
        ("UPSERT {a: 1} INSERT {a: 1} UPDATE {} IN users RETURN NEW", err("UPSERT not supported in local queries")),
        ("FOR v IN 1..2 OUTBOUND 'users/1' edges RETURN v", err("Graph traversal not supported in local queries")),
        ("FOR v IN SHORTEST_PATH 'users/1' TO 'users/2' OUTBOUND edges RETURN v", err("Shortest path not supported in local queries")),
        ("CREATE STREAM s AS FOR u IN users RETURN u", err("CREATE STREAM not supported in local queries")),
        ("CREATE MATERIALIZED VIEW v AS FOR u IN users RETURN u", err("CREATE MATERIALIZED VIEW not supported in local queries")),
        ("FOR x IN [1] RETURN ROW_NUMBER() OVER (ORDER BY x)", err("not supported")),
        // Expressions.
        ("RETURN [1 + 2 * 3, 7 % 4, -(2), NOT true, 1 < 2 AND 2 < 1, 1 > 2 OR 3 > 2]", ok(json!([7, 3, -2, false, false, true]))),
        ("RETURN [2 IN [1, 2], 5 NOT IN [1], 'abc' LIKE 'a%', 'abc' =~ '^a', 'abc' !~ 'z']", ok(json!([true, true, true, true, true]))),
        ("RETURN [true ? 1 : 2, false ? 1 : 2, null ?? 3]", ok(json!([1, 2, 3]))),
        ("RETURN [5..3, 1..3]", ok(json!([[5, 4, 3], [1, 2, 3]]))),
        ("RETURN 'a'..3", err("")),
        ("LET d = {a: {b: [10, 20]}} RETURN [d.a.b[1], d['a'].b[0], d.x?.y, d.a.b[*], d.a.b[5]]", ok(json!([20, 10, null, [10, 20], null]))),
        ("LET items = [{v: 1}, {v: 2}] RETURN items[*].v", ok(json!([1, 2]))),
        ("LET x = 2 RETURN CASE x WHEN 1 THEN 'one' WHEN 2 THEN 'two' ELSE 'many' END", ok(json!("two"))),
        ("LET x = 9 RETURN CASE WHEN x < 5 THEN 'small' ELSE 'big' END", ok(json!("big"))),
        ("LET x = 9 RETURN CASE WHEN x < 5 THEN 'small' END", ok(json!(null))),
        ("LET name = 'Ada' RETURN $\"hi ${name}, ${LENGTH([1, 2])}, $$, ${null}\"", ok(json!("hi Ada, 2, $, null"))),
        ("RETURN [FILTER([1, 2, 3], x -> x > 1), MAP([1, 2], x -> x * 10)]", ok(json!([[2, 3], [10, 20]]))),
        ("RETURN FILTER(5, x -> x)", err("FILTER requires array")),
        ("RETURN MAP(5, x -> x)", err("MAP requires array")),
        ("RETURN [IF(true, 1, 2), IF(false, 1, 2), COALESCE(null, 2), NOT_NULL(null, null)]", ok(json!([1, 2, 2, null]))),
        ("RETURN NO_SUCH_FUNCTION(1)", err("NO_SUCH_FUNCTION")),
        // Parse errors.
        ("FOR u IN users RETURN", err("")),
        ("LET = 1 RETURN 1", err("")),
        ("RETURN (1", err("")),
        ("RETURN {a: }", err("")),
        ("RETURN [1, 2", err("")),
    ]);
}

#[test]
fn functions_answer_their_contract() {
    check(&[
        // Arrays.
        ("RETURN [FIRST([1, 2]), LAST([1, 2]), NTH([1, 2], 1), FIRST([]), FIRST(null)]", ok(json!([1, 2, 2, null, null]))),
        ("RETURN [SORTED([3, 1]), SORTED_DESC([1, 3]), SORTED_UNIQUE([2, 1, 2]), UNIQUE([1, 1])]", ok(json!([[1, 3], [3, 1], [1, 2], [1]]))),
        ("RETURN [FLATTEN([1, [2, [3]]]), FLATTEN([1, [2, [3]]], 2), PUSH([1], 2), PUSH([1], 1, true), APPEND([1], [2, 3]), APPEND([1], 2), UNSHIFT([2], 1)]", ok(json!([[1, 2, [3]], [1, 2, 3], [1, 2], [1], [1, 2, 3], [1, 2], [1, 2]]))),
        ("RETURN [POP([1, 2]), SHIFT([1, 2]), SLICE([1, 2, 3], 1), SLICE([1, 2, 3], -2, 1)]", ok(json!([[1], [2], [2, 3], [2]]))),
        ("RETURN [UNION([1], [2]), UNION_DISTINCT([1], [1, 2]), INTERSECTION([1, 2], [2, 3]), MINUS([1, 2], [2]), SORTED(OUTERSECTION([1, 2], [2, 3]))]", ok(json!([[1, 2], [1, 2], [2], [1], [1, 3]]))),
        ("RETURN [JACCARD([1, 2], [2, 3]), INTERLEAVE([1, 3], [2]), POSITION([1, 2], 2, true), CONTAINS_ARRAY([1], 1)]", ok(json!([0.3333333333333333, [1, 2, 3], 1, true]))),
        ("RETURN [REMOVE_VALUE([1, 2, 1], 1), REMOVE_VALUE([1, 2, 1], 1, 1), REMOVE_VALUES([1, 2, 3], [1, 3]), REMOVE_NTH([1, 2], 0), REPLACE_NTH([1, 2], 1, 9)]", ok(json!([[2], [2, 1], [2], [2], [1, 9]]))),
        ("RETURN [TAKE([1, 2, 3], 2), DROP([1, 2, 3], 2), CHUNK([1, 2, 3], 2), COUNT([1, 2]), COUNT_DISTINCT([1, 1, 2])]", ok(json!([[1, 2], [3], [[1, 2], [3]], 2, 2]))),
        ("RETURN [SUM([1, 2]), PRODUCT([2, 3]), AVG([1, 2]), MIN([2, 1]), MAX([1, 2]), RANGE(1, 3), RANGE(0, 4, 2)]", ok(json!([3, 6, 1.5, 1, 2, [1, 2, 3], [0, 2, 4]]))),
        ("RETURN [ZIP([1, 2], ['a', 'b']), ZIP_OBJECT(['a'], [1])]", ok(json!([[[1, "a"], [2, "b"]], {"a": 1}]))),
        ("RETURN SORTED('x')", ok(json!(null))),
        ("RETURN CHUNK([1], 0)", err("CHUNK")),
        // Strings.
        ("RETURN [UPPER('a'), LOWER('A'), TRIM(' a '), LTRIM(' a'), RTRIM('a '), LENGTH('abc'), CHAR_LENGTH('é')]", ok(json!(["A", "a", "a", "a", "a", 3, 1]))),
        ("RETURN [CONCAT('a', 1, null), CONCAT_WS('-', 'a', 'b'), CONTAINS('abc', 'b'), CONTAINS('abc', 'c', true), STARTS_WITH('abc', 'a'), ENDS_WITH('abc', 'c')]", ok(json!(["a1", "a-b", true, 2, true, true]))),
        ("RETURN [SUBSTRING('hello', 1, 3), LEFT('hello', 2), RIGHT('hello', 2), SPLIT('a,b', ','), REVERSE('abc')]", ok(json!(["ell", "he", "lo", ["a", "b"], "cba"]))),
        ("RETURN [REGEX_REPLACE('a1b2', '[0-9]', ''), REGEX_TEST('abc', '^a'), REGEX_MATCHES('a1', '([a-z])([0-9])'), REGEX_SPLIT('a1b', '[0-9]')]", ok(json!(["ab", true, ["a1"], ["a", "b"]]))),
        ("RETURN [TO_STRING(1), REPEAT('ab', 2), PAD_LEFT('1', 3, '0'), RPAD('1', 3, '0'), FIND_FIRST('abcb', 'b'), FIND_LAST('abcb', 'b')]", ok(json!(["1", "abab", "001", "100", 1, 3]))),
        ("RETURN [CAPITALIZE('abc'), TITLE_CASE('a b'), WORD_COUNT('a b c'), LEVENSHTEIN('kitten', 'sitting'), TOKENS('The Quick'), PHRASE('the quick fox', 'quick fox'), BOOST(2, 3)]", ok(json!(["Abc", "A B", 3, 3, ["quick"], true, 6]))),
        ("RETURN REGEX_TEST('a', '(')", err("")),
        // Math.
        ("RETURN [FLOOR(1.5), CEIL(1.2), ROUND(1.5), ABS(-1), SQRT(4), POW(2, 3), LOG(1), LOG10(100), LOG2(8), EXP(0)]", ok(json!([1, 2, 2, 1, 2, 8, 0, 2, 3, 1]))),
        ("RETURN [SIN(0), COS(0), TAN(0), ASIN(0), ACOS(1), ATAN(0), ATAN2(0, 1), DEGREES(0), RADIANS(0), SIGN(-3), TRUNC(1.7), MOD(7, 3), CLAMP(5, 0, 3)]", ok(json!([0, 1, 0, 0, 0, 0, 0, 0, 0, -1, 1, 1, 3]))),
        ("RETURN [ROUND(PI() * 100), ROUND(E() * 100), MEDIAN([1, 3, 2]), PERCENTILE([1, 2, 3, 4], 50)]", ok(json!([314, 272, 2, 2]))),
        ("RETURN SQRT('x')", err("")),
        // Types.
        ("RETURN [IS_ARRAY([]), IS_BOOL(true), IS_NUMBER(1), IS_INTEGER(1.5), IS_STRING('a'), IS_NULL(null), IS_OBJECT({}), IS_EMPTY([]), TYPENAME(1)]", ok(json!([true, true, true, false, true, true, true, true, "number"]))),
        ("RETURN [TO_BOOL(0), TO_NUMBER('2'), TO_ARRAY(1), NULLIF(1, 1), IS_SAME_COLLECTION('users', 'users/1')]", ok(json!([false, 2, [1], null, true]))),
        // JSON / objects.
        ("RETURN [PARSE_IDENTIFIER('c/k'), PARSE_COLLECTION('c/k'), PARSE_KEY('c/k'), JSON_PARSE('{\"a\":1}'), JSON_STRINGIFY({a: 1})]", ok(json!([{"collection": "c", "key": "k"}, "c", "k", {"a": 1}, "{\"a\":1}"]))),
        ("RETURN [KEYS({a: 1}), VALUES({a: 1}), ENTRIES({a: 1}), FROM_ENTRIES([['a', 1]]), MERGE({a: 1}, {b: 2}), DEEP_MERGE({a: {b: 1}}, {a: {c: 2}})]", ok(json!([["a"], [1], [["a", 1]], {"a": 1}, {"a": 1, "b": 2}, {"a": {"b": 1, "c": 2}}]))),
        ("RETURN [HAS({a: 1}, 'a'), UNSET({a: 1, b: 2}, 'a'), KEEP({a: 1, b: 2}, 'a'), UNSET_RECURSIVE({a: {b: 1, c: 2}}, 'b'), REDACT({a: 1, p: 2}, ['p']), GET({a: {b: 1}}, 'a.b')]", ok(json!([true, {"b": 2}, {"a": 1}, {"a": {"c": 2}}, {"a": 1}, 1]))),
        ("RETURN JSON_PARSE('{')", ok(json!(null))),
        // Dates.
        ("LET d = '2024-05-17T10:11:12.345Z' RETURN [DATE_YEAR(d), DATE_MONTH(d), DATE_DAY(d), DATE_HOUR(d), DATE_MINUTE(d), DATE_SECOND(d), DATE_MILLISECOND(d), DATE_DAYOFWEEK(d), DATE_DAYOFYEAR(d), DATE_ISOWEEK(d), DATE_QUARTER(d), DATE_DAYS_IN_MONTH(d), DATE_LEAPYEAR(d)]", ok(json!([2024, 5, 17, 10, 11, 12, 345, 5, 138, 20, 2, 31, true]))),
        ("LET d = '2024-05-17T10:11:12Z' RETURN [DATE_ISO8601(d), DATE_TIMESTAMP(d), DATE_TRUNC(d, 'day'), DATE_ADD(d, 1, 'day'), DATE_SUBTRACT(d, 1, 'hour'), DATE_DIFF(d, '2024-05-18T10:11:12Z', 'day'), DATE_COMPARE(d, '2024-05-18T00:00:00Z')]", ok(json!(["2024-05-17T10:11:12.000Z", 1715940672000i64, "2024-05-17T00:00:00.000Z", "2024-05-18T10:11:12.000Z", "2024-05-17T09:11:12.000Z", 1, -1]))),
        ("RETURN DATE_YEAR('not a date')", err("")),
        // Geo.
        ("RETURN [ROUND(DISTANCE(0, 0, 0, 1) / 1000), GEO_EQUALS([0, 0], [0, 0]), GEO_WITHIN([1, 1], [[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]), GEO_POINT(1, 2).coordinates]", ok(json!([111, true, true, [2, 1]]))),
        // Time series.
        ("RETURN [DELTA([1, 3])[0].v, RATE([1, 3], '1s')[0].v, FILL([null, 2], 'next')[0].v, LENGTH(RESAMPLE([{t: 0, v: 1}, {t: 1500, v: 2}], '1s'))]", ok(json!([2, 2000, 2, 2]))),
    ]);
}
