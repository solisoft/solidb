use crate::support::Server;
use serde_json::json;
use tempfile::TempDir;
#[test]
fn sharded_writes_track_live_schema_and_rules() {
    let dir = TempDir::new().unwrap();
    let s = Server::start(dir.path(), false);
    let base = "/_api/database/_system";
    s.call(
        "POST",
        &format!("{base}/collection"),
        Some(json!({"name":"sales","numShards":2})),
    );
    let url = format!("{base}/document/sales");
    let schema = format!("{base}/collection/sales/schema");
    let rules = format!("{base}/collection/sales/rules");
    s.call("POST", &url, Some(json!({"_key":"before"})));
    s.call(
        "POST",
        &schema,
        Some(json!({"schema":{"type":"object","required":["email"]},"validationMode":"strict"})),
    );
    let (status, body) = s.send(
        "POST",
        &format!("{base}/cursor"),
        Some(json!({"query":"FOR i IN 1..3 INSERT {n:i} INTO sales"})),
    );
    assert!(status >= 400, "{status} {body:?}");
    for i in 0..8 {
        assert_eq!(
            s.send("POST", &url, Some(json!({"_key":i.to_string()}))).0,
            400
        );
    }
    s.call("POST", &url, Some(json!({"_key":"valid","email":"a"})));
    assert_eq!(
        s.send("PUT", &format!("{url}/before"), Some(json!({"n":1})))
            .0,
        400
    );
    s.call("DELETE", &schema, None);
    s.call("POST", &url, Some(json!({"_key":"after"})));
    s.call(
        "PUT",
        &rules,
        Some(json!({"rules":[{"field":"n","type":"string"}]})),
    );
    assert_eq!(s.send("POST", &url, Some(json!({"n":5}))).0, 400);
    s.call("DELETE", &rules, None);
    s.call("POST", &url, Some(json!({"n":5})));
}
