//! The HTTP routes of src/server whose work crosses nodes, on nodes of this
//! process (`mini_cluster`): a sharded collection's count, stats, sharding
//! report and export gathered from the node that holds each shard; truncate
//! and drop reaching it; a peer's batch forwarded to the shard's replicas; a
//! changefeed fed by a remote shard; a blob given to the peers; the cluster
//! status and metrics listing the members.

use crate::mini_cluster::{self, config, key_with_primary, physical, shard, TestNode, SECRET};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// Wait up to five seconds for `check` to hold.
async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The same admin on every node (a JWT is checked against the node's own
/// `_admins`).
fn admin(nodes: &[TestNode]) -> String {
    let mut token = String::new();
    for n in nodes {
        token = crate::common::seed_user_token(&n.storage, "remote_admin", &["admin"]);
    }
    token
}

async fn call(
    node: &TestNode,
    method: &str,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> (u16, String) {
    let client = reqwest::Client::new();
    let url = format!("http://{}{}", node.api, path);
    let mut req = client
        .request(method.parse().unwrap(), &url)
        .header("Authorization", format!("Bearer {token}"));
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.text().await.unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sharded_collection_is_counted_reported_exported_and_dropped_across_nodes() {
    let nodes = mini_cluster::start(2).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let token = admin(&nodes);
    let cfg = config(4, 1, "_key");
    let table = shard(&nodes, "d", "c", &cfg, None).await;
    let docs: Vec<Value> = (0..20)
        .map(|i| json!({"_key": format!("k{i}"), "i": i}))
        .collect();
    let (ok, _) = a.coord.insert_batch("d", "c", &cfg, docs).await.unwrap();
    assert_eq!(ok, 20);
    let on_b: Vec<u16> = (0..4u16)
        .filter(|s| table.assignments[s].primary_node == "n1")
        .collect();
    assert!(!on_b.is_empty(), "the table puts no shard on n1");

    let c = "/_api/database/d/collection/c";
    let (s, body) = call(a, "GET", &format!("{c}/count"), &token, None).await;
    assert_eq!(s, 200, "{body}");
    assert!(body.contains(r#""count":20"#), "{body}");
    let (s, body) = call(a, "GET", &format!("{c}/stats"), &token, None).await;
    assert_eq!(s, 200, "{body}");
    assert!(body.contains(r#""document_count":20"#), "{body}");
    let (s, body) = call(a, "GET", &format!("{c}/sharding"), &token, None).await;
    assert_eq!(s, 200, "{body}");
    assert!(body.contains("n1"), "{body}");
    // The list of collections reports the sharded one too.
    let (s, body) = call(a, "GET", "/_api/database/d/collection", &token, None).await;
    assert_eq!(s, 200, "{body}");
    assert!(body.contains(r#""name":"c""#), "{body}");

    // The export streams n1's shards from n1.
    let (s, body) = call(a, "GET", &format!("{c}/export"), &token, None).await;
    assert_eq!(s, 200);
    let mut keys: Vec<String> = body
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["_key"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), 20, "{body}");

    // Truncated from n0: n1's shards are emptied too.
    let (s, body) = call(a, "PUT", &format!("{c}/truncate"), &token, None).await;
    assert_eq!(s, 200, "{body}");
    eventually("n1's shards emptied", || {
        on_b.iter()
            .all(|s| b.count("d", &format!("c_s{s}")).unwrap_or(0) == 0)
    })
    .await;

    // Dropped from n0: n1's shards go with it.
    let (s, body) = call(a, "DELETE", c, &token, None).await;
    assert_eq!(s, 204, "{body}");
    eventually("n1's shards dropped", || {
        on_b.iter()
            .all(|s| b.count("d", &format!("c_s{s}")).is_none())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peers_batch_to_a_shard_reaches_its_replicas() {
    let nodes = mini_cluster::start(2).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let cfg = config(2, 2, "_key");
    let table = shard(&nodes, "d", "r", &cfg, None).await;
    // A shard n0 is primary of, n1 a replica.
    let (sid, _) = table
        .assignments
        .iter()
        .find(|(_, a)| a.primary_node == "n0" && a.replica_nodes.contains(&"n1".to_string()))
        .expect("a shard of n0 replicated on n1");
    let phys = format!("r_s{sid}");
    let client = reqwest::Client::new();
    let resp = client
        .post(format!(
            "http://{}/_api/database/d/document/{phys}/_batch",
            a.api
        ))
        .header("X-Shard-Direct", "true")
        .header("X-Cluster-Secret", SECRET)
        .json(&json!([{"_key": "x1", "v": 1}, {"_key": "x2", "v": 2}]))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert!(resp.text().await.unwrap().contains(r#""inserted":2"#));
    eventually("the replica got the batch", || {
        b.doc("d", &phys, "x1").is_some() && b.doc("d", &phys, "x2").is_some()
    })
    .await;
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn until(ws: &mut Ws, needle: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let msg = tokio::time::timeout(left, ws.next())
            .await
            .unwrap_or_else(|_| panic!("no frame with {needle}"))
            .expect("open")
            .expect("frame");
        if let Message::Text(t) = msg {
            if t.contains(needle) {
                return t.to_string();
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changefeed_on_one_node_follows_the_shards_of_the_other() {
    let nodes = mini_cluster::start(2).await;
    let a = &nodes[0];
    let token = admin(&nodes);
    let cfg = config(4, 1, "_key");
    let table = shard(&nodes, "d", "c", &cfg, None).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{}/_api/ws/changefeed?token={token}",
        a.api
    ))
    .await
    .unwrap();
    ws.send(Message::Text(
        json!({"type": "subscribe", "database": "d", "collection": "c"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    until(&mut ws, "subscribed").await;
    ws.send(Message::Text(
        json!({"type": "live_query", "database": "d", "id": "lq", "query": "FOR x IN c COLLECT WITH COUNT INTO n RETURN n"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    until(&mut ws, "query_result").await;
    // Give the remote streams a moment to connect, then write on n1.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let k = key_with_primary(&table, "n1", "far");
    let _ = physical(&table, &k);
    a.coord
        .insert("d", "c", &cfg, json!({"_key": k}))
        .await
        .unwrap();
    let ev = until(&mut ws, &format!(r#""key":"{k}""#)).await;
    assert!(ev.contains(r#""collection":"c""#), "{ev}");
    ws.close(None).await.ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_uploaded_blob_is_given_to_the_peers() {
    let nodes = mini_cluster::start(2).await;
    let (a, b) = (&nodes[0], &nodes[1]);
    let token = admin(&nodes);
    for n in &nodes {
        let _ = n.storage.create_database("d".to_string());
        n.db("d")
            .create_collection("files".to_string(), Some("blob".to_string()))
            .unwrap();
    }
    let boundary = "srvremote";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"f.bin\"\r\nContent-Type: application/octet-stream\r\n\r\nshared bytes\r\n--{boundary}--\r\n"
        )
        .as_bytes(),
    );
    let resp = reqwest::Client::new()
        .post(format!("http://{}/_api/blob/d/files", a.api))
        .header("Authorization", format!("Bearer {token}"))
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let doc: Value = resp.json().await.unwrap();
    let key = doc["_key"].as_str().unwrap().to_string();
    eventually("n1 holds the chunk", || {
        b.db("d")
            .get_collection("files")
            .ok()
            .and_then(|c| c.get_blob_chunk(&key, 0).ok().flatten())
            .is_some_and(|data| data == b"shared bytes")
    })
    .await;

    // A resumable upload completed on n0 is given to the peers as well.
    let (s, v) = call(
        a,
        "POST",
        "/_api/blob/d/files/upload",
        &token,
        Some(json!({"total_size": 4})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let v: Value = serde_json::from_str(&v).unwrap();
    let id = v["upload_id"].as_str().unwrap().to_string();
    let key2 = v["blob_key"].as_str().unwrap().to_string();
    let resp = reqwest::Client::new()
        .post(format!("http://{}/_api/blob/d/files/upload/{id}/0", a.api))
        .header("Authorization", format!("Bearer {token}"))
        .body(b"abcd".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let (s, body) = call(
        a,
        "POST",
        &format!("/_api/blob/d/files/upload/{id}/complete"),
        &token,
        None,
    )
    .await;
    assert_eq!(s, 200, "{body}");
    eventually("n1 holds the resumable upload", || {
        b.db("d")
            .get_collection("files")
            .ok()
            .and_then(|c| c.get_blob_chunk(&key2, 0).ok().flatten())
            .is_some()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_and_metrics_list_the_members() {
    let nodes = mini_cluster::start(2).await;
    let a = &nodes[0];
    let token = admin(&nodes);
    // A write, so the log has a sequence to measure lag against.
    let _ = a.storage.create_database("d".to_string());
    a.log.activate("test");
    let (s, body) = call(
        a,
        "POST",
        "/_api/database/d/collection",
        &token,
        Some(json!({"name": "c"})),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let (s, body) = call(a, "GET", "/_api/cluster/status", &token, None).await;
    assert_eq!(s, 200, "{body}");
    assert!(body.contains(&nodes[1].api), "{body}");
    let (s, body) = call(a, "GET", "/_api/cluster/info", &token, None).await;
    assert_eq!(s, 200, "{body}");
    let (s, body) = call(a, "GET", "/metrics", &token, None).await;
    assert_eq!(s, 200, "{body}");
    assert!(body.contains("solidb_cluster_healthy_nodes"), "{body}");
    assert!(
        body.contains(r#"solidb_replication_lag_replicas{node_id="n1""#),
        "{body}"
    );
}

/// Run the election and heartbeats on every node until the test ends; the
/// writer's id once every node names it (as `placement_authority_tests`).
async fn elect(nodes: &[TestNode]) -> String {
    use solidb::cluster::election::{Writer, TICK};
    for n in nodes {
        let manager = n.manager.clone();
        let others: Vec<String> = nodes
            .iter()
            .filter(|o| o.id != n.id)
            .map(|o| o.id.clone())
            .collect();
        tokio::spawn(async move {
            loop {
                for o in &others {
                    manager.state().update_heartbeat(o, 0, None);
                }
                manager.election_tick(SECRET).await;
                tokio::time::sleep(TICK).await;
            }
        });
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let writers: Vec<Writer> = nodes.iter().map(|n| n.manager.writer()).collect();
        if let Writer::Node(id) = &writers[0] {
            if writers.iter().all(|w| *w == writers[0]) {
                return id.clone();
            }
        }
        assert!(std::time::Instant::now() < deadline, "no writer elected");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remove_node_on_a_follower_is_passed_to_the_writer() {
    let nodes = mini_cluster::start(3).await;
    let token = admin(&nodes);
    let writer = elect(&nodes).await;
    let followers: Vec<&TestNode> = nodes.iter().filter(|n| n.id != writer).collect();
    let (asked, victim) = (followers[0], followers[1]);
    let (s, body) = call(
        asked,
        "POST",
        "/_api/cluster/remove-node",
        &token,
        Some(json!({"node_address": victim.id})),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["removed_node"], victim.id.as_str(), "{v}");
    assert!(
        !v["remaining_nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == victim.id.as_str()),
        "{v}"
    );
}
