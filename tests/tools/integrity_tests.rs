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

#[test]
fn vector_top_k_includes_every_shard() {
    let dir = TempDir::new().unwrap();
    let s = Server::start(dir.path(), false);
    let base = "/_api/database/_system";
    s.call(
        "POST",
        &format!("{base}/collection"),
        Some(json!({"name":"pets","numShards":2})),
    );
    s.call(
        "POST",
        &format!("{base}/vector/pets"),
        Some(json!({"name":"vec","field":"emb","dimension":2,"metric":"euclidean"})),
    );
    for i in 0..8 {
        s.call(
            "POST",
            &format!("{base}/document/pets"),
            Some(json!({"_key":i.to_string(),"emb":[i,1],"even":i%2==0})),
        );
    }
    let result = s.call(
        "POST",
        &format!("{base}/vector/pets/vec/search"),
        Some(json!({"vector":[0,1],"limit":3})),
    );
    let keys: Vec<_> = result["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["document"]["_key"].clone())
        .collect();
    assert_eq!(keys, vec![json!("0"), json!("1"), json!("2")]);
    let keys = s.query(
        "_system",
        r#"FOR r IN VECTOR_SEARCH("pets","vec",[0,1],3,{filter:{even:true}}) RETURN r.doc._key"#,
    );
    assert_eq!(keys, vec![json!("0"), json!("2"), json!("4")]);
}
