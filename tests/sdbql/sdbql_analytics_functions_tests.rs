//! The contract of the analytics, text, calendar and graph functions added
//! together: statistics of pairs (`CORR`…), `FUNNEL` and `RETENTION`,
//! `LTTB`, `TIME_WEIGHTED_AVG`, `ZSCORE`, geohashes and derived geometry,
//! `TEXT_CHUNK` and the text helpers, the validators, `CRON_NEXT`,
//! `CRON_MATCHES`, `HOLIDAYS`, `VECTOR_AVG`, `MMR`, the lambdas
//! `TAKE_WHILE`, `DROP_WHILE`, `FIND_INDEX`, `CONTAINS_ANY`/`CONTAINS_ALL`,
//! `HMAC_SHA512`, `BCRYPT_VERIFY` and the graph measures.
//!
//! One row per call, as `sdbql_function_contract_tests`: the query, then
//! `ok(value)` or `err(fragment of the message)`. The values were checked
//! against an independent computation before being written here.

use super::sdbql_function_contract_tests::{check_rows, err, ok, Expect};
use serde_json::{json, Value};
use solidb::storage::StorageEngine;
use tempfile::TempDir;

/// An engine with `links`, an edge collection: a triangle a → b → c → a
/// with a tail c → d → e, a separate pair f → g, a self-loop and an edge
/// written twice (both of which the measures ignore).
fn engine() -> (StorageEngine, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine
        .create_collection("links".to_string(), Some("edge".to_string()))
        .unwrap();
    let links = engine.get_collection("links").unwrap();
    for (from, to) in [
        ("a", "b"),
        ("b", "c"),
        ("c", "a"),
        ("c", "d"),
        ("d", "e"),
        ("f", "g"),
        ("a", "a"),
        ("a", "b"),
    ] {
        links
            .insert(json!({"_from": format!("n/{from}"), "_to": format!("n/{to}")}))
            .unwrap();
    }
    engine.create_collection("empty".to_string(), None).unwrap();
    (engine, tmp)
}

fn assert_rows(rows: Vec<(&str, Expect)>) {
    let (engine, _tmp) = engine();
    let wrong = check_rows(&engine, &rows);
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[test]
fn statistics_of_pairs_answer_their_contract() {
    assert_rows(vec![
        (
            "RETURN CORR([2, 4, 6, 9], [1, 2, 3, 4])",
            ok(json!(0.9943767126843689)),
        ),
        (
            "RETURN [COVAR_POP([2, 4, 6, 9], [1, 2, 3, 4]), COVAR_SAMP([2, 4, 6, 9], [1, 2, 3, 4])]",
            ok(json!([2.875, 3.8333333333333335])),
        ),
        (
            "RETURN [REGR_SLOPE([2, 4, 6, 9], [1, 2, 3, 4]), REGR_INTERCEPT([2, 4, 6, 9], [1, 2, 3, 4]), \
             REGR_R2([2, 4, 6, 9], [1, 2, 3, 4])]",
            ok(json!([2.3, -0.5, 0.9887850467289719])),
        ),
        // A pair counts when both of its values are numbers.
        (r#"RETURN CORR([1, 2, null, 4], [1, "x", 3, 5])"#, ok(json!(1.0))),
        // Too few pairs, or nothing varies: no answer rather than 0 or NaN.
        (
            "RETURN [COVAR_POP([1], [1]), COVAR_SAMP([1], [1]), REGR_SLOPE([1, 2], [3, 3]), \
             REGR_INTERCEPT([1, 2], [3, 3]), REGR_R2([3, 3], [1, 2]), REGR_R2([1, 2], [3, 3]), \
             CORR([], []), CORR([1, 1, 1], [1, 2, 3]), CORR([1], [1])]",
            ok(json!([0.0, null, null, null, 1.0, null, null, null, null])),
        ),
        ("RETURN CORR(null, [1])", ok(Value::Null)),
        (
            "RETURN CORR([1, 2], [1])",
            err("CORR: the two arrays must have the same length (2 and 1)"),
        ),
        ("RETURN CORR(1, 2)", err("CORR: expects two arrays of numbers, y then x")),
        ("RETURN REGR_SLOPE([1, 2])", err("REGR_SLOPE requires 2 arguments")),
        // The aggregates: the same statistics of the rows of a group.
        (
            "FOR r IN [{g: 'a', x: 1, y: 2}, {g: 'a', x: 2, y: 4}, {g: 'a', x: 3, y: 6.5}, \
             {g: 'b', x: 1, y: 5}, {g: 'b', x: 2, y: 3}, {g: 'b', x: null, y: 3}] \
             COLLECT g = r.g AGGREGATE c = CORR(r.y, r.x), s = REGR_SLOPE(r.y, r.x), \
             i = REGR_INTERCEPT(r.y, r.x), r2 = REGR_R2(r.y, r.x), cp = COVAR_POP(r.y, r.x), \
             cs = COVAR_SAMP(r.y, r.x), n = COUNT() SORT g \
             RETURN [g, c, s, i, r2, cp, cs, n]",
            ok(json!([
                "a",
                0.9979487157886733,
                2.25,
                -0.3333333333333333,
                0.9959016393442622,
                1.5,
                2.25,
                3
            ])),
        ),
        (
            "FOR r IN [] COLLECT AGGREGATE c = CORR(r.y, r.x), s = COVAR_SAMP(r.y, r.x) RETURN [c, s]",
            ok(json!([null, null])),
        ),
        (
            "FOR r IN [{x: 1, y: 2}] COLLECT AGGREGATE c = CORR(r.y) RETURN c",
            err("The aggregate CORR takes two arguments"),
        ),
        (
            "FOR r IN [{x: 1, y: 2}] COLLECT AGGREGATE c = REGR_R2(r.y, r.x, 3) RETURN c",
            err("The aggregate REGR_R2 takes two arguments"),
        ),
    ]);
}

#[test]
fn vector_functions_answer_their_contract() {
    const CANDIDATES: &str = "[{k: 'a', embedding: [1, 0]}, {k: 'b', embedding: [0.98, 0.2]}, \
                              {k: 'c', embedding: [0.6, 0.8]}, {k: 'd', embedding: [0, 1]}]";
    let mmr = |rest: &str| format!("RETURN MMR({CANDIDATES}, [0.9, 0.44], {rest})[*].k");
    let (engine, _tmp) = engine();
    let rows: Vec<(String, Expect)> = vec![
        ("RETURN VECTOR_AVG([[1, 2], [3, 6], null])".into(), ok(json!([2.0, 4.0]))),
        ("RETURN [VECTOR_AVG([]), VECTOR_AVG(null), VECTOR_AVG([null])]".into(), ok(json!([null, null, null]))),
        (
            "RETURN VECTOR_AVG([[1, 2], [3]])".into(),
            err("VECTOR_AVG: vectors must have the same dimension (from 1 to 2 here)"),
        ),
        (
            "RETURN VECTOR_AVG([[1, 2], 'x'])".into(),
            err("VECTOR_AVG: every value must be a vector (an array of numbers) or null"),
        ),
        ("RETURN VECTOR_AVG(3)".into(), err("VECTOR_AVG")),
        // As an aggregate: per group, nulls skipped, null for a group of none.
        (
            "FOR r IN [{g: 1, v: [1, 2]}, {g: 1, v: [3, 6]}, {g: 2, v: null}, {g: 2, v: [0.5, 0.5]}, \
             {g: 3, v: null}] COLLECT g = r.g AGGREGATE c = VECTOR_AVG(r.v) SORT g RETURN c"
                .into(),
            ok(json!([2.0, 4.0])),
        ),
        (
            "RETURN (FOR r IN [{g: 1, v: [1, 2]}, {g: 2, v: null}] COLLECT g = r.g \
             AGGREGATE c = VECTOR_AVG(r.v) SORT g RETURN c)"
                .into(),
            ok(json!([[1.0, 2.0], null])),
        ),
        (
            "FOR r IN [{v: [1, 2]}, {v: [3]}] COLLECT AGGREGATE c = VECTOR_AVG(r.v) RETURN c".into(),
            err("VECTOR_AVG: vectors must have the same dimension (from 1 to 2 here)"),
        ),
        (
            "FOR r IN [{v: [1, 2]}, {v: 'x'}] COLLECT AGGREGATE c = VECTOR_AVG(r.v) RETURN c".into(),
            err("VECTOR_AVG: every value must be a vector"),
        ),
        // MMR: the closest first, then what is close and unlike the picks.
        (mmr("3"), ok(json!(["b", "d", "c"]))),
        // lambda 1 is relevance alone; 0 is variety alone after the first
        // pick, which is the closest (every candidate ties when nothing is
        // chosen yet).
        (mmr("3, 1"), ok(json!(["b", "a", "c"]))),
        (mmr("3, 0"), ok(json!(["b", "d", "c"]))),
        (mmr("0"), ok(json!([]))),
        (mmr("10, 0.5"), ok(json!(["b", "d", "c", "a"]))),
        (
            "RETURN MMR([{k: 'a', e: [1, 0]}, {k: 'c', e: [0.6, 0.8]}], [1, 0], 5, 0.5, 'e')[*].k".into(),
            ok(json!(["a", "c"])),
        ),
        ("RETURN MMR([[1, 0], [0, 1]], [1, 0], 1)".into(), ok(json!([[1, 0]]))),
        ("RETURN MMR(null, [1, 0], 2)".into(), ok(Value::Null)),
        (
            "RETURN MMR([{k: 'a'}], [1, 0], 1)".into(),
            err("MMR: candidate 1 has no vector at 'embedding'"),
        ),
        (
            "RETURN MMR([[1, 0]], [1, 0, 0], 1)".into(),
            err("MMR: candidate 1 has 2 dimensions and the query 3"),
        ),
        ("RETURN MMR([[1, 0]], [1, 0], 1, 2)".into(), err("MMR: lambda is a number from 0 to 1")),
        ("RETURN MMR([[1, 0]], null, 1)".into(), err("MMR: the query must be a vector")),
        ("RETURN MMR([[1, 0]], [1, 0])".into(), err("MMR")),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[test]
fn funnels_and_retention_answer_their_contract() {
    const EVENTS: &str = "[{user: 'u1', type: 'view', ts: 1000}, {user: 'u1', type: 'cart', ts: 2000}, \
                          {user: 'u1', type: 'buy', ts: 3000}, {user: 'u2', type: 'view', ts: 1000}, \
                          {user: 'u2', type: 'buy', ts: 2000}, {user: 'u3', type: 'view', ts: 1000}, \
                          {user: 'u3', type: 'cart', ts: 900000}]";
    const VISITS: &str = "[{u: 'a', at: '2026-01-05T10:00:00Z'}, {u: 'a', at: '2026-01-13T10:00:00Z'}, \
                          {u: 'b', at: '2026-01-06T10:00:00Z'}, {u: 'b', at: '2026-01-20T10:00:00Z'}, \
                          {u: 'c', at: '2026-01-14T10:00:00Z'}]";
    let (engine, _tmp) = engine();
    let rows: Vec<(String, Expect)> = vec![
        (
            format!("RETURN FUNNEL({EVENTS}, ['view', 'cart', 'buy'], null, {{by: 'user'}})"),
            ok(json!([
                {"step": "view", "index": 1, "count": 3, "rate": 1.0, "step_rate": 1.0},
                {"step": "cart", "index": 2, "count": 2, "rate": 0.6666666666666666, "step_rate": 0.6666666666666666},
                {"step": "buy", "index": 3, "count": 1, "rate": 0.3333333333333333, "step_rate": 0.5}
            ])),
        ),
        // u3's cart comes a quarter of an hour after its view.
        (
            format!("RETURN FUNNEL({EVENTS}, ['view', 'cart', 'buy'], '1m', {{by: 'user'}})[*].count"),
            ok(json!([3, 1, 1])),
        ),
        (
            format!("RETURN FUNNEL({EVENTS}, ['view', 'cart', 'buy'], 60000, {{by: 'user'}})[*].count"),
            ok(json!([3, 1, 1])),
        ),
        // Without `by` the events are one actor's.
        (
            "RETURN FUNNEL([{type: 'view', ts: 1000}, {type: 'cart', ts: 2000}, {type: 'view', ts: 3000}], \
             ['view', 'cart'])[*].count"
                .into(),
            ok(json!([1, 1])),
        ),
        // Paths for the actor, the time and the step; a time as a date.
        (
            "RETURN FUNNEL([{who: {id: 1}, kind: 'a', when: '2026-01-01T00:00:00Z'}, \
             {who: {id: 1}, kind: 'b', when: '2026-01-01T00:10:00Z'}, \
             {who: {id: 2}, kind: 'a', when: '2026-01-01T00:00:00Z'}], ['a', 'b'], '1h', \
             {by: 'who.id', time: 'when', field: 'kind'})[*].count"
                .into(),
            ok(json!([2, 1])),
        ),
        ("RETURN FUNNEL(null, ['a'])".into(), ok(Value::Null)),
        ("RETURN FUNNEL([], [])".into(), err("FUNNEL: steps must be an array of 1 to 64 steps")),
        (
            "RETURN FUNNEL([], ['a'], null, {bogus: 1})".into(),
            err("FUNNEL: unknown option 'bogus' (known: by, time, field)"),
        ),
        (
            format!("RETURN RETENTION({VISITS}, 'week', {{by: 'u'}})"),
            ok(json!([
                {"cohort": "2026-01-05", "size": 2, "retained": [2, 1, 1], "rates": [1.0, 0.5, 0.5]},
                {"cohort": "2026-01-12", "size": 1, "retained": [1, 0], "rates": [1.0, 0.0]}
            ])),
        ),
        // The cohort starts at a signup and comes back with an order.
        (
            "RETURN RETENTION([{u: 1, type: 'signup', ts: '2026-03-01T08:00:00Z'}, \
             {u: 1, type: 'order', ts: '2026-03-02T08:00:00Z'}, \
             {u: 2, type: 'signup', ts: '2026-03-01T09:00:00Z'}, \
             {u: 2, type: 'visit', ts: '2026-03-02T09:00:00Z'}, \
             {u: 2, type: 'order', ts: '2026-03-03T09:00:00Z'}], 'day', \
             {by: 'u', first: 'signup', returning: 'order'})"
                .into(),
            ok(json!([{"cohort": "2026-03-01", "size": 2, "retained": [0, 1, 1], "rates": [0.0, 0.5, 0.5]}])),
        ),
        // 31 March 23:30 UTC is already April in Paris.
        (
            "LET ev = [{u: 1, ts: '2026-03-31T23:30:00Z'}, {u: 1, ts: '2026-05-02T10:00:00Z'}] \
             RETURN [RETENTION(ev, 'month', {by: 'u'})[0].cohort, \
             RETENTION(ev, 'month', {by: 'u', timezone: 'Europe/Paris'})[0].retained, \
             RETENTION(ev, 'month', {by: 'u', periods: 1})[0].retained]"
                .into(),
            ok(json!(["2026-03-01", [1, 1], [1, 0]])),
        ),
        ("RETURN RETENTION(null, 'day', {by: 'u'})".into(), ok(Value::Null)),
        ("RETURN RETENTION([], 'day', {by: 'u'})".into(), ok(json!([]))),
        (format!("RETURN RETENTION({VISITS}, 'week')"), err("RETENTION requires 3 arguments")),
        (
            format!("RETURN RETENTION({VISITS}, 'year', {{by: 'u'}})"),
            err(r#"RETENTION: the period is "day", "week" or "month""#),
        ),
    ];
    let wrong = check_rows(&engine, &rows);
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[test]
fn series_functions_answer_their_contract() {
    assert_rows(vec![
        ("RETURN LTTB([1, 5, 2, 8, 3, 9, 4, 7, 2, 6], 4)", ok(json!([1, 8, 2, 6]))),
        (
            "RETURN LTTB([{t: 0, v: 1}, {t: 10, v: 9}, {t: 20, v: 2}, {t: 30, v: 3}, {t: 40, v: 1}], 3)",
            ok(json!([{"t": 0, "v": 1}, {"t": 10, "v": 9}, {"t": 40, "v": 1}])),
        ),
        ("RETURN LTTB([1, 2, 3], 2)", ok(json!([1, 3]))),
        // Points without a value are left out; a short series comes back whole.
        ("RETURN LTTB([1, null, 3, 4, 5], 5)", ok(json!([1, 3, 4, 5]))),
        ("RETURN LTTB(null, 3)", ok(Value::Null)),
        ("RETURN LTTB([1, 2, 3], 1)", err("LTTB: the number of points to keep is an integer >= 2")),
        (
            "RETURN TIME_WEIGHTED_AVG([{t: 0, v: 10}, {t: 1000, v: 20}, {t: 4000, v: 0}])",
            ok(json!(17.5)),
        ),
        (
            "RETURN TIME_WEIGHTED_AVG([{t: 0, v: 10}, {t: 1000, v: 20}, {t: 4000, v: 0}], 'linear')",
            ok(json!(11.25)),
        ),
        (
            "RETURN TIME_WEIGHTED_AVG([{t: 0, v: 10}, {t: 1000, v: 20}], 'locf', 3000)",
            ok(json!(16.666666666666668)),
        ),
        // Numbers alone: their position is their time.
        ("RETURN TIME_WEIGHTED_AVG([10, 20, 30])", ok(json!(15.0))),
        (
            "RETURN TIME_WEIGHTED_AVG([{t: 0, v: 10}, {t: 1000, v: null}, {t: 2000, v: 30}])",
            ok(json!(10.0)),
        ),
        ("RETURN [TIME_WEIGHTED_AVG([]), TIME_WEIGHTED_AVG(null)]", ok(json!([null, null]))),
        (
            "RETURN TIME_WEIGHTED_AVG([{t: 0, v: 10}], 'cubic')",
            err("TIME_WEIGHTED_AVG: the method is 'locf' or 'linear'"),
        ),
        (
            "RETURN TIME_WEIGHTED_AVG([{t: 0, v: 10}, {t: 1000, v: 20}], 'locf', 500)",
            err("TIME_WEIGHTED_AVG: the end (500) is before the last point (1000)"),
        ),
        (
            "RETURN ZSCORE([2, 4, 4, 4, 5, 5, 7, 9])",
            ok(json!([-1.5, -0.5, -0.5, -0.5, 0.0, 0.0, 1.0, 2.0])),
        ),
        // Against the three points before: the last one is far out.
        (
            "RETURN ZSCORE([10, 10, 11, 10, 50], 3)",
            ok(json!([
                null,
                null,
                null,
                -std::f64::consts::FRAC_1_SQRT_2,
                84.14570696119917
            ])),
        ),
        (
            "RETURN ZSCORE([{t: 0, v: 1}, {t: 1000, v: 2}, {t: 2000, v: 3}, {t: 3000, v: 30}], '5s')",
            ok(json!([{"t": 0, "v": null}, {"t": 1000, "v": null}, {"t": 2000, "v": 3.0}, {"t": 3000, "v": 34.292856398964496}])),
        ),
        ("RETURN [ZSCORE([3, 3, 3]), ZSCORE([]), ZSCORE(null)]", ok(json!([[null, null, null], [], null]))),
        (
            "RETURN ZSCORE([1, 2, 3], 1)",
            err("ZSCORE: the window is a count of points >= 2 or an interval like '7d'"),
        ),
        ("RETURN ZSCORE([1, 2, 3], 'x')", err("interval 'x'")),
    ]);
}

#[test]
fn derived_geometry_answers_its_contract() {
    assert_rows(vec![
        ("RETURN GEOHASH_ENCODE([2.3522, 48.8566], 7)", ok(json!("u09tvw0"))),
        ("RETURN GEOHASH_ENCODE(48.8566, 2.3522, 5)", ok(json!("u09tv"))),
        ("RETURN GEOHASH_ENCODE({lat: 48.8566, lon: 2.3522})", ok(json!("u09tvw0f64r7"))),
        ("RETURN [GEOHASH_ENCODE(null), GEOHASH_ENCODE([200, 95])]", ok(json!([null, null]))),
        (
            "RETURN GEOHASH_ENCODE([2.3522, 48.8566], 13)",
            err("GEOHASH_ENCODE: the precision is an integer from 1 to 12"),
        ),
        (
            "RETURN GEOHASH_DECODE('u09tvw0')",
            ok(json!({
                "lat": 48.85688781738281,
                "lon": 2.3517608642578125,
                "bbox": [2.35107421875, 48.856201171875, 2.352447509765625, 48.857574462890625]
            })),
        ),
        // The cell's centre is a point the other functions take.
        (
            "RETURN ROUND(GEO_DISTANCE(GEOHASH_DECODE('u09tvw0'), [2.3522, 48.8566]))",
            ok(json!(45)),
        ),
        ("RETURN GEOHASH_DECODE(null)", ok(Value::Null)),
        ("RETURN GEOHASH_DECODE('u09a!')", err("GEOHASH_DECODE: 'u09a!' is not a geohash")),
        ("RETURN GEOHASH_DECODE('')", err("is not a geohash")),
        (
            "RETURN GEO_CENTROID({type: 'Polygon', coordinates: [[[0, 0], [4, 0], [4, 2], [0, 2], [0, 0]]]})",
            ok(json!({"type": "Point", "coordinates": [2.0, 1.0]})),
        ),
        // The hole is taken out of the weight.
        (
            "RETURN GEO_CENTROID({type: 'Polygon', coordinates: [[[0, 0], [10, 0], [10, 10], [0, 10], [0, 0]], \
             [[0, 0], [5, 0], [5, 5], [0, 5], [0, 0]]]})",
            ok(json!({"type": "Point", "coordinates": [5.833333333333333, 5.833333333333333]})),
        ),
        // A line: each segment weighs its length.
        (
            "RETURN GEO_CENTROID({type: 'LineString', coordinates: [[0, 0], [4, 0], [4, 2]]})",
            ok(json!({"type": "Point", "coordinates": [2.6666666666666665, 0.3333333333333333]})),
        ),
        (
            "RETURN GEO_CENTROID({type: 'MultiPoint', coordinates: [[0, 0], [2, 4]]})",
            ok(json!({"type": "Point", "coordinates": [1.0, 2.0]})),
        ),
        ("RETURN GEO_CENTROID('x')", err("GEO_CENTROID: invalid geometry")),
        (
            "RETURN GEO_BBOX({type: 'LineString', coordinates: [[-3, 5], [4, -2], [1, 9]]})",
            ok(json!([-3.0, -2.0, 4.0, 9.0])),
        ),
        ("RETURN GEO_BBOX([2.35, 48.85])", ok(json!([2.35, 48.85, 2.35, 48.85]))),
        // Paris, Lyon, Marseille.
        (
            "RETURN ROUND(GEO_LENGTH({type: 'LineString', coordinates: [[2.3522, 48.8566], [4.8357, 45.764], \
             [5.3698, 43.2965]]}) / 1000)",
            ok(json!(669)),
        ),
        // A polygon: its perimeter.
        (
            "RETURN ROUND(GEO_LENGTH({type: 'Polygon', coordinates: [[[0, 0], [1, 0], [1, 1], [0, 1], [0, 0]]]}))",
            ok(json!(444763)),
        ),
        // A point has no length: 0, and not the -0 a sum of nothing gives.
        ("RETURN JSON_STRINGIFY(GEO_LENGTH([2.35, 48.85]))", ok(json!("0.0"))),
        ("RETURN GEO_LENGTH()", err("GEO_LENGTH requires 1 argument: a geometry")),
        (
            "RETURN [GEO_BEARING([0, 0], [0, 10]), GEO_BEARING([0, 0], [10, 0]), GEO_BEARING([0, 0], [0, -10]), \
             GEO_BEARING([0, 0], [-10, 0]), GEO_BEARING([0, 0], [0, 0])]",
            ok(json!([0.0, 90.0, 180.0, 270.0, 0.0])),
        ),
        // Paris to Lyon, south-south-east; to New York, west-north-west.
        (
            "RETURN [ROUND(GEO_BEARING([2.3522, 48.8566], [4.8357, 45.764]), 2), \
             ROUND(GEO_BEARING([2.3522, 48.8566], [-74.006, 40.7128]), 2)]",
            ok(json!([150.51, 291.79])),
        ),
        ("RETURN [GEO_BEARING(null, [0, 0]), GEO_BEARING([0, 0], [0, 95])]", ok(json!([null, null]))),
        ("RETURN GEO_BEARING([0, 0])", err("GEO_BEARING requires 2 arguments: from, to")),
    ]);
}

#[test]
fn text_functions_answer_their_contract() {
    assert_rows(vec![
        (
            r#"RETURN TEXT_CHUNK("One sentence here. Another sentence follows it. A third one ends the paragraph.\n\nA new paragraph starts and goes on for a while.", 60)"#,
            ok(json!([
                "One sentence here. Another sentence follows it.",
                "A third one ends the paragraph.",
                "A new paragraph starts and goes on for a while."
            ])),
        ),
        (
            r#"RETURN TEXT_CHUNK("One sentence here. Another sentence follows it. A third one ends the paragraph.", 40, 10)"#,
            ok(json!([
                "One sentence here. Another sentence",
                "sentence follows it.",
                "it. A third one ends the paragraph."
            ])),
        ),
        (
            r#"RETURN TEXT_CHUNK("alpha beta gamma delta epsilon zeta", 12)"#,
            ok(json!(["alpha beta", "gamma delta", "epsilon zeta"])),
        ),
        // No space to cut at: the size, and an overlap counted in characters.
        (
            r#"RETURN TEXT_CHUNK("abcdefghijklmnopqrstuvwxyz", 10, 3)"#,
            ok(json!(["abcdefghij", "hijklmnopq", "opqrstuvwx", "vwxyz"])),
        ),
        (
            r#"RETURN TEXT_CHUNK("一二三四五。六七八九十。甲乙丙丁。", 8)"#,
            ok(json!(["一二三四五。", "六七八九十。", "甲乙丙丁。"])),
        ),
        (
            r#"RETURN [TEXT_CHUNK("", 10), TEXT_CHUNK(null, 10)]"#,
            ok(json!([[], null])),
        ),
        (
            r#"RETURN TEXT_CHUNK("abc", 0)"#,
            err("TEXT_CHUNK: the size is a number of characters from 1 to 1000000"),
        ),
        (
            r#"RETURN TEXT_CHUNK("abc", 5, 5)"#,
            err("TEXT_CHUNK: the overlap is a number of characters smaller than the size"),
        ),
        (
            "RETURN TEXT_CHUNK(12, 10)",
            err("TEXT_CHUNK: the first argument must be text, not number"),
        ),
        (
            r#"RETURN TEXT_CHUNK("abc")"#,
            err("TEXT_CHUNK requires 2-3 arguments"),
        ),
        (
            r#"RETURN STRIP_HTML("<p>Hello <b>world</b> &amp; co.</p><script>alert(1)</script><ul><li>one</li><li>two</li></ul>")"#,
            ok(json!("Hello world & co.\n\none\ntwo")),
        ),
        (
            r#"RETURN STRIP_HTML("a &lt;b&gt; &#233; &#x41; &nbsp;z")"#,
            ok(json!("a <b> é A z")),
        ),
        (
            r#"RETURN STRIP_HTML("<div>a<br>b</div><style>p{}</style><!-- c --><td>x</td><td>y</td> &unknown; &amp")"#,
            ok(json!("a\nb\nx y &unknown; &amp")),
        ),
        (
            r#"RETURN [STRIP_HTML("text <b unclosed"), STRIP_HTML(null)]"#,
            ok(json!(["text", null])),
        ),
        (
            "RETURN STRIP_HTML(12)",
            err("STRIP_HTML: the argument must be text, not number"),
        ),
        (
            r#"RETURN [JARO_WINKLER("MARTHA", "MARHTA"), JARO_WINKLER("DWAYNE", "DUANE"), JARO_WINKLER("abc", "abc"), JARO_WINKLER("abc", "xyz"), JARO_WINKLER("", ""), JARO_WINKLER("MARTHA", "MARHTA", 0)]"#,
            ok(json!([
                0.9611111111111111,
                0.84,
                1.0,
                0.0,
                1.0,
                0.9444444444444445
            ])),
        ),
        (r#"RETURN JARO_WINKLER(null, "b")"#, ok(Value::Null)),
        (
            r#"RETURN JARO_WINKLER("a", "b", 0.5)"#,
            err("JARO_WINKLER: the prefix weight is a number from 0 to 0.25"),
        ),
        (
            r#"RETURN [SNAKE_CASE("HTTPServer errorCode"), CAMEL_CASE("http_server error-code"), KEBAB_CASE("sha256Hash Value"), SNAKE_CASE("XMLHttpRequest2"), CAMEL_CASE("Hello World"), KEBAB_CASE("  spaced   out  ")]"#,
            ok(json!([
                "http_server_error_code",
                "httpServerErrorCode",
                "sha256-hash-value",
                "xml_http_request2",
                "helloWorld",
                "spaced-out"
            ])),
        ),
        (
            r#"RETURN [SNAKE_CASE("Été à Paris"), CAMEL_CASE(""), KEBAB_CASE(null)]"#,
            ok(json!(["été_à_paris", "", null])),
        ),
        (
            "RETURN SNAKE_CASE(42)",
            err("SNAKE_CASE: the argument must be text, not number"),
        ),
        (
            r#"RETURN FORMAT("%s has %d items (%.1f%%), id %05d, %x", "Ada", 3, 42.55, 42, 255)"#,
            ok(json!("Ada has 3 items (42.5%), id 00042, ff")),
        ),
        (
            r#"RETURN FORMAT("%2$s %1$s", "world", "hello")"#,
            ok(json!("hello world")),
        ),
        (
            r#"RETURN FORMAT("[%-6s][%6s][%+d]", "ab", "cd", 5)"#,
            ok(json!("[ab    ][    cd][+5]")),
        ),
        (
            r#"RETURN FORMAT("%e|%E|%o|%b|%X|%5.2f|%-5d|%05.1f", 1234.5678, 0.00012, 8, 5, 255, 3.14159, 42, -2.5)"#,
            ok(json!(
                "1.234568e+03|1.200000E-04|10|101|FF| 3.14|42   |-02.5"
            )),
        ),
        // A null writes nothing; %d drops the fraction; %s writes any value.
        (
            r#"RETURN [FORMAT("x%sy", null), FORMAT("%d", 3.7), FORMAT("%d %s", 12345678901234, true), FORMAT("%s", [1, "a"]), FORMAT(null, 1)]"#,
            ok(json!(["xy", "3", "12345678901234 true", "[1,\"a\"]", null])),
        ),
        (
            r#"RETURN FORMAT("%d", "x")"#,
            err("FORMAT: %d takes a number, not string"),
        ),
        (
            r#"RETURN FORMAT("%s %s", "a")"#,
            err("FORMAT: the template needs 2 values, 1 given"),
        ),
        (
            r#"RETURN FORMAT("%q", 1)"#,
            err("FORMAT: unknown conversion %q"),
        ),
        (
            r#"RETURN FORMAT("100%")"#,
            err("write %% for a percent sign"),
        ),
        (
            r#"RETURN FORMAT("%999d", 1)"#,
            err("FORMAT: '%999d' is not a conversion"),
        ),
        ("RETURN FORMAT()", err("FORMAT requires a template")),
        (
            r#"RETURN [NUMBER_TO_WORDS(1234), NUMBER_TO_WORDS(0), NUMBER_TO_WORDS(101, "en"), NUMBER_TO_WORDS(1000000000000, "en"), NUMBER_TO_WORDS(-12.34, "en")]"#,
            ok(json!([
                "one thousand two hundred thirty-four",
                "zero",
                "one hundred one",
                "one trillion",
                "minus twelve point three four"
            ])),
        ),
        (
            r#"RETURN [NUMBER_TO_WORDS(80, "fr"), NUMBER_TO_WORDS(91, "fr"), NUMBER_TO_WORDS(91, "fr-BE"), NUMBER_TO_WORDS(80, "fr-CH"), NUMBER_TO_WORDS(200, "fr"), NUMBER_TO_WORDS(201, "fr"), NUMBER_TO_WORDS(1000000, "fr"), NUMBER_TO_WORDS(21, "fr"), NUMBER_TO_WORDS(71, "fr"), NUMBER_TO_WORDS(80000, "fr"), NUMBER_TO_WORDS(1000, "fr"), NUMBER_TO_WORDS(2000000000, "fr")]"#,
            ok(json!([
                "quatre-vingts",
                "quatre-vingt-onze",
                "nonante et un",
                "huitante",
                "deux cents",
                "deux cent un",
                "un million",
                "vingt et un",
                "soixante et onze",
                "quatre-vingt mille",
                "mille",
                "deux milliards"
            ])),
        ),
        (
            r#"RETURN [NUMBER_TO_WORDS(1250.5, "fr", "EUR"), NUMBER_TO_WORDS("1250.50", "en", "USD"), NUMBER_TO_WORDS(1, "fr", "GBP"), NUMBER_TO_WORDS(2000000, "fr", "EUR"), NUMBER_TO_WORDS(1.5, "en", "GBP"), NUMBER_TO_WORDS(0.99, "fr", "EUR"), NUMBER_TO_WORDS(1.005, "en", "USD"), NUMBER_TO_WORDS(-3, "fr", "CHF"), NUMBER_TO_WORDS(21, "fr", "CAD")]"#,
            ok(json!([
                "mille deux cent cinquante euros et cinquante centimes",
                "one thousand two hundred fifty dollars and fifty cents",
                "une livre sterling",
                "deux millions d'euros",
                "one pound and fifty pence",
                "zéro euro et quatre-vingt-dix-neuf centimes",
                "one dollar and one cent",
                "moins trois francs suisses",
                "vingt et un dollars canadiens"
            ])),
        ),
        ("RETURN NUMBER_TO_WORDS(null)", ok(Value::Null)),
        (
            r#"RETURN NUMBER_TO_WORDS(1, "de")"#,
            err("NUMBER_TO_WORDS: unknown locale 'de' (known: en, fr, fr-BE, fr-CH)"),
        ),
        (
            r#"RETURN NUMBER_TO_WORDS(1, "fr", "JPY")"#,
            err("NUMBER_TO_WORDS: unknown currency 'JPY' (known: EUR, USD, GBP, CHF, CAD)"),
        ),
        (
            r#"RETURN NUMBER_TO_WORDS("abc")"#,
            err("is neither a number nor a decimal"),
        ),
        (
            "RETURN NUMBER_TO_WORDS(1e30)",
            err("NUMBER_TO_WORDS: writes numbers below a billion billions"),
        ),
        (
            "RETURN NUMBER_TO_WORDS(true)",
            err("must be a number or a decimal as text, not bool"),
        ),
        (
            r#"RETURN [REGEX_COUNT("a1b22c333", "[0-9]+"), REGEX_COUNT("Hello hello", "hello"), REGEX_COUNT("Hello hello", "hello", true), REGEX_COUNT("abc", ""), REGEX_COUNT(null, "a")]"#,
            ok(json!([3, 1, 2, 4, null])),
        ),
        (
            r#"RETURN REGEX_COUNT("abc", "(")"#,
            err("Invalid regex pattern"),
        ),
    ]);
}

#[test]
fn validators_answer_their_contract() {
    assert_rows(vec![
        (
            r#"RETURN [IS_VAT("FR40303265045"), IS_VAT("FR 40 303 265 045"), IS_VAT("fr 40 303.265-045"), IS_VAT("FR41303265045"), IS_VAT("DE136695976"), IS_VAT("FRK7399859412"), IS_VAT("XX123"), IS_VAT(""), IS_VAT("FR"), IS_VAT(null), IS_VAT(12)]"#,
            ok(json!([
                true, true, true, false, true, true, false, false, false, false, false
            ])),
        ),
        // With a country the prefix is optional, and another country's is wrong.
        (
            r#"RETURN [IS_VAT("40303265045", "FR"), IS_VAT("FR40303265045", "fr"), IS_VAT("303265045", "FR"), IS_VAT("DE136695976", "FR"), IS_VAT("FR40303265045", "ZZ")]"#,
            ok(json!([true, true, false, false, false])),
        ),
        (
            r#"RETURN [IS_VAT("EL094259216"), IS_VAT("GR094259216"), IS_VAT("094259216", "GR"), IS_VAT("NL004495445B01"), IS_VAT("IT00743110157"), IS_VAT("ESB58378431"), IS_VAT("BE0403019261"), IS_VAT("GB999999973"), IS_VAT("XI999999973")]"#,
            ok(json!([
                true, true, true, true, true, true, true, true, true
            ])),
        ),
        (
            r#"RETURN IS_VAT("FR40303265045", 3)"#,
            err(r#"IS_VAT: the country is a two-letter code, like "FR""#),
        ),
        (
            r#"RETURN [IS_BIC("BNPAFRPP"), IS_BIC("BNPAFRPPXXX"), IS_BIC("bnpa frpp"), IS_BIC("DEUTDEFF500"), IS_BIC("BNPAZZPP"), IS_BIC("BNPAFRP"), IS_BIC("DEUTDEFF50"), IS_BIC(null), IS_BIC(42)]"#,
            ok(json!([
                true, true, true, true, false, false, false, false, false
            ])),
        ),
        ("RETURN IS_BIC()", err("IS_BIC requires 1 argument")),
        (
            r#"RETURN [IS_NIR("255081416802538"), IS_NIR("2 55 08 14 168 025 38"), IS_NIR("184067511100180"), IS_NIR("1 85 05 2A 123 456 33"), IS_NIR("2 91 07 2B 042 007 08"), IS_NIR("255081416802539"), IS_NIR("584067511100180"), IS_NIR("18406751110018"), IS_NIR(255081416802538), IS_NIR(null)]"#,
            ok(json!([
                true, true, true, true, true, false, false, false, false, false
            ])),
        ),
        (
            r#"RETURN IS_NIR("1", "2")"#,
            err("IS_NIR requires 1 argument"),
        ),
    ]);
}

#[test]
fn calendar_functions_answer_their_contract() {
    assert_rows(vec![
        (
            r#"RETURN CRON_NEXT("*/15 * * * *", "2026-12-05T10:07:00Z")"#,
            ok(json!("2026-12-05T10:15:00.000Z")),
        ),
        // 5 December 2026 is a Saturday.
        (
            r#"RETURN [CRON_NEXT("0 9 * * MON-FRI", "2026-12-05T10:07:00Z"), CRON_NEXT("0 9 * * MON-FRI", "2026-12-05T10:07:00Z", "Europe/Paris")]"#,
            ok(json!(["2026-12-07T09:00:00.000Z", "2026-12-07T08:00:00.000Z"])),
        ),
        (
            r#"RETURN [CRON_NEXT("@monthly", "2026-12-05T10:07:00Z"), CRON_NEXT("0 0 29 2 *", "2026-12-05T00:00:00Z"), CRON_NEXT("0 12 * * 0", "2026-12-05T00:00:00Z"), CRON_NEXT("0 12 * * 7", "2026-12-05T00:00:00Z"), CRON_NEXT("5,35 8-10/2 1 JAN,JUL *", "2026-12-05T00:00:00Z")]"#,
            ok(json!([
                "2027-01-01T00:00:00.000Z",
                "2028-02-29T00:00:00.000Z",
                "2026-12-06T12:00:00.000Z",
                "2026-12-06T12:00:00.000Z",
                "2027-01-01T08:05:00.000Z"
            ])),
        ),
        // A day that never comes.
        (r#"RETURN CRON_NEXT("0 0 31 2 *", "2026-12-05T10:07:00Z")"#, ok(Value::Null)),
        // Summer time: 02:30 does not exist on 28 March 2027 in Paris, and
        // comes twice on 25 October 2026 (the first one counts).
        (
            r#"RETURN [CRON_NEXT("30 2 * * *", "2027-03-27T12:00:00Z", "Europe/Paris"), CRON_NEXT("30 2 * * *", "2026-10-24T12:00:00Z", "Europe/Paris"), CRON_NEXT("0 3 * * *", "2026-10-24T12:00:00Z", "Europe/Paris")]"#,
            ok(json!([
                "2027-03-29T00:30:00.000Z",
                "2026-10-25T00:30:00.000Z",
                "2026-10-25T02:00:00.000Z"
            ])),
        ),
        // A number is seconds since the epoch, as for the date functions.
        (
            r#"RETURN CRON_NEXT("* * * * *", 1796472420)"#,
            ok(json!("2026-12-05T12:08:00.000Z")),
        ),
        // Without a date: from now.
        (r#"RETURN [IS_STRING(CRON_NEXT("* * * * *")), CRON_NEXT(null)]"#, ok(json!([true, null]))),
        (r#"RETURN CRON_NEXT("61 * * * *", "2026-12-05T10:07:00Z")"#, err("CRON_NEXT: '61' is not a minute (0 to 59)")),
        (
            r#"RETURN CRON_NEXT("* * * *", "2026-12-05T10:07:00Z")"#,
            err("CRON_NEXT: a cron expression has 5 fields (minute hour day-of-month month day-of-week), not 4"),
        ),
        (r#"RETURN CRON_NEXT("@reboot", "2026-12-05T00:00:30Z")"#, err("CRON_NEXT: unknown shorthand '@reboot'")),
        (
            r#"RETURN CRON_NEXT("* * * * *", "2026-12-05T10:07:00Z", "Mars/Olympus")"#,
            err("unknown timezone 'Mars/Olympus'"),
        ),
        (
            r#"RETURN [CRON_MATCHES("0 9 * * 1-5", "2026-12-07T09:00:00Z"), CRON_MATCHES("0 9 * * 1-5", "2026-12-07T09:01:00Z"), CRON_MATCHES("0 9 * * 1-5", "2026-12-06T09:00:00Z"), CRON_MATCHES("0 10 * * *", "2026-12-07T09:00:00Z", "Europe/Paris"), CRON_MATCHES("@daily", "2026-12-05T00:00:30Z"), CRON_MATCHES("0 0 13 * FRI", "2026-11-13T00:00:00Z"), CRON_MATCHES("0 0 13 * FRI", "2026-11-20T00:00:00Z"), CRON_MATCHES("0 0 13 * FRI", "2026-11-14T00:00:00Z")]"#,
            ok(json!([true, false, false, true, true, true, true, false])),
        ),
        (r#"RETURN CRON_MATCHES(null, "2026-12-05T00:00:30Z")"#, ok(Value::Null)),
        (r#"RETURN IS_BOOL(CRON_MATCHES("* * * * *"))"#, ok(json!(true))),
        (r#"RETURN CRON_MATCHES("0 9 * * *", "not a date")"#, err("Invalid date string 'not a date'")),
        (
            r#"RETURN HOLIDAYS("FR", 2026)"#,
            ok(json!([
                "2026-01-01", "2026-04-06", "2026-05-01", "2026-05-08", "2026-05-14", "2026-05-25",
                "2026-07-14", "2026-08-15", "2026-11-01", "2026-11-11", "2026-12-25"
            ])),
        ),
        (
            r#"RETURN [MINUS(HOLIDAYS("FR", 2026, {region: "alsace-moselle"}), HOLIDAYS("FR", 2026)), HOLIDAYS("FR", 2026, "alsace-moselle") == HOLIDAYS("FR", 2026, {region: "alsace-moselle"}), HOLIDAYS("fr", [2026, 2026]) == HOLIDAYS("FR", 2026)]"#,
            ok(json!([["2026-04-03", "2026-12-26"], true, true])),
        ),
        (
            r#"RETURN HOLIDAYS("be", [2026, 2027])"#,
            ok(json!([
                "2026-01-01", "2026-04-06", "2026-05-01", "2026-05-14", "2026-05-25", "2026-07-21",
                "2026-08-15", "2026-11-01", "2026-11-11", "2026-12-25", "2027-01-01", "2027-03-29",
                "2027-05-01", "2027-05-06", "2027-05-17", "2027-07-21", "2027-08-15", "2027-11-01",
                "2027-11-11", "2027-12-25"
            ])),
        ),
        // Europe Day since 2019 in Luxembourg; Reformation Day in 2017 in Germany.
        (
            r#"RETURN [LENGTH(HOLIDAYS("LU", 2018)), LENGTH(HOLIDAYS("LU", 2019)), "2019-05-09" IN HOLIDAYS("LU", 2019), "2017-10-31" IN HOLIDAYS("DE", 2017), "2018-10-31" IN HOLIDAYS("DE", 2018)]"#,
            ok(json!([10, 11, true, true, false])),
        ),
        (
            r#"RETURN HOLIDAYS("DE", 2026, {names: true})[1]"#,
            ok(json!({"date": "2026-04-03", "name": "Good Friday", "local_name": "Karfreitag"})),
        ),
        (
            r#"RETURN HOLIDAYS("FR", 2026, {names: true})[1]"#,
            ok(json!({"date": "2026-04-06", "name": "Easter Monday", "local_name": "Lundi de Pâques"})),
        ),
        // What DATE_BUSINESS_DAYS takes as its holidays.
        (
            r#"RETURN [DATE_BUSINESS_DAYS("2026-12-21", "2026-12-31", HOLIDAYS("FR", 2026)), DATE_BUSINESS_DAYS("2026-12-21", "2026-12-31")]"#,
            ok(json!([7, 8])),
        ),
        (r#"RETURN HOLIDAYS(null, 2026)"#, ok(Value::Null)),
        (r#"RETURN HOLIDAYS("US", 2026)"#, err("HOLIDAYS: no calendar for 'US' (known: BE, DE, FR, LU)")),
        (
            r#"RETURN HOLIDAYS("FR", 1200)"#,
            err("HOLIDAYS: the year is a number from 1583 to 9999, or an array of them"),
        ),
        (r#"RETURN HOLIDAYS("FR", 2026.5)"#, err("HOLIDAYS: the year is a number from 1583 to 9999")),
        (
            r#"RETURN HOLIDAYS("FR", 2026, {region: "bayern"})"#,
            err("HOLIDAYS: unknown region 'bayern' of FR (known: alsace-moselle)"),
        ),
        (r#"RETURN HOLIDAYS("FR")"#, err("HOLIDAYS requires 2-3 arguments: country, year, [options]")),
    ]);
}

#[test]
fn membership_lambdas_and_digests_answer_their_contract() {
    assert_rows(vec![
        (
            "RETURN [CONTAINS_ANY([1, 2, 3], [3, 9]), CONTAINS_ANY([1, 2, 3], [8, 9]), CONTAINS_ALL([1, 2, 3], [3, 1]), \
             CONTAINS_ALL([1, 2, 3], [3, 9]), CONTAINS_ANY([1], []), CONTAINS_ALL([1], [])]",
            ok(json!([true, false, true, false, false, true])),
        ),
        (
            r#"RETURN [CONTAINS_ANY("hello world", ["xyz", "wor"]), CONTAINS_ALL("hello world", ["hello", "wor"]), CONTAINS_ALL("hello world", ["hello", "xyz"])]"#,
            ok(json!([true, true, false])),
        ),
        (
            "RETURN [CONTAINS_ANY(null, [1]), CONTAINS_ANY([1], null), CONTAINS_ANY([1, 1.0], [1.0]), \
             CONTAINS_ALL([[1, 2], {a: 1}], [{a: 1}, [1, 2]])]",
            ok(json!([null, null, true, true])),
        ),
        (
            r#"RETURN CONTAINS_ANY("abc", [1])"#,
            err("CONTAINS_ANY: in a text only texts can be looked for, not number"),
        ),
        ("RETURN CONTAINS_ALL(5, [1])", err("CONTAINS_ALL: the first argument must be an array or a text, not number")),
        ("RETURN CONTAINS_ANY([1], 1)", err("CONTAINS_ANY: the values to look for must be an array")),
        ("RETURN CONTAINS_ANY([1])", err("CONTAINS_ANY requires 2 arguments")),
        (
            "RETURN [TAKE_WHILE([1, 2, 5, 1, 2], x -> x < 3), DROP_WHILE([1, 2, 5, 1, 2], x -> x < 3), \
             FIND_INDEX([1, 2, 5, 1, 2], x -> x > 2), FIND_INDEX([1, 2], x -> x > 9)]",
            ok(json!([[1, 2], [5, 1, 2], 2, -1])),
        ),
        (
            "RETURN [TAKE_WHILE([], x -> true), DROP_WHILE([1, 2], x -> true), TAKE_WHILE([1, 2], x -> false), \
             DROP_WHILE([1, 2], x -> false), FIND_INDEX([], x -> true)]",
            ok(json!([[], [], [], [1, 2], -1])),
        ),
        // Through a pipe, on objects, and reading a variable of the query.
        ("RETURN [1, 2, 5, 1] |> TAKE_WHILE(x -> x < 3)", ok(json!([1, 2]))),
        (
            "RETURN [DROP_WHILE([{a: 1}, {a: 5}, {a: 2}], x -> x.a < 3), FIND_INDEX([{a: 1}, {a: 5}], x -> x.a == 5)]",
            ok(json!([[{"a": 5}, {"a": 2}], 1])),
        ),
        ("LET lim = 3 RETURN TAKE_WHILE([1, 2, 5], x -> x < lim)", ok(json!([1, 2]))),
        (
            "RETURN TAKE_WHILE([1, 2], 3)",
            err("TAKE_WHILE takes an array and a lambda: TAKE_WHILE(array, x -> condition)"),
        ),
        ("RETURN DROP_WHILE([1, 2])", err("DROP_WHILE takes an array and a lambda")),
        ("RETURN FIND_INDEX([1, 2], 1)", err("FIND_INDEX takes an array and a lambda")),
        ("RETURN TAKE_WHILE(null, x -> x)", err("TAKE_WHILE expects an array as first argument")),
        (r#"RETURN FIND_INDEX("abc", x -> x)"#, err("FIND_INDEX expects an array as first argument")),
        (
            r#"RETURN HMAC_SHA512("key", "The quick brown fox jumps over the lazy dog")"#,
            ok(json!(
                "b42af09057bac1e2d41708e48a902e09b5ff7f12ab428a4fe86653c73dd248fb82f948a549f7b791a5b41915ee4d1ec3935357e4e2317250d0372afa2ebeeb3a"
            )),
        ),
        (r#"RETURN [HMAC_SHA512(null, "x"), HMAC_SHA512("k", null)]"#, ok(json!([null, null]))),
        (r#"RETURN HMAC_SHA512("k")"#, err("HMAC_SHA512 requires 2 arguments: key, message")),
        (
            r#"RETURN [BCRYPT_VERIFY("$2a$04$UuTkLRZZ6QofpDOlMz32MuuxEHA43WOemOYHPz6.SjsVsyO1tDU96", "password"), BCRYPT_VERIFY("$2a$04$UuTkLRZZ6QofpDOlMz32MuuxEHA43WOemOYHPz6.SjsVsyO1tDU96", "Password"), BCRYPT_VERIFY(null, "x"), BCRYPT_VERIFY("$2a$04$UuTkLRZZ6QofpDOlMz32MuuxEHA43WOemOYHPz6.SjsVsyO1tDU96", null)]"#,
            ok(json!([true, false, null, null])),
        ),
        (r#"RETURN BCRYPT_VERIFY("not a hash", "x")"#, err("BCRYPT_VERIFY: invalid hash format")),
        (
            r#"RETURN BCRYPT_VERIFY("$2b$15$EGdrhbKUv8Oc9vGiXX0HQOxSg445d458Muh7DAHskb6QbtCvdxcie", "x")"#,
            err("BCRYPT_VERIFY: the cost of the hash exceeds the policy (cost <= 14)"),
        ),
        (r#"RETURN BCRYPT_VERIFY("x")"#, err("BCRYPT_VERIFY requires 2 arguments: hash, password")),
        (
            r#"FOR i IN 1..65 RETURN BCRYPT_VERIFY("$2a$04$UuTkLRZZ6QofpDOlMz32MuuxEHA43WOemOYHPz6.SjsVsyO1tDU96", "password")"#,
            err("BCRYPT_VERIFY: at most 64 password hashing calls per query"),
        ),
    ]);
}

#[test]
fn graph_measures_answer_their_contract() {
    assert_rows(vec![
        // Largest component first, each named by its first node.
        (
            r#"RETURN CONNECTED_COMPONENTS("links")"#,
            ok(json!([
                {"node": "n/a", "component": "n/a", "size": 5},
                {"node": "n/b", "component": "n/a", "size": 5},
                {"node": "n/c", "component": "n/a", "size": 5},
                {"node": "n/d", "component": "n/a", "size": 5},
                {"node": "n/e", "component": "n/a", "size": 5},
                {"node": "n/f", "component": "n/f", "size": 2},
                {"node": "n/g", "component": "n/f", "size": 2}
            ])),
        ),
        (
            r#"RETURN CONNECTED_COMPONENTS("links", {limit: 2})[*].node"#,
            ok(json!(["n/a", "n/b"])),
        ),
        (
            r#"FOR c IN CONNECTED_COMPONENTS("links") COLLECT component = c.component AGGREGATE n = COUNT() SORT n DESC RETURN [component, n]"#,
            ok(json!(["n/a", 5])),
        ),
        // Shortest paths follow the edges' direction by default.
        (
            r#"RETURN BETWEENNESS("links")"#,
            ok(json!([
                {"node": "n/c", "score": 5.0},
                {"node": "n/b", "score": 3.0},
                {"node": "n/d", "score": 3.0},
                {"node": "n/a", "score": 1.0},
                {"node": "n/e", "score": 0.0},
                {"node": "n/f", "score": 0.0},
                {"node": "n/g", "score": 0.0}
            ])),
        ),
        (
            r#"RETURN BETWEENNESS("links", {directed: false, limit: 3})"#,
            ok(json!([
                {"node": "n/c", "score": 4.0},
                {"node": "n/d", "score": 3.0},
                {"node": "n/a", "score": 0.0}
            ])),
        ),
        // Of the 15 pairs of the six other nodes.
        (
            r#"RETURN BETWEENNESS("links", {directed: false, normalized: true, limit: 2})[*].score"#,
            ok(json!([0.26666666666666666, 0.2])),
        ),
        // From every node, a sample is the exact answer.
        (
            r#"RETURN BETWEENNESS("links", {sample: 7}) == BETWEENNESS("links")"#,
            ok(json!(true)),
        ),
        (
            r#"RETURN LENGTH(BETWEENNESS("links", {sample: 3}))"#,
            ok(json!(7)),
        ),
        (
            r#"RETURN CLOSENESS("links")"#,
            ok(json!([
                {"node": "n/c", "score": 0.4444444444444444},
                {"node": "n/b", "score": 0.3333333333333333},
                {"node": "n/a", "score": 0.26666666666666666},
                {"node": "n/d", "score": 0.16666666666666666},
                {"node": "n/f", "score": 0.16666666666666666},
                {"node": "n/e", "score": 0.0},
                {"node": "n/g", "score": 0.0}
            ])),
        ),
        (
            r#"RETURN CLOSENESS("links", {directed: false})[*].score"#,
            ok(json!([
                0.5333333333333333,
                0.4444444444444444,
                0.38095238095238093,
                0.38095238095238093,
                0.2962962962962963,
                0.16666666666666666,
                0.16666666666666666
            ])),
        ),
        (
            r#"RETURN TRIANGLE_COUNT("links")"#,
            ok(json!([
                {"node": "n/a", "triangles": 1, "coefficient": 1.0},
                {"node": "n/b", "triangles": 1, "coefficient": 1.0},
                {"node": "n/c", "triangles": 1, "coefficient": 0.3333333333333333},
                {"node": "n/d", "triangles": 0, "coefficient": 0.0},
                {"node": "n/e", "triangles": 0, "coefficient": 0.0},
                {"node": "n/f", "triangles": 0, "coefficient": 0.0},
                {"node": "n/g", "triangles": 0, "coefficient": 0.0}
            ])),
        ),
        (
            r#"RETURN TRIANGLE_COUNT("links", {limit: 1})[*].node"#,
            ok(json!(["n/a"])),
        ),
        // A collection without edges is an empty graph.
        (
            r#"RETURN [CONNECTED_COMPONENTS("empty"), BETWEENNESS("empty"), CLOSENESS("empty"), TRIANGLE_COUNT("empty")]"#,
            ok(json!([[], [], [], []])),
        ),
        (r#"RETURN CONNECTED_COMPONENTS("nope")"#, err("nope")),
        (
            r#"RETURN CONNECTED_COMPONENTS("links", {bogus: 1})"#,
            err("CONNECTED_COMPONENTS: unknown option 'bogus'"),
        ),
        (
            r#"RETURN CLOSENESS("links", {sample: 2})"#,
            err("CLOSENESS: unknown option 'sample'"),
        ),
        (
            r#"RETURN BETWEENNESS("links", {sample: 0})"#,
            err("BETWEENNESS: option 'sample' must be at least 1"),
        ),
        (
            r#"RETURN BETWEENNESS("links", 5)"#,
            err("BETWEENNESS: options must be an object"),
        ),
        (
            "RETURN TRIANGLE_COUNT()",
            err("TRIANGLE_COUNT requires 1-2 args: edge_collection, [options]"),
        ),
        (
            "RETURN CLOSENESS(null)",
            err("CLOSENESS: edge_collection must be string"),
        ),
    ]);
}

/// What writing the reference pages turned up, each as the page now says.
#[test]
fn corrections_from_the_reference_pages_hold() {
    assert_rows(vec![
        // Points on a line: exactly 1, not a digit short of it.
        (
            "RETURN [CORR([3, 5, 7, 9, 11], [1, 2, 3, 4, 5]), REGR_R2([3, 5, 7, 9, 11], [1, 2, 3, 4, 5]), CORR([11, 9, 7, 5, 3], [1, 2, 3, 4, 5])]",
            ok(json!([1.0, 1.0, -1.0])),
        ),
        // Without its argument, as AVG(): null, not an unknown function.
        (
            "FOR x IN [1, 2] COLLECT AGGREGATE a = VECTOR_AVG(), b = AVG() RETURN [a, b]",
            ok(json!([null, null])),
        ),
        // Times written as dates, the end too; text that is no date is said.
        (
            r#"LET s = [{t: "2026-12-05T10:00:00Z", v: 10}, {t: "2026-12-05T11:00:00Z", v: 20}, {t: "2026-12-05T14:00:00Z", v: 99}]
               RETURN [TIME_WEIGHTED_AVG(s), TIME_WEIGHTED_AVG(s, null, "2026-12-05T18:00:00Z"), ZSCORE(s, "1h")[*].v, LTTB(s, 2)[*].v]"#,
            ok(json!([17.5, 58.25, [null, null, null], [10, 99]])),
        ),
        (
            r#"RETURN TIME_WEIGHTED_AVG([{t: "soon", v: 1}, {t: "later", v: 2}])"#,
            err(r#"TIME_WEIGHTED_AVG: a point's time is neither milliseconds nor a date: "soon""#),
        ),
        (
            r#"RETURN TIME_WEIGHTED_AVG([{t: 0, v: 1}], null, "tomorrow")"#,
            err("TIME_WEIGHTED_AVG: the end is a time in milliseconds or a date"),
        ),
        // A whole number written as a float is a whole number.
        (
            r#"RETURN [LTTB([1, 5, 2, 8, 3, 9, 4, 7, 2, 6], 4.0) == LTTB([1, 5, 2, 8, 3, 9, 4, 7, 2, 6], 4), ZSCORE([1, 5, 2, 8], 3.0) == ZSCORE([1, 5, 2, 8], 3), GEOHASH_ENCODE([2.3522, 48.8566], 5.0), TEXT_CHUNK("alpha beta gamma", 12.0, 0.0), LENGTH(MMR([[1, 0], [0, 1]], [1, 0], 1.0)), LENGTH(HOLIDAYS("FR", 2026.0))]"#,
            ok(json!([true, true, "u09tv", ["alpha beta", "gamma"], 1, 11])),
        ),
        ("RETURN LTTB([1, 5, 2, 8], 2.5)", err("LTTB")),
        // A year named twice is read once.
        (
            r#"RETURN LENGTH(HOLIDAYS("FR", [2026, 2026], {names: true})) == LENGTH(HOLIDAYS("FR", 2026))"#,
            ok(json!(true)),
        ),
        // The month of a NIR, and no department 00, whatever the key.
        (
            r#"RETURN [IS_NIR("255201416802536"), IS_NIR("255351416802582"), IS_NIR("255131416802521"), IS_NIR("100000000000047"), IS_NIR("255080016802528")]"#,
            ok(json!([true, true, false, false, false])),
        ),
        // A cost bcrypt does not have is no hash, not a wrong password.
        (
            r#"RETURN BCRYPT_VERIFY("$2a$03$UuTkLRZZ6QofpDOlMz32MuuxEHA43WOemOYHPz6.SjsVsyO1tDU96", "password")"#,
            err("BCRYPT_VERIFY: invalid hash format"),
        ),
        (
            r#"RETURN BCRYPT_VERIFY("$2a$4$UuTkLRZZ6QofpDOlMz32MuuxEHA43WOemOYHPz6.SjsVsyO1tDU96", "password")"#,
            err("BCRYPT_VERIFY: invalid hash format"),
        ),
        // A word that fits in a piece is not cut; the overlap gives way
        // to the next word.
        (
            r#"RETURN [TEXT_CHUNK("ab abcdefgh xy", 8), TEXT_CHUNK("alpha beta gamma delta epsilon zeta", 12, 6)]"#,
            ok(json!([
                ["ab", "abcdefgh", "xy"],
                ["alpha beta", "beta gamma", "gamma delta", "epsilon zeta"]
            ])),
        ),
        // A precision is the least number of digits of an integer.
        (
            r#"RETURN [FORMAT("%.4x", 255), FORMAT("%.3o|%.8b|%.3d", 8, 5, 7), FORMAT("%i|%F", 3, 1.5)]"#,
            ok(json!(["00ff", "010|00000101|007", "3|1.500000"])),
        ),
        (
            r#"RETURN FORMAT("%s")"#,
            err("FORMAT: the template needs 1 value, 0 given"),
        ),
        (
            r#"RETURN FORMAT("%q", 1)"#,
            err("(known: s d i f F e E x X o b, and %%)"),
        ),
        // As many as REGEX_MATCHES returns, empty matches included (one
        // that touches the match before it is not one).
        (
            r#"RETURN [REGEX_COUNT("ab", ""), REGEX_COUNT("ab", "x*"), REGEX_COUNT("a1b22", "[0-9]*")]"#,
            ok(json!([3, 3, 3])),
        ),
        // A null date is no date; no date at all is now.
        (
            r#"RETURN [CRON_NEXT("0 9 * * *", null), CRON_MATCHES("0 9 * * *", null), IS_STRING(CRON_NEXT("0 9 * * *"))]"#,
            ok(json!([null, null, true])),
        ),
        // A range of days may end on Sunday.
        (
            r#"RETURN [CRON_NEXT("0 0 * * SAT-SUN", "2026-12-05T10:07:00Z"), CRON_NEXT("0 0 * * 5-0", "2026-12-06T10:07:00Z")]"#,
            ok(json!(["2026-12-06T00:00:00.000Z", "2026-12-11T00:00:00.000Z"])),
        ),
        (
            r#"RETURN CRON_NEXT("0 24 * * *", "2026-12-05T10:07:00Z")"#,
            err("'24' is not an hour (0 to 23)"),
        ),
        // A time that comes twice is taken twice, one that does not exist
        // is skipped: CRON_NEXT is the first minute CRON_MATCHES accepts.
        (
            r#"RETURN [CRON_NEXT("30 2 * * *", "2026-10-25T00:30:00Z", "Europe/Paris"), CRON_MATCHES("30 2 * * *", "2026-10-25T01:30:00Z", "Europe/Paris"), CRON_NEXT("30 2 * * *", "2026-03-28T02:00:00Z", "Europe/Paris")]"#,
            ok(json!(["2026-10-25T01:30:00.000Z", true, "2026-03-30T00:30:00.000Z"])),
        ),
        // Events without a time are said, not counted as none.
        (
            "RETURN FUNNEL([{type: 'view', when: 1000}, {type: 'cart', when: 2000}], ['view', 'cart'])",
            err("FUNNEL: no event has a time at t, ts, time, at: name its field with the option 'time'"),
        ),
        (
            "RETURN FUNNEL([{type: 'view', when: 1000}, {type: 'cart', when: 2000}], ['view', 'cart'], null, {time: 'when'})[*].count",
            ok(json!([1, 1])),
        ),
        (
            "RETURN RETENTION([{u: 1, day: '2026-03-01'}], 'day', {by: 'u'})",
            err("RETENTION: no event has a time at t, ts, time, at"),
        ),
        (
            "RETURN FUNNEL([{type: 'view', ts: 1000}], ['view'], null, {by: 3})",
            err("FUNNEL: option 'by' must be the name of a field, as text"),
        ),
        (
            "RETURN RETENTION([], 'day', {by: 'u', timezone: 5})",
            err("RETENTION: option 'timezone' is the name of a time zone, as text"),
        ),
    ]);
}

/// The second set: shape statistics and their aggregates, A/B tests, the
/// weighted average, forecasts, H3, JSON Schema, locales and currencies,
/// codes and postcodes, user agents, UUIDv5, LLM calls without a provider.
#[test]
fn second_set_answers_its_contract() {
    assert_rows(vec![
        // Aggregates over a collection walk, as their function forms.
        (
            "FOR x IN [3, 4, 5, 2, 3, 4, 5, 6, 4, 7] COLLECT AGGREGATE s = SKEWNESS(x), k = KURTOSIS(x), m = MAD(x) RETURN [ROUND(s, 6), ROUND(k, 6), m]",
            ok(json!([0.359543, -0.1518, 1.0])),
        ),
        (
            "LET xs = [3, 4, 5, 2, 3, 4, 5, 6, 4, 7] RETURN [ROUND(SKEWNESS(xs), 6), ROUND(KURTOSIS(xs), 6), MAD(xs), SKEWNESS([1, 2]), KURTOSIS([4, 4, 4, 4])]",
            ok(json!([0.359543, -0.1518, 1.0, null, null])),
        ),
        (
            "RETURN (FOR b IN [{p: 10, q: 2, g: 'a'}, {p: 4, q: 1, g: 'a'}, {p: 7, q: 0, g: 'b'}] COLLECT g = b.g AGGREGATE w = WEIGHTED_AVG(b.p, b.q) RETURN [g, w])",
            ok(json!([["a", 8.0], ["b", null]])),
        ),
        (
            "RETURN WEIGHTED_AVG([10, 4, null], [2, 1, 5])",
            ok(json!(8.0)),
        ),
        (
            "LET r = PROPORTION_TEST(200, 2000, 260, 2000) RETURN [r.rate_a, r.rate_b, ROUND(r.p_value, 9), r.significant]",
            ok(json!([0.1, 0.13, 0.002942093, true])),
        ),
        (
            "RETURN PROPORTION_TEST(30, 20, 1, 2)",
            err("PROPORTION_TEST"),
        ),
        (
            "LET r = T_TEST([19.7, 20.1, 20.3, 19.9, 20.4], [20.6, 20.9, 20.5, 21.2, 20.8]) RETURN [ROUND(r.t, 6), ROUND(r.df, 6), ROUND(r.p_value, 9), r.significant]",
            ok(json!([4.063195, 7.984128, 0.003632478, true])),
        ),
        (
            "RETURN [FORECAST_LINEAR([10, 12, 14, 16], [4, 5]), FORECAST_LINEAR([5], 1)]",
            ok(json!([[18.0, 20.0], null])),
        ),
        // H3: the example of the H3 documentation.
        (
            "LET c = H3_CELL({lat: 37.775938728915946, lon: -122.41795063018799}, 9) RETURN [c, LENGTH(H3_NEIGHBORS(c)), H3_NEIGHBORS(c)[0] == c, LENGTH(H3_BOUNDARY(c).coordinates[0]), H3_CELL(H3_CENTER(c), 9) == c]",
            ok(json!(["8928308280fffff", 7, true, 7, true])),
        ),
        ("RETURN H3_CELL([0, 0], 16)", err("H3_CELL: the resolution")),
        // JSON Schema, and no fetch of an outside $ref.
        (
            "LET s = {type: 'object', required: ['name'], properties: {age: {type: 'integer', minimum: 0}}} RETURN [JSON_SCHEMA_VALID({name: 'Ada', age: 3}, s), JSON_SCHEMA_VALID({age: -1}, s), JSON_SCHEMA_ERRORS({name: 'Ada', age: -1}, s)[*].path]",
            ok(json!([true, false, ["/age"]])),
        ),
        (
            "RETURN JSON_SCHEMA_VALID(1, {'$ref': 'http://127.0.0.1:9/schema.json'})",
            err("JSON_SCHEMA_VALID: the $ref 'http://127.0.0.1:9/schema.json' points outside the schema"),
        ),
        // Dates and numbers in a language.
        (
            "RETURN [DATE_FORMAT('2024-12-06T12:00:00Z', '%A %-d %B %Y', null, 'fr'), HUMAN_TIME('2024-12-06T11:55:00Z', '2024-12-06T12:00:00Z', 'fr'), NUMBER_FORMAT(1234.5, 2, 'en', 'EUR'), NUMBER_FORMAT(-5, 2, null, 'USD')]",
            ok(json!(["vendredi 6 décembre 2024", "il y a 5 minutes", "€1,234.50", "-$5.00"])),
        ),
        (
            "RETURN HUMAN_TIME('2024-12-06T11:55:00Z', null, 'tlh')",
            err("HUMAN_TIME: unknown locale 'tlh'"),
        ),
        // Codes.
        (
            "RETURN [IS_ISBN('978-0-306-40615-7'), IS_ISBN('0-306-40615-2'), IS_ISBN('978-0-306-40615-8'), IS_EAN('4006381333931'), IS_EAN('4006381333932'), IS_POSTCODE('75001', 'FR'), IS_POSTCODE('SW1A 1AA', 'GB'), IS_POSTCODE('7500', 'FR')]",
            ok(json!([true, true, false, true, false, true, true, false])),
        ),
        ("RETURN IS_POSTCODE('1234', 'ZZ')", err("IS_POSTCODE")),
        (
            "LET u = PARSE_USER_AGENT('Mozilla/5.0 (iPhone; CPU iPhone OS 17_2 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.2 Mobile/15E148 Safari/604.1') RETURN [u.browser, u.os, u.device, u.bot, PARSE_USER_AGENT('curl/8.4.0').bot]",
            ok(json!(["Safari", "iOS", "mobile", false, true])),
        ),
        (
            "RETURN UUIDV5('dns', 'www.example.com')",
            ok(json!("2ed6657d-e927-568b-95e1-2665a8aea6a2")),
        ),
        // Geometry.
        (
            "LET d = GEO_DESTINATION([0, 0], 111194.92664455873, 90) RETURN [ROUND(d.coordinates[0], 6), ROUND(d.coordinates[1], 6)]",
            ok(json!([1.0, 0.0])),
        ),
        (
            "RETURN LENGTH(GEO_SIMPLIFY({type: 'LineString', coordinates: [[0, 0], [0.0001, 0.000001], [0.0002, 0], [1, 0]]}, 10).coordinates)",
            ok(json!(2)),
        ),
        // Without an LLM provider, null as EXTRACT; arguments still checked.
        ("RETURN LLM(null)", ok(json!(null))),
        ("RETURN CLASSIFY('hello', ['a'])", err("CLASSIFY: the labels")),
        ("RETURN LLM('hi', {temperature: '1'})", err("LLM: unknown option 'temperature'")),
        ("RETURN LLM('hi', {provider: 'nope'})", err("LLM: unknown provider 'nope' (known: openai, anthropic, ollama, gemini)")),
        // Arguments are checked before a null input returns.
        ("RETURN CLASSIFY(null, ['a'])", err("CLASSIFY: the labels")),
        ("RETURN DATE_FORMAT(null, '%B', null, 'klingon')", err("DATE_FORMAT: unknown locale 'klingon'")),
        ("RETURN H3_CELL(null, 99)", err("H3_CELL: the resolution")),
        ("RETURN FORECAST_LINEAR([1, 2, 3], '2026-01-01T00:00:00Z')", err("FORECAST_LINEAR: the series is an array of numbers, so a time to forecast is a position (0 for the first value), not text")),
        (
            "RETURN [WEIGHTED_AVG([0.1, 0.1, 0.1], [1, 1, 1]), MAD([1, 'x', 2, 3]), PARSE_USER_AGENT('Mozilla/5.0 (Linux; Android 10; CUBOT X30) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Mobile Safari/537.36').bot, IS_POSTCODE('SW1A  1AA', 'GB'), JSON_SCHEMA_VALID('nope', {format: 'email'})]",
            ok(json!([0.1, 1.0, false, true, false])),
        ),
        ("RETURN H3_BOUNDARY(H3_CELL([180, 0], 3)).type", ok(json!("MultiPolygon"))),
    ]);
}
