//! Smaller routes: environment variables, a database dropped on a node
//! with a sync log, column blocks of a time series, foreign keys refused
//! for their shape, and graph community builds.

use serde_json::{json, Value};

use crate::cov_harness::{delete, get, post, put, App, Opts};

#[tokio::test(flavor = "multi_thread")]
async fn environment_variables_are_set_listed_and_deleted() {
    let app = App::new();
    app.db("d", &[]).await;
    let env = "/_api/database/d/env";
    app.assert_rows(vec![
        delete(
            &format!("{env}/NOPE"),
            404,
            "Environment variable NOPE not found",
        ),
        put(
            &format!("{env}/API_TOKEN"),
            json!({"value": "abc"}),
            200,
            "",
        ),
        get(env, 200, "API_TOKEN"),
        delete(&format!("{env}/API_TOKEN"), 200, r#""status":"deleted""#),
        delete(&format!("{env}/API_TOKEN"), 404, "not found"),
        get(env, 200, "").without("API_TOKEN"),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_a_database_is_logged_for_the_peers() {
    let app = App::with(Opts {
        sync_log: true,
        ..Default::default()
    });
    app.db("gone", &[]).await;
    app.assert_rows(vec![
        delete("/_api/database/gone", 204, ""),
        get("/_api/databases", 200, "").without(r#""gone""#),
    ])
    .await;
    assert!(app
        .sync_log
        .as_ref()
        .unwrap()
        .get_entries_after(0, 10_000)
        .iter()
        .any(|e| e.database == "gone" && format!("{:?}", e.operation) == "DeleteDatabase"));
}

#[tokio::test(flavor = "multi_thread")]
async fn column_blocks_are_declared_sealed_and_dropped() {
    let app = App::new();
    app.db("d", &[]).await;
    app.call(
        "POST",
        "/_api/database/d/collection",
        json!({"name": "ts", "type": "timeseries"}),
    )
    .await;
    let docs: Vec<Value> = (0..5)
        .map(|i| json!({"t": 1_700_000_000_000i64 + i * 1000, "host": "a", "v": i}))
        .collect();
    app.insert("d", "ts", &docs).await;
    let blocks = "/_api/database/d/collection/ts/blocks";
    app.assert_rows(vec![
        post(&format!("{blocks}/seal"), Value::Null, 400, ""),
        put(blocks, json!({"time": "t", "fields": ["t"]}), 400, ""),
        put(
            blocks,
            json!({"time": "t", "fields": ["host", "v"]}),
            200,
            "",
        ),
        get(blocks, 200, ""),
        post(&format!("{blocks}/seal"), Value::Null, 200, r#""sealed""#),
        delete(blocks, 204, ""),
        put(
            "/_api/database/d/collection/nope/blocks",
            json!({"time": "t", "fields": []}),
            404,
            "",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_foreign_key_of_the_wrong_shape_is_refused() {
    let app = App::new();
    app.db("d", &["child", "parent"]).await;
    let fk = "/_api/database/d/collection/child/foreign-keys";
    app.assert_rows(vec![
        post(
            fk,
            json!({"field": "p", "references": 5}),
            400,
            "Invalid foreign key",
        ),
        post(
            fk,
            json!({"field": "p", "references": "parent", "on_delete": "explode"}),
            400,
            "",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_community_build_runs_once_per_edge_collection() {
    let app = App::new();
    app.db("d", &["people"]).await;
    app.call(
        "POST",
        "/_api/database/d/collection",
        json!({"name": "knows", "type": "edge"}),
    )
    .await;
    let people: Vec<Value> = (0..6).map(|i| json!({"_key": format!("p{i}")})).collect();
    app.insert("d", "people", &people).await;
    let edges: Vec<Value> = [(0, 1), (1, 2), (2, 0), (3, 4), (4, 5), (5, 3)]
        .iter()
        .map(|(a, b)| json!({"_from": format!("people/p{a}"), "_to": format!("people/p{b}")}))
        .collect();
    app.insert("d", "knows", &edges).await;
    let (s, v) = app
        .json(
            "POST",
            "/_api/database/d/graph/community/build",
            json!({"edge_collection": "knows"}),
        )
        .await;
    assert!(s == 200 || s == 202, "{s} {v}");
    let rid = v["request_id"].as_str().unwrap().to_string();
    let run = v["run_id"].as_str().unwrap().to_string();
    let mut status = String::new();
    for _ in 0..100 {
        let (_, v) = app
            .json(
                "GET",
                &format!("/_api/database/d/graph/community/build/{rid}"),
                Value::Null,
            )
            .await;
        status = v["status"].as_str().unwrap_or("").to_string();
        if status != "pending" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(status, "done");

    // A build still pending on an edge collection holds off a second one.
    let db = app.engine.get_database("d").unwrap();
    let requests = db.get_collection("_graph_build_requests").unwrap();
    requests
        .insert(json!({"_key": "held", "status": "pending", "edge_collection": "knows", "started_at": chrono::Utc::now().to_rfc3339()}))
        .unwrap();
    app.assert_rows(vec![post(
        "/_api/database/d/graph/community/build",
        json!({"edge_collection": "knows"}),
        409,
        "already running (request_id held)",
    )])
    .await;
    app.assert_rows(vec![
        get("/_api/database/d/graph/communities", 200, r#""total":2"#),
        get(&format!("/_api/database/d/graph/communities?run_id={run}&edge_collection=knows&limit=1&offset=1"), 200, r#""total":2"#),
        get("/_api/database/d/graph/communities?run_id=other", 200, r#""total":0"#),
        post("/_api/database/d/graph/community/build", json!({"edge_collection": "nope"}), 404, ""),
        get("/_api/database/d/graph/community/build/unknown", 404, ""),
    ])
    .await;
}

/// Responses are compressed above a size floor, except media that is
/// already compressed.
#[tokio::test(flavor = "multi_thread")]
async fn large_responses_are_compressed_but_not_video() {
    let app = App::new();
    app.db("d", &[]).await;
    let big = vec![b'a'; 64 * 1024];
    let mut keys = Vec::new();
    for (name, ctype) in [("v.mp4", "video/mp4"), ("t.txt", "text/plain")] {
        let (s, b) = app
            .send(crate::cov_harness::upload(
                "/_api/blob/d/media",
                crate::cov_harness::multipart(&[("file", Some(name), Some(ctype), &big)]),
                0,
                "",
            ))
            .await;
        assert_eq!(s, 200, "{b}");
        keys.push(
            serde_json::from_str::<Value>(&b).unwrap()["_key"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    let encoding =
        |key: &str| get(&format!("/_api/blob/d/media/{key}"), 0, "").h("Accept-Encoding", "gzip");
    let (s, h, _) = app.send_full(encoding(&keys[0])).await;
    assert_eq!(s, 200);
    assert!(h.get("content-encoding").is_none(), "{h:?}");
    let (s, h, _) = app.send_full(encoding(&keys[1])).await;
    assert_eq!(s, 200);
    assert_eq!(h.get("content-encoding").unwrap(), "gzip");
}
