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

    let (status, _) = app
        .json(
            "POST",
            &format!("{D}/cursor"),
            json!({"query":"RETURN 1","batchSize":0}),
        )
        .await;
    assert_eq!(status, 400);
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

#[tokio::test(flavor = "multi_thread")]
async fn index_advisor_groups_slow_reads_and_checks_live_indexes() {
    let app = App::new();
    app.db("d", &["orders"]).await;
    let path = format!("{D}/query/advisor?include_history=true");
    let (status, empty) = app.json("GET", &path, Value::Null).await;
    assert_eq!(status, 200, "{empty}");
    assert_eq!(empty["result"], json!([]));
    let (status, body) = app
        .json(
            "POST",
            "/_api/database/d/collection",
            json!({"name":"_slow_queries"}),
        )
        .await;
    assert!(matches!(status, 200 | 201), "{body}");
    let entry = |query: &str, ms: usize| json!({"query":query,"execution_time_ms":ms,"timestamp":"2026-12-11T12:00:00Z"});
    app.insert("d","_slow_queries",&[
        entry("FOR d IN orders FILTER d.tenant == @t SORT d.facts.created DESC LIMIT 25 RETURN d", 220),
        entry("FOR x IN orders FILTER x.tenant == 3 SORT x.facts.created LIMIT 5 RETURN x", 180),
        entry("FOR x IN orders FILTER x.price >= 25 AND x.price < 80 RETURN x", 350),
        entry("FOR x IN orders FILTER x.a == 1 AND x.b == 2 RETURN x", 100),
        entry("FOR x IN orders FILTER x._key == @key RETURN x", 500),
        entry("FOR x IN orders FILTER x.a == 2 OR x.b == 1 RETURN x", 500),
        entry("FOR x IN orders FILTER x.c == 1 REMOVE x IN orders", 500),
        entry("FOR x IN orders FILTER x.c == 1 RETURN x", 50),
        entry("FOR x IN gone FILTER x.a == 1 RETURN x", 500),
        entry("malformed", 500),
        json!({"query":"FOR x IN orders FILTER x.c == 1 RETURN x","execution_time_ms":500,"cf_ops_during":1}),
    ]).await;
    let (status, v) = app.json("GET", &path, Value::Null).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["sample_size"], 11);
    let rows = &v["result"];
    assert_eq!(rows.as_array().unwrap().len(), 3, "{v}");
    assert_eq!(rows[0]["fields"], json!(["tenant", "facts.created"]));
    assert_eq!(rows[0]["total_ms"], 400.0);
    assert_eq!(rows[0]["executions"], 2);
    assert_eq!(rows[0]["reason"], "sort_limit");
    assert_eq!(rows[1]["reason"], "range");
    assert_eq!(rows[2]["reason"], "equality");
    for (name, fields) in [
        ("page", json!(["tenant", "facts.created"])),
        ("reverse", json!(["b", "a", "other"])),
    ] {
        let (s, v) = app
            .json(
                "POST",
                &format!("{D}/index/orders"),
                json!({"name":name,"fields":fields,"type":"persistent","sparse":false}),
            )
            .await;
        assert_eq!(s, 200, "{v}");
    }
    let (_, v) = app.json("GET", &path, Value::Null).await;
    assert_eq!(v["result"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(
        v["history"].as_array().unwrap().len(),
        v["sample_size"].as_u64().unwrap() as usize
    );
    assert_eq!(v["result"][0]["fields"], json!(["price"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn materialized_view_lifecycle_preserves_source_and_protects_other_collections() {
    let app = App::new();
    app.db("d", &["people"]).await;
    app.insert("d", "people", &[json!({"active":true})]).await;
    let source = "FOR p IN people FILTER p.active == true RETURN p";
    app.query(
        "d",
        &format!("CREATE MATERIALIZED VIEW active_people REFRESH \"5m\" AS {source}"),
    )
    .await;
    app.query(
        "d",
        "RETURN CREATE_VIEW('people_alias', {collection: 'people'})",
    )
    .await;
    let list = "FOR v IN _views FILTER v.type == 'materialized' RETURN v.query_text";
    assert_eq!(app.query("d", list).await, vec![json!(source)]);
    app.assert_rows(vec![
        delete(&format!("{D}/materialized-view/people"), 404, ""),
        delete(&format!("{D}/materialized-view/people_alias"), 404, ""),
        get(&format!("{D}/document/_views/people_alias"), 200, "search"),
        get(&format!("{D}/collection/people/stats"), 200, ""),
        post(&format!("{D}/document/active_people"),json!({"_key":"manual"}),409,""),
        post(&format!("{D}/cursor"),json!({"query":"CREATE MATERIALIZED VIEW bound AS FOR p IN people FILTER p.active == @v RETURN p","bindVars":{"v":true}}),400,"bind variables"),
        delete(&format!("{D}/collection/active_people"), 409, ""),
        get(&format!("{D}/collection/active_people/stats"), 200, ""),
        delete(&format!("{D}/materialized-view/active_people"), 204, ""),
        get(&format!("{D}/collection/active_people/stats"), 404, ""),
        delete(&format!("{D}/materialized-view/active_people"), 404, ""),
    ])
    .await;
    assert!(app.query("d", list).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn virtual_index_changes_only_the_hypothetical_plan() {
    let app = App::new();
    app.db("d", &["orders"]).await;
    app.insert("d", "orders", &[json!({"tenant":42})]).await;
    let query = "FOR d IN orders FILTER d.tenant == 42 RETURN d.tenant";
    let (status, plan) = app
        .json(
            "POST",
            &format!("{D}/explain"),
            json!({"query":query,"virtualIndex":{"collection":"orders","fields":["tenant"]}}),
        )
        .await;
    assert_eq!(status, 200, "{plan}");
    assert_eq!(plan["plan_only"], true, "{plan}");
    assert_eq!(plan["collections"][0]["access_type"], "full_scan", "{plan}");
    assert_eq!(
        plan["virtual_plan"]["collections"][0]["index_used"], "__virtual",
        "{plan}"
    );
    let orders = app
        .engine
        .get_database("d")
        .unwrap()
        .get_collection("orders")
        .unwrap();
    assert!(orders.get_all_indexes().is_empty());
    assert_eq!(app.query("d", query).await, vec![json!(42)]);
    let (status,_)=app.json("POST",&format!("{D}/explain"),json!({"query":"FOR o IN orders REMOVE o IN orders","virtualIndex":{"collection":"orders","fields":["tenant"]}})).await;
    assert_eq!(status, 400);
    assert_eq!(orders.count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn advised_index_budget_is_atomic_and_reads_retire_the_unused_warning() {
    let app = App::new();
    app.db("d", &["orders"]).await;
    let orders = app
        .engine
        .get_database("d")
        .unwrap()
        .get_collection("orders")
        .unwrap();
    orders.insert(json!({"tenant":1})).unwrap();
    assert!(orders
        .build_advised_index(vec!["tenant".into()], 1)
        .is_err());
    assert!(orders.get_all_indexes().is_empty());
    assert_eq!(orders.advised_bytes().unwrap(), 0);
    let (index, bytes) = orders
        .build_advised_index(vec!["tenant".into()], 65536)
        .unwrap();
    assert_eq!(orders.advised_bytes().unwrap(), bytes);
    for n in 2..16 {
        orders.insert(json!({"tenant":n})).unwrap();
    }
    let path = format!("{D}/query/advisor");
    let (_, report) = app.json("GET", &path, Value::Null).await;
    assert_eq!(report["unused_indexes"][0]["index"], index, "{report}");
    assert_eq!(
        app.query("d", "FOR d IN orders FILTER d.tenant == 1 RETURN d.tenant")
            .await,
        vec![json!(1)]
    );
    let (_, report) = app.json("GET", &path, Value::Null).await;
    assert_eq!(report["unused_indexes"], json!([]), "{report}");
}
