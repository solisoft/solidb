use crate::support::Server;
use serde_json::json;
use tempfile::TempDir;

#[test]
fn unique_and_partitioning_are_checked_in_both_orders() {
    let dir = TempDir::new().unwrap();
    let s = Server::start(dir.path(), false);
    let base = "/_api/database/_system";
    for (name, n) in [("plain", 1), ("split", 2)] {
        let mut create = json!({"name":name});
        if n > 1 {
            create["numShards"] = json!(n);
        }
        s.call("POST", &format!("{base}/collection"), Some(create));
        let (status, _) = s.send(
            "POST",
            &format!("{base}/index/{name}"),
            Some(json!({"name":"uniq","fields":["email"],"type":"persistent","unique":true})),
        );
        if n > 1 {
            assert_eq!(status, 501);
        } else {
            assert_eq!(status, 200);
            assert_eq!(
                s.send(
                    "PUT",
                    &format!("{base}/collection/{name}/properties"),
                    Some(json!({"numShards":2}))
                )
                .0,
                409
            );
        }
    }
}
