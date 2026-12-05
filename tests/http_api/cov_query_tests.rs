//! `/cursor`, `/explain` and the cursor routes beyond a plain read: the
//! slow-query log, `CREATE STREAM` on a node without stream processing,
//! explain with bind variables and through a shard coordinator, and cursor
//! deletion.

use serde_json::{json, Value};

use crate::cov_harness::{delete, get, post, put, App, Opts};

const D: &str = "/_api/database/d";

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_query_is_logged_in_the_slow_query_collection() {
    let app = App::new();
    app.db("d", &[]).await;
    // Nearly five million rows: well past the 100 ms threshold.
    let slow = "FOR i IN 1..2200 FOR j IN 1..2200 FILTER (i * j) % 7 == 3 COLLECT WITH COUNT INTO n RETURN n";
    let (s, v) = app
        .json("POST", &format!("{D}/cursor"), json!({ "query": slow }))
        .await;
    assert_eq!(s, 200, "{v}");
    assert!(v["executionTimeMs"].as_f64().unwrap() >= 100.0, "{v}");

    // Logged in the background, into a collection made on first use.
    let mut logged = Vec::new();
    for _ in 0..100 {
        let (s, v) = app
            .json(
                "POST",
                &format!("{D}/cursor"),
                json!({"query": "FOR q IN _slow_queries RETURN q"}),
            )
            .await;
        if s == 200 && !v["result"].as_array().unwrap().is_empty() {
            logged = v["result"].as_array().unwrap().clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0]["query"], json!(slow));
    assert_eq!(logged[0]["results_count"], json!(1));
    assert!(logged[0]["execution_time_ms"].as_f64().unwrap() >= 100.0);
    assert!(logged[0]["timestamp"].is_string());

    // A query that reads the log itself is never logged, however slow.
    let (s, _) = app
        .json(
            "POST",
            &format!("{D}/cursor"),
            json!({"query": "FOR q IN _slow_queries FOR i IN 1..2200 FOR j IN 1..2200 FILTER (i * j) % 7 == 3 COLLECT WITH COUNT INTO n RETURN n"}),
        )
        .await;
    assert_eq!(s, 200);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let rows = app
        .query(
            "d",
            "FOR q IN _slow_queries COLLECT WITH COUNT INTO n RETURN n",
        )
        .await;
    assert_eq!(rows, vec![json!(1)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn cursor_routes_and_explain_answer_as_documented() {
    let app = App::new();
    app.db("d", &["c"]).await;
    app.db("qcur", &[]).await;
    let docs: Vec<Value> = (0..5)
        .map(|i| json!({"_key": format!("k{i}"), "n": i}))
        .collect();
    app.insert("d", "c", &docs).await;

    // A cursor left open, then deleted.
    let (s, v) = app
        .json(
            "POST",
            &format!("{D}/cursor"),
            json!({"query": "FOR d IN c SORT d.n RETURN d.n", "batchSize": 2}),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["has_more"], json!(true), "{v}");
    let id = v["id"].as_str().unwrap().to_string();

    app.assert_rows(vec![
        put(&format!("/_api/cursor/{id}"), Value::Null, 200, "[2,3]"),
        delete(&format!("/_api/cursor/{id}"), 204, ""),
        delete(&format!("/_api/cursor/{id}"), 404, "Cursor not found"),
        put(&format!("/_api/cursor/{id}"), Value::Null, 404, "Cursor not found or expired"),
        // Explain with and without bind variables, and analyze.
        post(&format!("{D}/explain"), json!({"query": "FOR d IN c FILTER d.n == @n RETURN d", "bindVars": {"n": 2}}), 200, ""),
        post(&format!("{D}/explain"), json!({"query": "FOR d IN c FILTER d.n == @n RETURN d", "bindVars": {"n": 2}, "analyze": true}), 200, ""),
        post(&format!("{D}/explain"), json!({"query": "FOR d IN"}), 400, ""),
        // A stream needs stream processing on this node.
        post(&format!("{D}/cursor"), json!({"query": "CREATE STREAM s1 AS FOR d IN c RETURN d"}), 501, "Stream processing not enabled"),
        // Shapes the handler weighs before choosing where to run them: a
        // small scan with a LET, a CTE, a set operation, a subquery in the
        // RETURN, a heavy function.
        post(&format!("{D}/cursor"), json!({"query": "FOR d IN c LET y = d.n * 2 FILTER y > 4 SORT y RETURN y"}), 200, "[6,8]"),
        post(&format!("{D}/cursor"), json!({"query": "WITH big AS (FOR d IN c FILTER d.n >= 3 RETURN d.n) FOR x IN big SORT x RETURN x"}), 200, "[3,4]"),
        post(&format!("{D}/cursor"), json!({"query": "(FOR d IN c FILTER d.n == 0 RETURN d.n) UNION (FOR d IN c FILTER d.n == 1 RETURN d.n)"}), 200, ""),
        post(&format!("{D}/cursor"), json!({"query": "RETURN (FOR x IN [1] RETURN LENGTH((FOR d IN c RETURN 1)))"}), 200, "[[5]]"),
        post(&format!("{D}/cursor"), json!({"query": "LET n = (FOR d IN c RETURN 1) RETURN LENGTH(n)"}), 200, "[5]"),
        post(&format!("{D}/cursor"), json!({"query": "RETURN LEVENSHTEIN('kitten', 'sitting')"}), 200, "[3]"),
        // Running queries and stopping one.
        get("/_api/database/qcur/query/current", 200, r#""result":[]"#),
        delete(&format!("{D}/query/abc"), 400, "'abc' is not a query id"),
        delete(&format!("{D}/query/123456"), 404, "No query 123456 runs on database 'd'"),
        get("/_api/database/nope/query/current", 404, ""),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn explain_and_a_read_through_a_shard_coordinator() {
    let app = App::with(Opts {
        keyfile: true,
        coordinator: true,
        ..Default::default()
    });
    app.db("d", &[]).await;
    app.call(
        "POST",
        &format!("{D}/collection"),
        json!({"name": "s", "numShards": 2}),
    )
    .await;
    app.insert(
        "d",
        "s",
        &[json!({"_key": "a", "n": 1}), json!({"_key": "b", "n": 2})],
    )
    .await;
    app.assert_rows(vec![
        post(
            &format!("{D}/explain"),
            json!({"query": "FOR d IN s RETURN d"}),
            200,
            "",
        ),
        post(
            &format!("{D}/cursor"),
            json!({"query": "FOR d IN s SORT d.n RETURN d._key"}),
            200,
            r#"["a","b"]"#,
        ),
        // A scatter-gather sub-query from a peer reads this node only.
        post(
            &format!("{D}/explain"),
            json!({"query": "FOR d IN s RETURN d"}),
            200,
            "",
        )
        .h("X-Scatter-Gather", "true")
        .h("X-Cluster-Secret", crate::cov_harness::SECRET),
    ])
    .await;
}
