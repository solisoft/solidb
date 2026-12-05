//! An offline-sync session's `filter_query`: the simple comparisons a pull
//! applies to each document change (deletes always pass), and the limits a
//! session's registration enforces.

use serde_json::{json, Value};

use crate::cov_harness::{post, App, Opts};

async fn pulled_keys(app: &App, filter: Option<&str>) -> Vec<String> {
    let mut reg = json!({"device_id": "dev-1", "api_key": "k", "subscriptions": ["items"]});
    if let Some(f) = filter {
        reg["filter_query"] = json!(f);
    }
    let (s, v) = app.json("POST", "/_api/sync/session", reg).await;
    assert_eq!(s, 200, "{v}");
    let sid = v["session_id"].as_str().unwrap().to_string();
    let (s, v) = app
        .json(
            "POST",
            "/_api/sync/pull",
            json!({"session_id": sid, "limit": 1000}),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    v["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let op = c["operation"].as_str().unwrap_or("?").to_lowercase();
            format!("{}:{}", op, c["document_key"].as_str().unwrap())
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_keeps_the_changes_its_filter_matches() {
    let app = App::with(Opts {
        sync_log: true,
        ..Default::default()
    });
    // Sessions read the log only once one is registered.
    let _ = pulled_keys(&app, None).await;
    app.db("d", &["items"]).await;
    app.insert(
        "d",
        "items",
        &[
            json!({"_key": "a", "n": 1, "s": "x", "b": true, "z": null, "f": 1.5, "nested": {"v": 2}}),
            json!({"_key": "b", "n": 2, "s": "y", "b": false, "f": 2.5, "nested": {"v": 3}}),
            json!({"_key": "c", "s": "z"}),
        ],
    )
    .await;
    let (s, _) = app
        .call("DELETE", "/_api/database/d/document/items/c", Value::Null)
        .await;
    assert_eq!(s, 204);

    let all = vec!["insert:a", "insert:b", "insert:c", "delete:c"];
    let rows: Vec<(Option<&str>, Vec<&str>)> = vec![
        (None, all.clone()),
        (Some(""), all.clone()),
        (Some("no operator here"), all.clone()),
        (Some("doc.n > 1"), vec!["insert:b", "delete:c"]),
        // A missing field compares as 0.
        (Some("n < 2"), vec!["insert:a", "insert:c", "delete:c"]),
        (Some("doc.n >= 2"), vec!["insert:b", "delete:c"]),
        (Some("doc.n <= 1"), vec!["insert:a", "insert:c", "delete:c"]),
        (Some("doc.s == 'y'"), vec!["insert:b", "delete:c"]),
        (
            Some("doc.s != \"y\""),
            vec!["insert:a", "insert:c", "delete:c"],
        ),
        (Some("doc.s == x"), vec!["insert:a", "delete:c"]),
        (Some("doc.b == true"), vec!["insert:a", "delete:c"]),
        (Some("doc.b == false"), vec!["insert:b", "delete:c"]),
        (
            Some("doc.z == null"),
            vec!["insert:a", "insert:b", "insert:c", "delete:c"],
        ),
        (Some("doc.f == 2.5"), vec!["insert:b", "delete:c"]),
        (Some("doc.nested.v == 3"), vec!["insert:b", "delete:c"]),
        (
            Some("doc.nested.v > 1.75"),
            vec!["insert:a", "insert:b", "delete:c"],
        ),
    ];
    let mut wrong = Vec::new();
    for (filter, want) in rows {
        let got = pulled_keys(&app, filter).await;
        if got != want {
            wrong.push(format!("{filter:?}\n    want {want:?}\n    got  {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_is_refused_what_it_may_not_hold() {
    let app = App::with(Opts {
        sync_log: true,
        ..Default::default()
    });
    let many: Vec<String> = (0..200).map(|i| format!("c{i}")).collect();
    app.assert_rows(vec![
        post(
            "/_api/sync/session",
            json!({"api_key": "k"}),
            400,
            "device_id is required",
        ),
        post(
            "/_api/sync/session",
            json!({"device_id": "d1"}),
            400,
            "api_key is required",
        ),
        post(
            "/_api/sync/session",
            json!({"device_id": "d1", "api_key": "k", "subscriptions": many}),
            400,
            "subscriptions per session",
        ),
        post(
            "/_api/sync/session",
            json!({"device_id": "d1", "api_key": "k", "subscriptions": ["x".repeat(10_000)]}),
            400,
            "subscription names are limited",
        ),
        post(
            "/_api/sync/session",
            json!({"device_id": "d1", "api_key": "k", "subscriptions": ["_admins"]}),
            403,
            "",
        ),
        post(
            "/_api/sync/session",
            json!({"device_id": "d1", "api_key": "k", "filter_query": "x".repeat(100_000)}),
            400,
            "filter_query is limited",
        ),
        post("/_api/sync/pull", json!({}), 400, "session_id is required"),
        post(
            "/_api/sync/pull",
            json!({"session_id": "nope"}),
            400,
            "Session 'nope' not found",
        ),
    ])
    .await;
}
