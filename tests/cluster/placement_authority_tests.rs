//! Shard placement decided by the elected writer node (cards #1092–#1095),
//! on nodes in this process (`mini_cluster`) that elect one by the lease
//! protocol over their HTTP APIs.

use crate::mini_cluster::{self, config, node, shard, TestNode, SECRET};
use serde_json::json;
use solidb::cluster::election::{Writer, TICK};

/// Run the election and the heartbeats on every node, as the server does,
/// until the test ends; the writer's id once every node names the same one.
async fn elect(nodes: &[TestNode]) -> String {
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
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let writers: Vec<Writer> = nodes.iter().map(|n| n.manager.writer()).collect();
        if let Writer::Node(id) = &writers[0] {
            if writers.iter().all(|w| *w == writers[0]) {
                return id.clone();
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no writer elected: {writers:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_writer_decides_placement_and_the_others_ask_it() {
    let nodes = mini_cluster::start(2).await;
    let writer = elect(&nodes).await;
    let w = node(&nodes, &writer);
    let f = nodes.iter().find(|n| n.id != writer).unwrap();
    assert!(w.coord.is_placement_authority());
    assert!(!f.coord.is_placement_authority());
    assert_eq!(f.coord.placement_authority_address(), Some(w.api.clone()));
    assert_eq!(w.coord.placement_authority_address(), None);

    let cfg = config(2, 1, "_key");
    shard(&nodes, "d", "c", &cfg, None).await;
    let docs: Vec<serde_json::Value> = (0..40)
        .map(|i| json!({"_key": format!("p{i}"), "i": i}))
        .collect();
    assert_eq!(
        w.coord.insert_batch("d", "c", &cfg, docs).await.unwrap(),
        (40, 0)
    );

    // A new shard count, asked of the node that does not decide: passed
    // on to the writer, which moves the documents and publishes the table.
    for n in &nodes {
        n.db("d")
            .get_collection("c")
            .unwrap()
            .set_shard_config(&config(3, 1, "_key"))
            .unwrap();
    }
    f.coord.rebalance().await.unwrap();
    let published = w.coord.get_shard_table("d", "c").unwrap();
    assert_eq!(published.num_shards, 3);
    assert!(published.version > 0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while f.coord.get_shard_table("d", "c").map(|t| t.version) != Some(published.version) {
        assert!(
            std::time::Instant::now() < deadline,
            "the table never reached {}",
            f.id
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    for i in 0..40 {
        let k = format!("p{i}");
        assert_eq!(f.coord.get("d", "c", &k).await.unwrap()["i"], i, "{k}");
    }
    assert_eq!(f.coord.get_total_count("d", "c", None).await.unwrap(), 40);

    // An upkeep round with nothing to change keeps the placement.
    w.coord.placement_tick().await;
    assert_eq!(
        w.coord.get_shard_table("d", "c").unwrap().assignments,
        published.assignments
    );

    // Back down to 2, asked of the writer itself: the shard that goes is
    // emptied into the others, wherever they live, and nothing is lost.
    for n in &nodes {
        n.db("d")
            .get_collection("c")
            .unwrap()
            .set_shard_config(&config(2, 1, "_key"))
            .unwrap();
    }
    w.coord.rebalance().await.unwrap();
    let shrunk = w.coord.get_shard_table("d", "c").unwrap();
    assert_eq!(shrunk.num_shards, 2);
    assert!(shrunk.version > published.version);
    for i in 0..40 {
        let k = format!("p{i}");
        assert_eq!(w.coord.get("d", "c", &k).await.unwrap()["i"], i, "{k}");
    }
    assert_eq!(w.coord.get_total_count("d", "c", None).await.unwrap(), 40);

    // The follower taken out of placement: its shards move to the writer.
    let removed = w.coord.decommission(&f.id).await.unwrap();
    assert_eq!(removed, f.id);
    let after = w.coord.get_shard_table("d", "c").unwrap();
    assert!(after
        .assignments
        .values()
        .all(|a| a.primary_node == writer && !a.replica_nodes.contains(&f.id)));
    for i in 0..40 {
        let k = format!("p{i}");
        assert_eq!(w.coord.get("d", "c", &k).await.unwrap()["i"], i, "{k}");
    }
    assert_eq!(w.coord.get_total_count("d", "c", None).await.unwrap(), 40);
}
