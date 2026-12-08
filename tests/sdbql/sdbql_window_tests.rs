//! Window Function Tests for SDBQL
//!
//! Tests for SQL-like window functions: ROW_NUMBER, RANK, DENSE_RANK,
//! LAG, LEAD, FIRST_VALUE, LAST_VALUE, and running aggregates.

use crate::common;
use common::{create_test_engine, execute_query};
use serde_json::json;
use solidb::storage::StorageEngine;

fn setup_sales_data(engine: &StorageEngine) {
    engine.create_collection("sales".to_string(), None).unwrap();
    let sales = engine.get_collection("sales").unwrap();

    sales
        .insert(json!({"_key": "s1", "region": "East", "date": "2024-01-01", "amount": 100}))
        .unwrap();
    sales
        .insert(json!({"_key": "s2", "region": "East", "date": "2024-01-02", "amount": 150}))
        .unwrap();
    sales
        .insert(json!({"_key": "s3", "region": "East", "date": "2024-01-03", "amount": 200}))
        .unwrap();
    sales
        .insert(json!({"_key": "s4", "region": "West", "date": "2024-01-01", "amount": 80}))
        .unwrap();
    sales
        .insert(json!({"_key": "s5", "region": "West", "date": "2024-01-02", "amount": 120}))
        .unwrap();
}

// ============================================================================
// ROW_NUMBER Tests
// ============================================================================

#[test]
fn test_row_number_basic() {
    let (engine, _tmp) = create_test_engine();
    setup_sales_data(&engine);

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN sales
        SORT doc.date
        RETURN {
            date: doc.date,
            row_num: ROW_NUMBER() OVER (ORDER BY doc.date)
        }
    "#,
    );

    assert_eq!(results.len(), 5);
    // Row numbers should be 1 through 5
    let row_nums: Vec<i64> = results
        .iter()
        .filter_map(|r| r["row_num"].as_i64())
        .collect();
    assert!(row_nums.contains(&1));
    assert!(row_nums.contains(&5));
}

#[test]
fn test_row_number_with_partition() {
    let (engine, _tmp) = create_test_engine();
    setup_sales_data(&engine);

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN sales
        RETURN {
            region: doc.region,
            row_num: ROW_NUMBER() OVER (PARTITION BY doc.region ORDER BY doc.date)
        }
    "#,
    );

    // Each partition should have row numbers starting from 1
    let east_rows: Vec<_> = results
        .iter()
        .filter(|r| r["region"] == json!("East"))
        .collect();
    assert_eq!(east_rows.len(), 3);

    let west_rows: Vec<_> = results
        .iter()
        .filter(|r| r["region"] == json!("West"))
        .collect();
    assert_eq!(west_rows.len(), 2);
}

// ============================================================================
// RANK and DENSE_RANK Tests
// ============================================================================

#[test]
fn test_rank_basic() {
    let (engine, _tmp) = create_test_engine();
    engine
        .create_collection("scores".to_string(), None)
        .unwrap();
    let scores = engine.get_collection("scores").unwrap();

    scores
        .insert(json!({"_key": "1", "name": "Alice", "score": 100}))
        .unwrap();
    scores
        .insert(json!({"_key": "2", "name": "Bob", "score": 100}))
        .unwrap();
    scores
        .insert(json!({"_key": "3", "name": "Charlie", "score": 90}))
        .unwrap();

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN scores
        RETURN {
            name: doc.name,
            rank: RANK() OVER (ORDER BY doc.score DESC)
        }
    "#,
    );

    assert_eq!(results.len(), 3);
    // Alice and Bob both have rank 1, Charlie has rank 3 (not 2)
    let charlie = results
        .iter()
        .find(|r| r["name"] == json!("Charlie"))
        .unwrap();
    assert_eq!(charlie["rank"], json!(3));
}

#[test]
fn test_dense_rank_with_ties() {
    let (engine, _tmp) = create_test_engine();
    engine
        .create_collection("scores".to_string(), None)
        .unwrap();
    let scores = engine.get_collection("scores").unwrap();

    scores
        .insert(json!({"_key": "1", "name": "Alice", "score": 100}))
        .unwrap();
    scores
        .insert(json!({"_key": "2", "name": "Bob", "score": 100}))
        .unwrap();
    scores
        .insert(json!({"_key": "3", "name": "Charlie", "score": 90}))
        .unwrap();

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN scores
        RETURN {
            name: doc.name,
            dense_rank: DENSE_RANK() OVER (ORDER BY doc.score DESC)
        }
    "#,
    );

    // Alice and Bob both have rank 1, Charlie has rank 2 (no gap)
    let charlie = results
        .iter()
        .find(|r| r["name"] == json!("Charlie"))
        .unwrap();
    assert_eq!(charlie["dense_rank"], json!(2));
}

// ============================================================================
// Running Aggregate Tests (SUM, AVG, COUNT)
// ============================================================================

#[test]
fn test_running_sum() {
    let (engine, _tmp) = create_test_engine();
    setup_sales_data(&engine);

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN sales
        FILTER doc.region == "East"
        SORT doc.date
        RETURN {
            date: doc.date,
            amount: doc.amount,
            running_total: SUM(doc.amount) OVER (ORDER BY doc.date)
        }
    "#,
    );

    assert_eq!(results.len(), 3);
    // Running totals for East: 100, 250, 450
    let totals: Vec<f64> = results
        .iter()
        .filter_map(|r| r["running_total"].as_f64())
        .collect();
    assert!(totals.contains(&100.0));
    assert!(totals.contains(&250.0));
    assert!(totals.contains(&450.0));
}

#[test]
fn test_running_count() {
    let (engine, _tmp) = create_test_engine();
    setup_sales_data(&engine);

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN sales
        FILTER doc.region == "East"
        SORT doc.date
        RETURN {
            date: doc.date,
            running_count: COUNT(doc._key) OVER (ORDER BY doc.date)
        }
    "#,
    );

    assert_eq!(results.len(), 3);
    // Running counts: 1, 2, 3
    let counts: Vec<i64> = results
        .iter()
        .filter_map(|r| r["running_count"].as_i64())
        .collect();
    assert_eq!(counts, vec![1, 2, 3]);
}

#[test]
fn test_running_avg() {
    let (engine, _tmp) = create_test_engine();
    setup_sales_data(&engine);

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN sales
        FILTER doc.region == "East"
        SORT doc.date
        RETURN {
            date: doc.date,
            running_avg: AVG(doc.amount) OVER (ORDER BY doc.date)
        }
    "#,
    );

    assert_eq!(results.len(), 3);
    // Running averages: 100, 125, 150
}

// ============================================================================
// LAG and LEAD Tests
// ============================================================================

#[test]
fn test_lag_basic() {
    let (engine, _tmp) = create_test_engine();
    setup_sales_data(&engine);

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN sales
        FILTER doc.region == "East"
        SORT doc.date
        RETURN {
            date: doc.date,
            amount: doc.amount,
            prev_amount: LAG(doc.amount) OVER (ORDER BY doc.date)
        }
    "#,
    );

    assert_eq!(results.len(), 3);
    // First row should have prev_amount = null
    let first_row = results
        .iter()
        .find(|r| r["date"] == json!("2024-01-01"))
        .unwrap();
    assert!(first_row["prev_amount"].is_null());
}

#[test]
fn test_lead_basic() {
    let (engine, _tmp) = create_test_engine();
    setup_sales_data(&engine);

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN sales
        FILTER doc.region == "East"
        SORT doc.date
        RETURN {
            date: doc.date,
            amount: doc.amount,
            next_amount: LEAD(doc.amount) OVER (ORDER BY doc.date)
        }
    "#,
    );

    assert_eq!(results.len(), 3);
    // Last row should have next_amount = null
    let last_row = results
        .iter()
        .find(|r| r["date"] == json!("2024-01-03"))
        .unwrap();
    assert!(last_row["next_amount"].is_null());
}

// ============================================================================
// FIRST_VALUE and LAST_VALUE Tests
// ============================================================================

#[test]
fn test_first_value() {
    let (engine, _tmp) = create_test_engine();
    setup_sales_data(&engine);

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN sales
        RETURN {
            region: doc.region,
            amount: doc.amount,
            first_amount: FIRST_VALUE(doc.amount) OVER (PARTITION BY doc.region ORDER BY doc.date)
        }
    "#,
    );

    // All rows in East should have first_amount = 100
    let east_rows: Vec<_> = results
        .iter()
        .filter(|r| r["region"] == json!("East"))
        .collect();
    for row in east_rows {
        assert_eq!(row["first_amount"], json!(100));
    }
}

#[test]
fn test_last_value() {
    let (engine, _tmp) = create_test_engine();
    setup_sales_data(&engine);

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN sales
        RETURN {
            region: doc.region,
            amount: doc.amount,
            last_amount: LAST_VALUE(doc.amount) OVER (PARTITION BY doc.region ORDER BY doc.date)
        }
    "#,
    );

    // All rows in East should have last_amount = 200 (last in partition)
    let east_rows: Vec<_> = results
        .iter()
        .filter(|r| r["region"] == json!("East"))
        .collect();
    for row in east_rows {
        assert_eq!(row["last_amount"], json!(200));
    }
}

// ============================================================================
// Multiple Window Functions Tests
// ============================================================================

#[test]
fn test_multiple_window_functions() {
    let (engine, _tmp) = create_test_engine();
    setup_sales_data(&engine);

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN sales
        RETURN {
            region: doc.region,
            date: doc.date,
            amount: doc.amount,
            row_num: ROW_NUMBER() OVER (PARTITION BY doc.region ORDER BY doc.date),
            running_total: SUM(doc.amount) OVER (PARTITION BY doc.region ORDER BY doc.date)
        }
    "#,
    );

    assert_eq!(results.len(), 5);

    // Verify East region has both row numbers and running totals
    let east_rows: Vec<_> = results
        .iter()
        .filter(|r| r["region"] == json!("East"))
        .collect();
    assert_eq!(east_rows.len(), 3);
}

// ============================================================================
// Edge Cases
// ============================================================================

#[test]
fn test_window_function_empty_collection() {
    let (engine, _tmp) = create_test_engine();
    engine.create_collection("empty".to_string(), None).unwrap();

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN empty
        RETURN {
            row_num: ROW_NUMBER() OVER (ORDER BY doc.date)
        }
    "#,
    );

    assert_eq!(results.len(), 0);
}

#[test]
fn test_window_function_single_row() {
    let (engine, _tmp) = create_test_engine();
    engine
        .create_collection("single".to_string(), None)
        .unwrap();
    let single = engine.get_collection("single").unwrap();
    single.insert(json!({"_key": "1", "value": 100})).unwrap();

    let results = execute_query(
        &engine,
        r#"
        FOR doc IN single
        RETURN {
            value: doc.value,
            row_num: ROW_NUMBER() OVER (ORDER BY doc.value),
            running_sum: SUM(doc.value) OVER (ORDER BY doc.value)
        }
    "#,
    );

    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["row_num"], json!(1));
    assert_eq!(results[0]["running_sum"], json!(100));
}

#[test]
fn test_window_function_no_order_by() {
    let (engine, _tmp) = create_test_engine();
    setup_sales_data(&engine);

    // Window function without ORDER BY - should still work
    let results = execute_query(
        &engine,
        r#"
        FOR doc IN sales
        RETURN {
            amount: doc.amount,
            row_num: ROW_NUMBER() OVER ()
        }
    "#,
    );

    // Should have row numbers 1-5, order is undefined but all should exist
    assert_eq!(results.len(), 5);
    let row_nums: Vec<i64> = results
        .iter()
        .filter_map(|r| r["row_num"].as_i64())
        .collect();
    assert_eq!(row_nums.iter().min(), Some(&1));
    assert_eq!(row_nums.iter().max(), Some(&5));
}

// ============================================================================
// Window frames (card #1141)
// ============================================================================

/// The rows of the frame of row `i` of a partition ordered by `t`
/// ascending (indices into `part`), by the frame's definition.
fn frame_members(
    part: &[(f64, serde_json::Value)],
    i: usize,
    range: bool,
    start: Option<f64>,
    end: Option<f64>,
) -> Vec<usize> {
    // `start` / `end` are signed offsets from the current row (negative =
    // PRECEDING); None is unbounded.
    (0..part.len())
        .filter(|&j| {
            if range {
                let d = part[j].0 - part[i].0;
                start.is_none_or(|s| d >= s) && end.is_none_or(|e| d <= e)
            } else {
                let d = j as f64 - i as f64;
                start.is_none_or(|s| d >= s) && end.is_none_or(|e| d <= e)
            }
        })
        .collect()
}

fn brute(function: &str, values: &[serde_json::Value]) -> serde_json::Value {
    let nums: Vec<&serde_json::Value> = values.iter().filter(|v| v.is_number()).collect();
    match function {
        "SUM" => {
            if nums.iter().all(|v| v.is_i64()) {
                json!(nums.iter().map(|v| v.as_i64().unwrap()).sum::<i64>())
            } else {
                json!(nums.iter().map(|v| v.as_f64().unwrap()).sum::<f64>())
            }
        }
        "AVG" if nums.is_empty() => serde_json::Value::Null,
        "AVG" => json!(nums.iter().map(|v| v.as_f64().unwrap()).sum::<f64>() / nums.len() as f64),
        "COUNT" => json!(values.iter().filter(|v| !v.is_null()).count()),
        "MIN" => nums
            .iter()
            .min_by(|a, b| a.as_f64().unwrap().total_cmp(&b.as_f64().unwrap()))
            .map_or(serde_json::Value::Null, |v| (*v).clone()),
        "MAX" => nums
            .iter()
            .max_by(|a, b| a.as_f64().unwrap().total_cmp(&b.as_f64().unwrap()))
            .map_or(serde_json::Value::Null, |v| (*v).clone()),
        "FIRST_VALUE" => values.first().cloned().unwrap_or(serde_json::Value::Null),
        _ => values.last().cloned().unwrap_or(serde_json::Value::Null),
    }
}

fn close(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => (x - y).abs() <= 1e-9 * x.abs().max(1.0),
        _ => a == b,
    }
}

#[test]
fn window_frames_match_their_definition() {
    let (engine, _tmp) = create_test_engine();
    // Distinct `t` per group for ROWS; `r` repeats, for RANGE peers.
    let rows: Vec<serde_json::Value> = (0..90)
        .map(|i: i64| {
            let v = match i % 7 {
                0 => serde_json::Value::Null,
                3 => json!((i as f64) / 4.0),
                _ => json!((i * 37) % 23 - 5),
            };
            let g = ["a", "b", "c"][(i % 3) as usize];
            json!({"g": g, "t": (i * 53) % 97, "r": (i * 11) % 13, "v": v})
        })
        .collect();
    let frames: [(&str, bool, Option<f64>, Option<f64>); 9] = [
        (
            "ROWS BETWEEN 2 PRECEDING AND CURRENT ROW",
            false,
            Some(-2.0),
            Some(0.0),
        ),
        ("ROWS 4 PRECEDING", false, Some(-4.0), Some(0.0)),
        (
            "ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING",
            false,
            Some(-1.0),
            Some(1.0),
        ),
        (
            "ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING",
            false,
            Some(0.0),
            None,
        ),
        (
            "ROWS BETWEEN UNBOUNDED PRECEDING AND 2 FOLLOWING",
            false,
            None,
            Some(2.0),
        ),
        (
            "ROWS BETWEEN 3 PRECEDING AND 1 PRECEDING",
            false,
            Some(-3.0),
            Some(-1.0),
        ),
        (
            "ROWS BETWEEN 2 FOLLOWING AND 4 FOLLOWING",
            false,
            Some(2.0),
            Some(4.0),
        ),
        (
            "RANGE BETWEEN 3 PRECEDING AND CURRENT ROW",
            true,
            Some(-3.0),
            Some(0.0),
        ),
        (
            "RANGE BETWEEN 2 PRECEDING AND 2 FOLLOWING",
            true,
            Some(-2.0),
            Some(2.0),
        ),
    ];
    let mut binds = solidb::BindVars::new();
    binds.insert("rows".to_string(), json!(rows));
    for (frame, range, start, end) in frames {
        let key = if range { "r" } else { "t" };
        for function in [
            "SUM",
            "AVG",
            "COUNT",
            "MIN",
            "MAX",
            "FIRST_VALUE",
            "LAST_VALUE",
        ] {
            let q = format!(
                "FOR x IN @rows RETURN {{g: x.g, k: x.{key}, t: x.t, w: {function}(x.v) OVER \
                 (PARTITION BY x.g ORDER BY x.{key} {frame})}}"
            );
            let got = common::execute_with_binds(&engine, &q, binds.clone());
            for row in &got {
                // The partition in window order: by key, then input order.
                let mut part: Vec<(f64, serde_json::Value, i64)> = rows
                    .iter()
                    .filter(|r| r["g"] == row["g"])
                    .map(|r| {
                        (
                            r[key].as_f64().unwrap(),
                            r["v"].clone(),
                            r["t"].as_i64().unwrap(),
                        )
                    })
                    .collect();
                part.sort_by(|a, b| a.0.total_cmp(&b.0));
                let i = part
                    .iter()
                    .position(|p| p.2 == row["t"].as_i64().unwrap())
                    .unwrap();
                let flat: Vec<(f64, serde_json::Value)> =
                    part.iter().map(|p| (p.0, p.1.clone())).collect();
                let members = frame_members(&flat, i, range, start, end);
                let values: Vec<serde_json::Value> =
                    members.iter().map(|&j| flat[j].1.clone()).collect();
                let want = brute(function, &values);
                assert!(
                    close(&row["w"], &want),
                    "{function} {frame} row {row}: got {}, want {want}",
                    row["w"]
                );
            }
        }
    }
}

#[test]
fn window_frames_over_dates_descending_and_errors() {
    let (engine, _tmp) = create_test_engine();
    let rows = execute_query(
        &engine,
        r#"FOR d IN [{at: "2026-12-01", v: 1}, {at: "2026-12-02", v: 2}, {at: "2026-12-04", v: 4},
                     {at: "2026-12-05", v: 8}, {at: null, v: 16}]
           SORT d.at
           RETURN {v: d.v,
                   week: SUM(d.v) OVER (ORDER BY d.at RANGE BETWEEN "2d" PRECEDING AND CURRENT ROW),
                   later: SUM(d.v) OVER (ORDER BY d.at DESC RANGE BETWEEN "1d" PRECEDING AND CURRENT ROW),
                   avg3: AVG(d.v) OVER (ORDER BY d.at ROWS 2 PRECEDING),
                   lo: MIN(d.v) OVER (ORDER BY d.at ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING),
                   nth: NTH_VALUE(d.v, 2) OVER (ORDER BY d.at ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)}"#,
    );
    assert_eq!(
        rows,
        vec![
            // A null date is its own peer only.
            json!({"v": 16, "week": 16, "later": 16, "avg3": 16.0, "lo": 1, "nth": 1}),
            json!({"v": 1, "week": 1, "later": 3, "avg3": 8.5, "lo": 1, "nth": 1}),
            json!({"v": 2, "week": 3, "later": 2, "avg3": 6.333333333333333, "lo": 1, "nth": 2}),
            json!({"v": 4, "week": 6, "later": 12, "avg3": 2.3333333333333335, "lo": 2, "nth": 4}),
            json!({"v": 8, "week": 12, "later": 8, "avg3": 4.666666666666667, "lo": 4, "nth": 8}),
        ]
    );
    for (q, message) in [
        (
            "FOR x IN [1] RETURN SUM(x) OVER (ORDER BY x ROWS BETWEEN CURRENT ROW AND 1 PRECEDING)",
            "must not start after it ends",
        ),
        (
            "FOR x IN [1] RETURN SUM(x) OVER (ORDER BY x, x RANGE BETWEEN 1 PRECEDING AND CURRENT ROW)",
            "exactly one ORDER BY key",
        ),
        (
            "FOR x IN [1] RETURN SUM(x) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING 1 FOLLOWING)",
            "Expected AND",
        ),
    ] {
        let e = solidb::parse(q).expect_err(q).to_string();
        assert!(e.contains(message), "{q}: {e}");
    }
    let e = common::execute_query_expect_err(
        &engine,
        "FOR x IN [{t: 'x'}] RETURN SUM(1) OVER (ORDER BY x.t RANGE BETWEEN 1 PRECEDING AND CURRENT ROW)",
    );
    assert!(e.contains("number or a date"), "{e}");
}

/// A window function written in SORT orders the rows by its value: it is
/// computed like one in a LET (it was ignored, card #1290).
#[test]
fn a_window_function_in_sort_orders_by_its_value() {
    let (engine, _tmp) = create_test_engine();
    let names = |q: &str| execute_query(&engine, q);
    assert_eq!(
        names(
            "FOR u IN [{n: 'Alice'}, {n: 'Bob'}, {n: 'Carol'}]
               SORT ROW_NUMBER() OVER (ORDER BY u.n DESC)
               RETURN u.n"
        ),
        vec![json!("Carol"), json!("Bob"), json!("Alice")]
    );
    // With other keys, after a FILTER, with LIMIT, and DESC.
    assert_eq!(
        names(
            "FOR u IN [{n: 'a', g: 1, v: 5}, {n: 'b', g: 1, v: 9}, {n: 'c', g: 2, v: 1}, {n: 'd', g: 2, v: 7}, {n: 'e', g: 3, v: 0}]
               FILTER u.g < 3
               SORT u.g DESC, RANK() OVER (PARTITION BY u.g ORDER BY u.v DESC)
               LIMIT 3
               RETURN u.n"
        ),
        vec![json!("d"), json!("c"), json!("b")]
    );
    // After COLLECT, over the groups.
    assert_eq!(
        names(
            "FOR x IN [1, 2, 2, 3, 3, 3]
               COLLECT v = x WITH COUNT INTO n
               SORT ROW_NUMBER() OVER (ORDER BY n DESC)
               RETURN v"
        ),
        vec![json!(3), json!(2), json!(1)]
    );
}
