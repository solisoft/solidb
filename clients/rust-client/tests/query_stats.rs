//! Live checks use the isolated database created by benchmarks/query_counters.py.
use serde_json::{json, Value};
use solidb_client::{protocol::IsolationLevel, SoliDBClient};

#[tokio::test]
#[ignore = "requires a populated local test server"]
async fn live_query_stats() {
    let db = "bench";
    let port = std::env::var("SOLIDB_TEST_PORT").unwrap();
    let mut client = SoliDBClient::connect_with_pool(&format!("127.0.0.1:{port}"), 2)
        .await
        .unwrap();
    client
        .auth(db, "admin", &std::env::var("SOLIDB_TEST_PASSWORD").unwrap())
        .await
        .unwrap();
    let query = "FOR a IN items COLLECT AGGREGATE n=SUM(a.amount) RETURN n";
    let measured = client
        .query_as_with_stats::<u64>(db, query, None, false)
        .await
        .unwrap();
    assert_eq!(measured.rows, [400000]);
    assert!(measured.frame_bytes > 4);
    if std::env::var_os("SOLIDB_TEST_LEGACY").is_some() {
        assert!(measured.stats.is_none());
        return;
    }
    assert_eq!(measured.stats.unwrap().documents_scanned, Some(400000));
    let point = "FOR a IN items FILTER a._key=='d100' RETURN a.amount";
    for (cache, hit) in [(false, false), (true, false), (true, true), (false, false)] {
        let row = client
            .query_as_with_stats::<u64>(db, point, None, cache)
            .await
            .unwrap();
        assert_eq!(row.rows, [1]);
        let stats = row.stats.unwrap();
        assert_eq!(stats.documents_scanned, Some(u64::from(!hit)));
        assert_eq!(stats.cache_hit, Some(hit));
        assert_eq!(stats.documents_returned, Some(1));
    }
    assert_eq!(
        client
            .query_as::<u64>(db, point, None, false)
            .await
            .unwrap(),
        [1]
    );
    let (doc, bytes) = client.get_with_bytes(db, "items", "d100").await.unwrap();
    assert_eq!(doc["amount"], 1);
    assert!(bytes > 4);
    client
        .begin_transaction(db, Some(IsolationLevel::RepeatableRead))
        .await
        .unwrap();
    let staged = client
        .query_as_with_stats::<Value>(
            db,
            "INSERT {_key:'tmp',amount:3} INTO items RETURN NEW.amount",
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(staged.rows, [json!(3)]);
    assert_eq!(staged.stats.unwrap().documents_scanned, None);
    let inside = client
        .query_as_with_stats::<u64>(db, query, None, false)
        .await
        .unwrap();
    assert_eq!(inside.rows, [400003]);
    assert_eq!(inside.stats.unwrap().documents_scanned, Some(400001));
    let by_key = client
        .query_as_with_stats::<u64>(db, "RETURN DOCUMENT('items', 'tmp').amount", None, false)
        .await
        .unwrap();
    assert_eq!(by_key.rows, [3]);
    assert_eq!(by_key.stats.unwrap().documents_scanned, Some(1));
    client.rollback().await.unwrap();
    assert!(client.get(db, "items", "tmp").await.is_err());
    assert!(client
        .query_as_with_stats::<Value>(db, "RETURN missing()", None, false)
        .await
        .is_err());
    let after = client
        .query_as_with_stats::<u64>(db, "RETURN 1", None, false)
        .await
        .unwrap();
    assert_eq!(after.stats.unwrap().documents_scanned, Some(0));
}

/// Alternate the same typed call between local servers. Each observation
/// averages a block of short requests or times one full aggregation.
#[tokio::test]
#[ignore = "benchmarks/query_counters.py --client --runs 31"]
async fn native_timings() {
    use std::time::Instant;
    let targets: Vec<(String, u16, String)> =
        serde_json::from_str(&std::env::var("SOLIDB_BENCH_TARGETS").unwrap()).unwrap();
    let runs = std::env::var("SOLIDB_BENCH_RUNS")
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let mut connections = Vec::new();
    for (mode, port, password) in targets {
        let mut client = SoliDBClient::connect_with_pool(&format!("127.0.0.1:{port}"), 1)
            .await
            .unwrap();
        client.auth("bench", "admin", &password).await.unwrap();
        connections.push((mode, client, Vec::new()));
    }
    let point = "FOR a IN items FILTER a._key=='d7' RETURN a.amount";
    let sum = "FOR a IN items COLLECT AGGREGATE n=SUM(a.amount) RETURN n";
    println!("native,mode,requests,p50_us,p95_us");
    for (label, query, cache, block) in [
        ("point", point, false, 200),
        ("hit", point, true, 200),
        ("sum", sum, false, 1),
    ] {
        for i in 0..runs + 3 {
            connections.rotate_left(1);
            for (mode, client, samples) in &mut connections {
                let profile = mode == "profiled";
                let start = Instant::now();
                for _ in 0..block {
                    let rows = if profile {
                        let result = client
                            .query_as_with_stats::<u64>("bench", query, None, cache)
                            .await
                            .unwrap();
                        assert!(result.stats.is_some());
                        result.rows
                    } else {
                        client
                            .query_as::<u64>("bench", query, None, cache)
                            .await
                            .unwrap()
                    };
                    assert_eq!(rows, [if query == sum { 400000 } else { 1 }]);
                }
                if i >= 3 {
                    samples.push(start.elapsed().as_secs_f64() * 1e6 / block as f64);
                }
            }
        }
        for (mode, _, samples) in &mut connections {
            samples.sort_by(f64::total_cmp);
            println!(
                "{label},{mode},{},{:.2},{:.2}",
                runs * block,
                samples[runs / 2],
                samples[(runs * 95).div_ceil(100) - 1]
            );
            samples.clear();
        }
    }
}
