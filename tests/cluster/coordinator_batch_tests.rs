//! Batches of documents through the shard coordinator across nodes
//! (`mini_cluster`): where `insert_batch` and `upsert_batch_to_shards` put
//! each document, what reaches a shard's replica, and what a batch for a
//! node that refuses it reports.

use crate::mini_cluster::{self, config, node, physical, shard};
use serde_json::json;
use solidb::sharding::router::ShardRouter;
use solidb::DbError;

/// The physical shard collections of `d.c` whose primary is `primary`.
fn shards_of(table: &solidb::sharding::coordinator::ShardTable, primary: &str) -> Vec<String> {
    table
        .assignments
        .values()
        .filter(|a| a.primary_node == primary)
        .map(|a| format!("c_s{}", a.shard_id))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_reaches_each_shards_primary_and_its_replica() {
    let nodes = mini_cluster::start(2).await;
    let cfg = config(4, 2, "_key");
    let table = shard(&nodes, "d", "c", &cfg, None).await;
    let docs: Vec<serde_json::Value> = (0..40)
        .map(|i| json!({"_key": format!("b{i}"), "i": i}))
        .collect();
    assert_eq!(
        nodes[0]
            .coord
            .insert_batch("d", "c", &cfg, docs)
            .await
            .unwrap(),
        (40, 0)
    );
    // Every document is on its shard's primary at once, and reaches its
    // replica: this node forwards its own shards' copies before answering,
    // a remote primary forwards its own in the background.
    for i in 0..40 {
        let k = format!("b{i}");
        let phys = physical(&table, &k);
        let s = ShardRouter::route(&k, 4);
        let a = &table.assignments[&s];
        assert_eq!(
            node(&nodes, &a.primary_node).doc("d", &phys, &k).unwrap()["i"],
            i,
            "{k} on its primary"
        );
        for replica in &a.replica_nodes {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while node(&nodes, replica).doc("d", &phys, &k).is_none() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{k} never reached its replica {replica}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            assert_eq!(node(&nodes, replica).doc("d", &phys, &k).unwrap()["i"], i);
        }
    }
    assert!(table
        .assignments
        .values()
        .all(|a| a.replica_nodes.len() == 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_routed_by_a_field_keeps_a_tenant_together() {
    let nodes = mini_cluster::start(2).await;
    let cfg = config(3, 1, "tenant");
    let table = shard(&nodes, "d", "c", &cfg, None).await;
    let docs: Vec<serde_json::Value> = (0..30)
        .map(|i| json!({"_key": format!("f{i}"), "tenant": format!("t{}", i % 3)}))
        .collect();
    assert_eq!(
        nodes[1]
            .coord
            .insert_batch("d", "c", &cfg, docs)
            .await
            .unwrap(),
        (30, 0)
    );
    for i in 0..30 {
        let tenant = format!("t{}", i % 3);
        let s = ShardRouter::route(&tenant, 3);
        let primary = &table.assignments[&s].primary_node;
        let k = format!("f{i}");
        assert!(
            node(&nodes, primary)
                .doc("d", &format!("c_s{s}"), &k)
                .is_some(),
            "{k} with its tenant {tenant} in c_s{s}"
        );
    }
    // The same through an upsert: the documents are updated where they are.
    let updates: Vec<(String, serde_json::Value)> = (0..30)
        .map(|i| {
            (
                format!("f{i}"),
                json!({"_key": format!("f{i}"), "tenant": format!("t{}", i % 3), "v": 2}),
            )
        })
        .collect();
    let mut done = nodes[0]
        .coord
        .upsert_batch_to_shards("d", "c", &cfg, updates)
        .await
        .unwrap();
    done.sort();
    assert_eq!(done.len(), 30);
    for i in 0..30 {
        let tenant = format!("t{}", i % 3);
        let s = ShardRouter::route(&tenant, 3);
        let primary = &table.assignments[&s].primary_node;
        assert_eq!(
            node(&nodes, primary)
                .doc("d", &format!("c_s{s}"), &format!("f{i}"))
                .unwrap()["v"],
            2
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shard_missing_on_its_remote_primary_fails_its_part_of_a_batch() {
    let nodes = mini_cluster::start(2).await;
    let cfg = config(4, 1, "_key");
    let table = shard(&nodes, "d", "c", &cfg, None).await;
    let remote = shards_of(&table, "n1");
    assert!(!remote.is_empty() && remote.len() < 4, "{remote:?}");
    for phys in &remote {
        nodes[1].db("d").delete_collection(phys).unwrap();
    }
    let keys: Vec<String> = (0..40).map(|i| format!("m{i}")).collect();
    let to_remote = keys
        .iter()
        .filter(|k| remote.contains(&physical(&table, k)))
        .count();
    assert!(to_remote > 0 && to_remote < 40);

    let docs = keys.iter().map(|k| json!({"_key": k})).collect();
    let (ok, failed) = nodes[0]
        .coord
        .insert_batch("d", "c", &cfg, docs)
        .await
        .unwrap();
    assert_eq!((ok, failed), (40 - to_remote, to_remote));

    // An upsert answers the keys it stored: this node's shards, one of
    // which it creates again first.
    let local = shards_of(&table, "n0");
    nodes[0].db("d").delete_collection(&local[0]).unwrap();
    let batch: Vec<(String, serde_json::Value)> = keys
        .iter()
        .map(|k| (k.clone(), json!({"_key": k, "u": 1})))
        .collect();
    let mut done = nodes[0]
        .coord
        .upsert_batch_to_shards("d", "c", &cfg, batch.clone())
        .await
        .unwrap();
    done.sort();
    let mut expected: Vec<String> = keys
        .iter()
        .filter(|k| !remote.contains(&physical(&table, k)))
        .cloned()
        .collect();
    expected.sort();
    assert_eq!(done, expected);
    assert!(nodes[0].db("d").get_collection(&local[0]).is_ok());
    // The refusing node is now left out at once (circuit breaker): the
    // same answer, without asking it again.
    let started = std::time::Instant::now();
    let mut again = nodes[0]
        .coord
        .upsert_batch_to_shards("d", "c", &cfg, batch)
        .await
        .unwrap();
    again.sort();
    assert_eq!(again, expected);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_frozen_table_refuses_batches_until_the_reshard_ends() {
    let nodes = mini_cluster::start(2).await;
    let cfg = config(2, 1, "_key");
    let mut table = shard(&nodes, "d", "c", &cfg, None).await;
    table.frozen = true;
    table.version += 1;
    nodes[0].coord.update_shard_table_cache(table);
    let e = nodes[0]
        .coord
        .insert_batch("d", "c", &cfg, vec![json!({"_key": "x"})])
        .await
        .unwrap_err();
    assert!(
        matches!(&e, DbError::Unavailable(m) if m.contains("being resharded")),
        "{e:?}"
    );
    let e = nodes[0]
        .coord
        .upsert_batch_to_shards("d", "c", &cfg, vec![("x".to_string(), json!({}))])
        .await
        .unwrap_err();
    assert!(matches!(e, DbError::Unavailable(_)), "{e:?}");
    // A collection without a table has nothing to route by.
    for coord in [&nodes[0].coord, &nodes[1].coord] {
        assert!(coord
            .insert_batch("d", "nope", &cfg, vec![json!({})])
            .await
            .is_err());
        assert!(coord
            .upsert_batch_to_shards("d", "nope", &cfg, vec![])
            .await
            .is_err());
    }
}

/// A blob for a shard whose primary cannot be reached, and one whose
/// primary is not a member: each refused, nothing stored here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blob_for_an_unreachable_or_unknown_primary_is_refused() {
    let nodes = mini_cluster::start(2).await;
    let a = &nodes[0];
    let cfg = config(3, 1, "_key");
    let mut table = shard(&nodes, "d", "files", &cfg, Some("blob")).await;
    let upload = |key: &str| {
        a.coord.upload_blob(
            "d",
            "files",
            &cfg,
            json!({"_key": key, "name": "x.bin", "type": "application/octet-stream", "chunks": 1, "size": 3}),
            vec![(0, b"abc".to_vec())],
        )
    };

    let k = mini_cluster::key_with_primary(&table, "n1", "gone");
    let phys = physical(&table, &k);
    // A primary at an address nobody answers.
    let ghost = mini_cluster::dead_address().await;
    a.manager.state().add_member(
        solidb::cluster::node::Node::new("ghost".into(), ghost.clone(), ghost),
        solidb::cluster::state::NodeStatus::Active,
    );
    let s = ShardRouter::route(&k, 3);
    table.assignments.get_mut(&s).unwrap().primary_node = "ghost".to_string();
    table.version += 1;
    a.coord.update_shard_table_cache(table.clone());
    let e = upload(&k).await.unwrap_err();
    assert!(!e.to_string().is_empty());
    assert!(a.coord.download_blob("d", "files", &cfg, &k).await.is_err());

    // A primary this node does not know: nothing to write to until the
    // writer node promotes another.
    table.assignments.get_mut(&s).unwrap().primary_node = "stranger".to_string();
    table.version += 1;
    a.coord.update_shard_table_cache(table);
    let e = upload(&k).await.unwrap_err();
    assert!(
        matches!(&e, DbError::Unavailable(m) if m.contains("stranger")),
        "{e:?}"
    );
    let e = a
        .coord
        .insert("d", "files", &cfg, json!({"_key": k}))
        .await
        .unwrap_err();
    assert!(matches!(e, DbError::Unavailable(_)), "{e:?}");
    assert!(a.db("d").get_collection(&phys).is_err() || a.doc("d", &phys, &k).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn export_requires_every_assigned_shard() {
    use crate::mini_cluster::{config, publish, shard, start, SECRET};
    let nodes = start(2).await;
    let a = &nodes[0];
    let cfg = config(2, 1, "_key");
    let mut table = shard(&nodes, "d", "items", &cfg, None).await;
    let url = format!("http://{}/_api/database/d/collection/items/export", a.api);
    let send = || {
        reqwest::Client::new()
            .get(&url)
            .header("X-Cluster-Secret", SECRET)
            .header("X-Shard-Direct", "true")
            .send()
    };
    for i in 0..8 {
        a.coord
            .insert(
                "d",
                "items",
                &cfg,
                serde_json::json!({"_key":i.to_string()}),
            )
            .await
            .unwrap();
    }
    let response = send().await.unwrap();
    assert!(response.status().is_success(), "{response:?}");
    assert_eq!(response.text().await.unwrap().lines().count(), 8);
    table.version += 1;
    table.assignments.get_mut(&1).unwrap().primary_node = "absent".into();
    publish(&nodes, &table);
    let result = send().await;
    if let Ok(response) = result {
        if response.status().is_success() {
            assert!(
                response.bytes().await.is_err(),
                "a missing shard cannot be a success"
            );
        }
    }
}
