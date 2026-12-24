//! A write is stored, then logged for the other nodes: a process killed in
//! between logs it when it starts again (card #1399).

use serde_json::{json, Value};
use solidb::server::routes::log_unlogged_writes;
use solidb::storage::change_hook::ChangeHook;
use solidb::storage::collection::ChangeEvent;
use solidb::storage::unlogged::forget_logged;
use solidb::sync::log::{LogEntry, SyncLog};
use solidb::sync::protocol::Operation;
use solidb::{parse, Collection, QueryExecutor, StorageEngine};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Stops the thread that writes, once its write is stored.
struct Killer(Arc<AtomicBool>);

/// A collection no trigger watches takes shorter paths: this one's writes
/// are stopped by the log's absence instead.
struct Quiet;

impl ChangeHook for Quiet {
    fn wants(&self, _: &str) -> bool {
        false
    }
    fn changed(&self, _: &str, _: &ChangeEvent) {}
}

impl ChangeHook for Killer {
    fn wants(&self, _: &str) -> bool {
        true
    }
    fn changed(&self, _: &str, _: &ChangeEvent) {
        assert!(!self.0.load(Ordering::SeqCst), "killed");
    }
}

struct Node {
    engine: StorageEngine,
    log: SyncLog,
    killing: Arc<AtomicBool>,
    _dir: tempfile::TempDir,
}

fn node() -> Node {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().to_str().unwrap();
    let engine = StorageEngine::new(path).unwrap();
    engine.create_database("d".to_string()).unwrap();
    let db = engine.get_database("d").unwrap();
    db.create_collection("c".to_string(), None).unwrap();
    let killing = Arc::new(AtomicBool::new(false));
    engine.set_change_hook(Arc::new(Killer(killing.clone())));
    let log = SyncLog::new("n1".to_string(), path, 1000).unwrap();
    Node {
        engine,
        log,
        killing,
        _dir: dir,
    }
}

impl Node {
    fn c(&self) -> Collection {
        self.engine.get_collection("d:c").unwrap()
    }

    fn query(&self, text: &str) -> Vec<Value> {
        QueryExecutor::with_database(&self.engine, "d".to_string())
            .with_replication(&self.log)
            .execute(&parse(text).unwrap())
            .unwrap()
    }

    /// Run `text` on a thread that dies once its first write is stored.
    fn killed(&self, text: &str) {
        self.killing.store(true, Ordering::SeqCst);
        let ended = std::thread::scope(|s| s.spawn(|| self.query(text)).join().is_err());
        self.killing.store(false, Ordering::SeqCst);
        assert!(ended, "{text} was not stopped");
    }

    fn records(&self) -> usize {
        self.engine.unlogged_writes().1.len()
    }

    /// What the next start logs.
    fn restart(&self) -> Vec<(Operation, String, Option<Value>)> {
        let before = self.log.current_sequence();
        log_unlogged_writes(&self.engine, &self.log);
        assert_eq!(self.records(), 0, "a record outlived the start");
        entries(&self.log, before)
    }
}

fn entries(log: &SyncLog, after: u64) -> Vec<(Operation, String, Option<Value>)> {
    if log.current_sequence() == after {
        return Vec::new();
    }
    let read = |e: LogEntry| {
        let data = e.data.map(|d| serde_json::from_slice(&d).unwrap());
        (e.operation, e.key, data)
    };
    log.get_entries_after(after, 100_000)
        .into_iter()
        .map(read)
        .collect()
}

#[test]
fn every_kind_of_write_cut_before_the_log_is_logged_at_the_next_start() {
    let n = node();
    n.query("FOR i IN 1..5 INSERT {_key: CONCAT('k', i), v: 0} INTO c");
    let start = n.log.current_sequence();
    assert_eq!(start, 5);

    for (text, keys) in [
        ("INSERT {_key: 'one', v: 1} INTO c", vec!["one"]),
        (
            "FOR i IN 1..3 INSERT {_key: CONCAT('m', i), v: 1} INTO c",
            vec!["m1", "m2", "m3"],
        ),
        ("UPDATE 'k1' WITH {v: 2} IN c", vec!["k1"]),
        (
            "FOR x IN c FILTER x._key IN ['k2', 'k3'] UPDATE x WITH {v: 3} IN c",
            vec!["k2", "k3"],
        ),
        (
            "UPSERT {_key: 'up'} INSERT {_key: 'up', v: 4} UPDATE {v: 5} IN c",
            vec!["up"],
        ),
    ] {
        n.killed(text);
        assert!(n.records() > 0, "{text}: nothing says it is not logged");
        let logged = n.restart();
        let mut found: Vec<&str> = logged.iter().map(|(_, k, _)| k.as_str()).collect();
        found.sort();
        assert_eq!(found, keys, "{text}");
        for (operation, key, data) in &logged {
            assert_eq!(*operation, Operation::Update);
            let stored = n.c().get(key).unwrap().to_value();
            assert_eq!(data.as_ref(), Some(&stored), "{text}");
        }
        assert!(n.restart().is_empty(), "{text}: logged twice");
    }

    n.killed("REMOVE 'k4' IN c");
    assert_eq!(n.restart(), [(Operation::Delete, "k4".to_string(), None)]);
}

#[test]
fn a_logged_write_is_not_logged_again() {
    let n = node();
    n.query("FOR i IN 1..20 INSERT {_key: CONCAT('k', i), v: 0} INTO c");
    n.query("FOR x IN c UPDATE x WITH {v: x.v + 1} IN c");
    n.query("FOR x IN c FILTER x._key IN ['k1', 'k2'] REMOVE x IN c");
    // The last write's record is still there, its entry too.
    assert!(n.records() > 0);
    assert!(n.records() < 5, "records are removed as writes go");
    assert!(n.restart().is_empty());

    // A quiet node's last records go without another write.
    n.query("INSERT {_key: 'last'} INTO c");
    assert_eq!(n.records(), 1);
    forget_logged();
    assert_eq!(n.records(), 0);
}

#[test]
fn what_followed_the_cut_decides() {
    // Written again and logged since: nothing to add.
    let n = node();
    n.killed("INSERT {_key: 'a', v: 1} INTO c");
    n.query("UPDATE 'a' WITH {v: 2} IN c");
    assert!(n.restart().is_empty());

    // Inserted, logged, then updated and cut: the update is missing.
    n.query("INSERT {_key: 'b', v: 1} INTO c");
    n.killed("UPDATE 'b' WITH {v: 2} IN c");
    let logged = n.restart();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].2.as_ref().unwrap()["v"], json!(2));

    // Removed by a truncate the log holds: no delete of its own.
    n.killed("REMOVE 'b' IN c");
    n.c().truncate().unwrap();
    n.log.log_truncate("d", "c");
    assert!(n.restart().is_empty());

    // Expired or otherwise gone, without a delete of ours: nothing.
    n.killed("INSERT {_key: 'e'} INTO c");
    n.c().delete("e").unwrap();
    assert!(n.restart().is_empty());
}

#[test]
fn a_write_nobody_logs_leaves_no_record() {
    let n = node();
    // A write applied from a peer, or the server's own.
    n.c().insert(json!({"_key": "own"})).unwrap();
    QueryExecutor::with_database(&n.engine, "d".to_string())
        .execute(&parse("INSERT {_key: 'q'} INTO c").unwrap())
        .unwrap();
    assert_eq!(n.records(), 0);
}

/// A bulk insert was the case seen: 3,000 documents left on the killed node.
#[test]
fn a_large_insert_is_logged_whole() {
    let n = node();
    n.killed("FOR i IN 1..3000 INSERT {_key: CONCAT('k', i)} INTO c");
    let stored = n.c().count();
    assert!(stored > 0);
    assert_eq!(n.restart().len(), stored);
}

/// Updates of a collection with nothing to maintain beside its documents are
/// written by a path of their own.
#[test]
fn a_bulk_update_of_a_bare_collection_says_that_it_is_not_logged() {
    let n = node();
    n.query("FOR i IN 1..3 INSERT {_key: CONCAT('k', i), v: 0} INTO c");
    n.engine.set_change_hook(Arc::new(Quiet));
    let changes = json!({"v": 1});
    std::thread::scope(|s| {
        s.spawn(|| {
            let _watch = n.log.watch();
            let updates: Vec<_> = ["k1", "k2"]
                .map(|k| (k.to_string(), changes.clone()))
                .into();
            n.c().update_batch(&updates).unwrap();
        });
    });
    let mut keys: Vec<_> = n.restart().into_iter().map(|(_, key, _)| key).collect();
    keys.sort();
    assert_eq!(keys, ["k1", "k2"]);
}

/// What a foreign key deletes with the document is the delete's too.
#[test]
fn a_cascade_cut_before_the_log_is_logged_whole() {
    use solidb::storage::collection::references::ForeignKeySpec;
    use solidb::storage::foreign_keys::OnDelete;
    let n = node();
    n.c()
        .add_foreign_key(ForeignKeySpec::new("parent", "c", OnDelete::Cascade))
        .unwrap();
    // Have the engine tell what it cascades into, as a server does.
    n.engine.observe_cascades(|_, _| {});
    n.query("INSERT {_key: 'p'} INTO c");
    n.query("INSERT {_key: 'child', parent: 'p'} INTO c");
    n.killed("REMOVE 'p' IN c");
    assert_eq!(n.c().count(), 0);
    let mut logged = n.restart();
    logged.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        logged,
        [
            (Operation::Delete, "child".to_string(), None),
            (Operation::Delete, "p".to_string(), None)
        ]
    );
}

#[test]
fn a_driver_write_cut_before_the_log_is_logged_at_the_next_start() {
    use solidb::driver::handlers::document;
    use solidb::driver::DriverHandler;
    let n = node();
    n.query("FOR i IN 1..3 INSERT {_key: CONCAT('k', i), v: 0} INTO c");
    // A log of its own, over the same documents: the handler takes an `Arc`.
    let dir = tempfile::TempDir::new().unwrap();
    let log = Arc::new(SyncLog::new("n1".into(), dir.path().to_str().unwrap(), 100).unwrap());
    let engine = Arc::new(n.engine.clone());
    let names = || ("d".to_string(), "c".to_string());
    type Write<'a> = &'a (dyn Fn(&DriverHandler) + Sync);
    let writes: [(Write, &[&str]); 4] = [
        (
            &|h| {
                let (d, c) = names();
                document::handle_insert(h, d, c, Some("new".into()), json!({"v": 1}));
            },
            &["new"],
        ),
        (
            &|h| {
                let (d, c) = names();
                document::handle_update(h, d, c, "k1".into(), json!({"v": 1}), true);
            },
            &["k1"],
        ),
        (
            &|h| {
                let (d, c) = names();
                document::handle_bulk_insert(h, d, c, vec![json!({"_key": "b1"})]);
            },
            &["b1"],
        ),
        (
            &|h| {
                let (d, c) = names();
                document::handle_delete(h, d, c, "k2".into());
            },
            &["k2"],
        ),
    ];
    for (write, keys) in writes {
        n.killing.store(true, Ordering::SeqCst);
        let handler = || DriverHandler::new(engine.clone(), Some(log.clone()));
        let ended = std::thread::scope(|s| s.spawn(|| write(&handler())).join().is_err());
        n.killing.store(false, Ordering::SeqCst);
        assert!(ended, "{keys:?}");
        let before = log.current_sequence();
        log_unlogged_writes(&n.engine, &log);
        let found: Vec<_> = entries(&log, before).into_iter().map(|e| e.1).collect();
        assert_eq!(found, keys);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http_write_cut_before_the_log_is_logged_at_the_next_start() {
    use super::mini_cluster::{start, SECRET};
    let nodes = start(1).await;
    let n = &nodes[0];
    n.storage.create_database("d".to_string()).unwrap();
    n.db("d").create_collection("c".to_string(), None).unwrap();
    let c = n.db("d").get_collection("c").unwrap();
    for key in ["k1", "k2", "k3"] {
        c.insert(json!({"_key": key, "v": 0})).unwrap();
    }
    let killing = Arc::new(AtomicBool::new(true));
    n.storage.set_change_hook(Arc::new(Killer(killing)));
    let url = format!("http://{}/_api/database/d/document/c", n.api);
    let http = reqwest::Client::new();
    for (request, key) in [
        (http.post(&url).json(&json!({"_key": "new"})), "new"),
        (http.put(format!("{url}/k1")).json(&json!({"v": 1})), "k1"),
        (
            http.put(format!("{url}/k2?replace=true"))
                .json(&json!({"v": 1})),
            "k2",
        ),
        (http.delete(format!("{url}/k3")), "k3"),
    ] {
        let answer = request
            .header("X-Cluster-Secret", SECRET)
            .header("X-Shard-Direct", "true")
            .send()
            .await;
        // The handler died with its connection.
        if let Ok(answer) = answer {
            panic!("{key}: answered {}", answer.status());
        }
        let before = n.log.current_sequence();
        log_unlogged_writes(&n.storage, &n.log);
        let found: Vec<_> = entries(&n.log, before).into_iter().map(|e| e.1).collect();
        assert_eq!(found, [key]);
    }
}
