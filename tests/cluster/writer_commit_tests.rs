//! What a writer's commit is answered once its lease is gone (card #1086).

use super::mini_cluster::{start, SECRET};
use solidb::server::writer_election::{await_majority, writer_term};
use solidb::sync::state::SyncState;
use std::sync::Arc;
use std::time::Duration;

/// A peer that pulled a commit may have set it aside, so having pulled it
/// is not enough: the commit is acknowledged only while the lease is held
/// for the term it was made under.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_whose_term_is_over_is_not_acknowledged() {
    let nodes = start(3).await;
    let mut receivers = Vec::new();
    for n in &nodes {
        let state = Arc::new(SyncState::new(n.storage.clone(), n.id.clone()));
        // Every peer has pulled everything.
        for peer in nodes.iter().filter(|p| p.id != n.id) {
            state.update_sent_sequence(&peer.id, 1_000);
        }
        let (commands, receiver) = tokio::sync::mpsc::channel(16);
        n.manager.attach_sync(state, commands);
        receivers.push(receiver);
    }
    let mut elected = None;
    for _ in 0..300 {
        elected = nodes.iter().find(|n| n.manager.term_if_writer().is_some());
        if elected.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let writer = elected.expect("a writer within 30 s");
    let manager = Some(&writer.manager);
    let term = writer_term(manager).unwrap();
    assert!(term.is_some());
    await_majority(manager, 10, SECRET, term).await.unwrap();

    let other = nodes.iter().find(|n| n.id != writer.id).unwrap();
    assert!(writer_term(Some(&other.manager)).is_err());

    // It gives up its place between the commit and its acknowledgement.
    writer.manager.step_down();
    let e = await_majority(manager, 10, SECRET, term).await.unwrap_err();
    assert!(e.to_string().contains("lost its place"), "{e}");
    assert!(writer_term(manager).is_err());

    // Alone, a node commits under no term and waits for nobody.
    assert_eq!(writer_term(None).unwrap(), None);
    await_majority(None, 10, SECRET, None).await.unwrap();
}

/// A writer killed after it stored a commit and before it logged it (the
/// log is another store): the next start logs it, once, with its term.
#[test]
fn a_commit_stored_and_not_logged_is_logged_at_the_next_start() {
    use serde_json::json;
    use solidb::server::routes::log_unlogged_commits;
    use solidb::sync::log::SyncLog;
    use solidb::sync::protocol::{transaction_term, transaction_writes};
    use solidb::transaction::IsolationLevel;

    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().to_str().unwrap();
    let engine = solidb::StorageEngine::new(path).unwrap();
    engine.create_database("app".to_string()).unwrap();
    let app = engine.get_database("app").unwrap();
    app.create_collection("c".to_string(), None).unwrap();
    let c = app.get_collection("c").unwrap();
    c.insert(json!({"_key": "gone"})).unwrap();
    engine.initialize_transactions().unwrap();
    let manager = engine.transaction_manager().unwrap();
    let commit = |key: &str, term| {
        let id = manager.begin(IsolationLevel::ReadCommitted).unwrap();
        let tx = manager.get(id).unwrap();
        {
            let mut tx = tx.write().unwrap();
            let (wal, locks) = (manager.wal(), manager.lock_manager());
            c.insert_tx(&mut tx, wal, locks, json!({"_key": key}))
                .unwrap();
            if key == "a" {
                c.delete_tx(&mut tx, wal, locks, "gone").unwrap();
            }
        }
        engine.commit_transaction_under(id, term)
    };

    // The process stops in the observer, before the log has the commit.
    engine.observe_cascades(|_, _| panic!("killed"));
    let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| commit("a", Some(7))));
    assert!(stopped.is_err());
    assert!(c.get("a").is_ok(), "stored");
    assert_eq!(engine.unlogged_commits().len(), 1);

    let log = SyncLog::new("n1".to_string(), path, 1000).unwrap();
    log_unlogged_commits(&engine, &log);
    let entries = log.tail(100);
    let marker = &entries[0];
    assert_eq!(
        transaction_term(marker.operation, marker.data.as_deref()),
        Some(7)
    );
    assert_eq!(
        transaction_writes(marker.operation, marker.data.as_deref()),
        Some(2)
    );
    let mut keys: Vec<_> = entries[1..]
        .iter()
        .map(|e| (e.key.as_str(), e.data.is_some()))
        .collect();
    keys.sort();
    assert_eq!(keys, [("a", true), ("gone", false)]);
    assert!(engine.unlogged_commits().is_empty());
    log_unlogged_commits(&engine, &log);
    assert_eq!(log.tail(100).len(), 3, "logged once");

    // One that was logged leaves no record behind, nor does one of a node
    // that is not a cluster's writer.
    engine.observe_cascades(|_, _| {});
    commit("b", Some(7)).unwrap();
    commit("d", None).unwrap();
    assert!(engine.unlogged_commits().is_empty());
}

/// The end of a reopened log, whose cache starts with its oldest entries:
/// the commits a former writer has to take back are at that end.
#[test]
fn the_tail_of_a_reopened_log_reaches_its_end() {
    use solidb::sync::log::{LogEntry, SyncLog};
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().to_str().unwrap();
    let open = || SyncLog::new("n1".to_string(), path, 10).unwrap();
    {
        let log = open();
        for i in 0..50 {
            log.append(LogEntry::new_op(
                "d".to_string(),
                "c".to_string(),
                solidb::sync::protocol::Operation::Update,
                format!("k{i}"),
                None,
            ));
        }
    }
    let log = open();
    let keys = |n| -> Vec<String> { log.tail(n).into_iter().map(|e| e.key).collect() };
    let all: Vec<String> = (0..50).map(|i| format!("k{i}")).collect();
    assert_eq!(keys(1_000), all);
    assert_eq!(keys(3), all[47..]);
}
