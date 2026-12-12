//! `/sql` and `/sql/translate`, and the trigger management routes: each
//! form they take answers what it should, each one they refuse says why.

use serde_json::{json, Value};

use crate::cov_harness::{delete, get, post, put, App};

const D: &str = "/_api/database/d";

#[tokio::test(flavor = "multi_thread")]
async fn sql_is_translated_then_run_as_the_caller() {
    let app = App::new();
    app.db("d", &["users"]).await;
    app.insert(
        "d",
        "users",
        &[
            json!({"_key": "a", "name": "Ann", "age": 30}),
            json!({"_key": "b", "name": "Bob", "age": 15}),
        ],
    )
    .await;
    let viewer = app.user("sql_viewer", &["viewer"]);
    let sql = format!("{D}/sql");
    app.assert_rows(vec![
        post(
            &sql,
            json!({"query": "SELECT name FROM users WHERE age > 18"}),
            200,
            r#""Ann""#,
        )
        .without("Bob"),
        post(
            &sql,
            json!({"query": "SELECT * FROM users WHERE age > 10", "bind_vars": {"unused": 1}}),
            200,
            r#""sdbql""#,
        ),
        // Parameters: named, numbered, or `?` in order.
        post(
            &sql,
            json!({"query": "SELECT name FROM users WHERE age > @min", "bind_vars": {"min": 18}}),
            200,
            r#""result":[{"name":"Ann"}]"#,
        ),
        post(
            &sql,
            json!({"query": "SELECT name FROM users WHERE age > ? AND name <> ?", "bind_vars": [10, "Ann"]}),
            200,
            r#""result":[{"name":"Bob"}]"#,
        ),
        post(
            &sql,
            json!({"query": "SELECT name FROM users WHERE age < $1", "bind_vars": {"1": 18}}),
            200,
            r#""result":[{"name":"Bob"}]"#,
        ),
        post(
            &sql,
            json!({"query": "SELECT name FROM users", "bind_vars": 3}),
            400,
            "bind_vars must be an object or an array",
        ),
        post(
            &sql,
            json!({"query": "SELECT * FROM users LIMIT 1", "dry_run": true}),
            200,
            r#""result":null"#,
        ),
        post(
            &sql,
            json!({"query": "SELEKT nothing"}),
            400,
            "SQL parse error",
        ),
        post(
            &sql,
            json!({"query": "INSERT INTO users (name, age) VALUES ('Cid', 40)"}),
            200,
            r#""sdbql""#,
        ),
        post(
            &sql,
            json!({"query": "UPDATE users SET age = 16 WHERE name = 'Bob'"}),
            200,
            "",
        ),
        post(
            &sql,
            json!({"query": "DELETE FROM users WHERE age < 18"}),
            200,
            "",
        ),
        post(
            &sql,
            json!({"query": "SELECT name FROM users ORDER BY name"}),
            200,
            r#"[{"name":"Ann"},{"name":"Cid"}]"#,
        ),
        // A viewer reads, and is refused a write.
        post(&sql, json!({"query": "SELECT name FROM users"}), 200, "Ann").by_user(&viewer),
        post(
            &sql,
            json!({"query": "DELETE FROM users WHERE age > 0"}),
            403,
            r#""error""#,
        )
        .by_user(&viewer),
        // A collection that is not there fails in the run.
        post(
            &sql,
            json!({"query": "SELECT * FROM ghosts"}),
            500,
            "Query execution error",
        ),
        post(
            "/_api/sql/translate",
            json!({"query": "SELECT * FROM users WHERE age > 18"}),
            200,
            "FILTER",
        ),
        post(
            "/_api/sql/translate",
            json!({"query": "DROP EVERYTHING"}),
            400,
            "SQL parse error",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn triggers_are_created_changed_toggled_and_dropped() {
    let app = App::new();
    app.db("d", &["orders", "other"]).await;
    app.call(
        "POST",
        &format!("{D}/columnar"),
        json!({"name": "metrics", "columns": [{"name": "v", "type": "int64"}]}),
    )
    .await;
    let trig = format!("{D}/triggers");
    let base = |extra: Value| {
        let mut b = json!({"name": "t", "collection": "orders", "events": ["insert"], "script_path": "hooks/on_order"});
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        b
    };
    app.assert_rows(vec![
        get(&trig, 200, r#""total":0"#),
        post(&trig, base(json!({"max_retries":-1})), 400, "max_retries"),
        post(
            &trig,
            base(json!({"collection": "nope"})),
            400,
            "Collection 'nope' does not exist",
        ),
        post(
            &trig,
            base(json!({"collection": "metrics"})),
            400,
            "is a columnar collection",
        ),
        post(
            &trig,
            base(json!({"events": ["explode"]})),
            400,
            "Invalid event type: 'explode'",
        ),
        post(
            &trig,
            base(json!({"events": []})),
            400,
            "At least one event type is required",
        ),
        post(
            &trig,
            base(json!({"script_path": ""})),
            400,
            "either script_path or webhook_url",
        ),
        post(
            &trig,
            base(json!({"script_path": "bad path!"})),
            400,
            "invalid characters",
        ),
        post(
            &trig,
            base(json!({"webhook_url": "https://93.184.216.34/hook"})),
            400,
            "both script_path and webhook_url",
        ),
        post(&trig, base(json!({"filter": "doc.total >"})), 400, ""),
    ])
    .await;

    let (s, created) = app
        .json(
            "POST",
            &trig,
            base(json!({"events": ["INSERT", "update", "delete"], "queue": "q1", "priority": 3, "max_retries": 2, "filter": "doc.total > 10"})),
        )
        .await;
    assert_eq!(s, 200, "{created}");
    let id = created["_key"].as_str().unwrap().to_string();
    app.assert_rows(vec![
        put(
            &format!("{trig}/{id}"),
            json!({"max_retries":-1}),
            400,
            "max_retries",
        ),
        get(&format!("{trig}/{id}"), 200, r#""max_retries":2"#),
    ])
    .await;
    assert_eq!(created["queue"], json!("q1"));
    assert_eq!(created["priority"], json!(3));
    let (s, hook) = app
        .json(
            "POST",
            &trig,
            json!({"name": "hook", "collection": "orders", "events": ["delete"], "webhook_url": "https://93.184.216.34/hook", "webhook_secret": "s3cret", "webhook_headers": {"X-A": "1"}, "enabled": false}),
        )
        .await;
    assert_eq!(s, 200, "{hook}");
    let hook_id = hook["_key"].as_str().unwrap().to_string();
    let one = format!("{trig}/{id}");

    app.assert_rows(vec![
        get(&trig, 200, r#""total":2"#),
        get(&one, 200, r#""name":"t""#),
        get(&format!("{trig}/missing"), 404, ""),
        get(&format!("{D}/collections/orders/triggers"), 200, r#""total":2"#),
        get(&format!("{D}/collections/other/triggers"), 200, r#""total":0"#),
        // Updates: each field, and the refusals.
        put(&one, json!({"name": "renamed", "queue": "q2", "priority": 9, "max_retries": 1, "enabled": false}), 200, r#""name":"renamed""#),
        put(&one, json!({"collection": "other"}), 200, r#""collection":"other""#),
        put(&one, json!({"collection": "nope"}), 400, "Collection 'nope' does not exist"),
        put(&one, json!({"events": ["update"]}), 200, r#""events":["update"]"#),
        put(&one, json!({"events": ["boom"]}), 400, "Invalid event type"),
        put(&one, json!({"webhook_url": "https://93.184.216.34/other", "webhook_secret": "k", "webhook_headers": {"X-B": "2"}}), 200, r#""webhook_url":"https://93.184.216.34/other""#),
        put(&one, json!({"script_path": "hooks/again"}), 200, r#""script_path":"hooks/again""#).without("93.184.216.34"),
        put(&one, json!({"script_path": "no spaces allowed"}), 400, "invalid characters"),
        put(&one, json!({"filter": "doc.total < 5"}), 200, "doc.total < 5"),
        put(&one, json!({"filter": "doc.total <"}), 400, ""),
        put(&one, json!({"filter": ""}), 200, ""),
        put(&format!("{trig}/missing"), json!({"name": "x"}), 404, ""),
        // Toggle flips `enabled` each time.
        post(&format!("{one}/toggle"), Value::Null, 200, r#""enabled":true"#),
        post(&format!("{one}/toggle"), Value::Null, 200, r#""enabled":false"#),
        post(&format!("{trig}/missing/toggle"), Value::Null, 404, ""),
        delete(&one, 200, ""),
        delete(&one, 404, ""),
        get(&trig, 200, r#""total":1"#),
        get(&format!("{trig}/{hook_id}"), 200, r#""enabled":false"#),
        get("/_api/database/nope/triggers", 404, ""),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sql_and_documents_share_staged_writes_and_rollback() {
    let app = App::new();
    app.db("d", &["orders"]).await;
    let (status, body) = app
        .call(
            "POST",
            &format!("{D}/transaction/begin"),
            json!({"isolationLevel":"serializable"}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let tx: Value = serde_json::from_str(&body).unwrap();
    let id = tx["id"].as_str().unwrap();
    let header = "X-Transaction-ID";
    let doc = format!("{D}/document/orders/pending");
    let page = || {
        post(
            &format!("{D}/cursor"),
            json!({"query":"FOR i IN 1..1201 RETURN i","batchSize":2}),
            200,
            "",
        )
    };
    for (row, cached) in [
        (page(), false),
        (page(), true),
        (page().h(header, id), false),
    ] {
        let (code, text) = app.send(row).await;
        assert_eq!(code, 200, "{text}");
        let result: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(result["result"], json!([1, 2]));
        assert_eq!(result["cached"], cached);
        assert_eq!(result["has_more"], true);
        assert!(result["id"].is_string());
    }
    app.assert_rows(vec![
        post(
            &format!("{D}/sql"),
            json!({"query":"INSERT INTO orders (_key,n) VALUES ('pending',12) RETURNING n"}),
            200,
            "12",
        )
        .h(header, id),
        get(&doc, 200, "12").h(header, id),
        get(&doc, 404, ""),
        post(
            &format!("{D}/transaction/{id}/rollback"),
            json!({}),
            200,
            "aborted",
        ),
        get(&doc, 404, ""),
        post(
            &format!("{D}/document/orders"),
            json!({"_key":"pending"}),
            400,
            "Invalid transaction ID",
        )
        .h(header, "tx:oops"),
        post(
            &format!("{D}/document/absent"),
            json!({}),
            400,
            "Invalid transaction ID",
        )
        .h(header, "tx:oops"),
        get(&format!("{D}/collection/absent/count"), 404, ""),
        get(&doc, 404, ""),
    ])
    .await;
}
