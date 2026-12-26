//! What `repeatable_read` and `serializable` add to a transaction's queries
//! (card #802): what they read is recorded and checked at commit.
//!
//! - A document read by key must still be at the revision read (or still be
//!   absent) when the transaction commits.
//! - A collection read any other way (a scan, an index) must not have been
//!   written at all since the transaction first read it.
//! - At every level, a query reads by key what its own transaction staged.

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use solidb::scripting::ScriptStats;
use solidb::server::routes::create_router;
use solidb::storage::StorageEngine;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

use crate::common;

const DB: &str = "iso";

struct App {
    router: axum::Router,
    token: String,
    _tmp: TempDir,
}

impl App {
    /// A server with database `iso` and collection `doctors`: alice and bob,
    /// both on call.
    async fn new() -> Self {
        let tmp = TempDir::new().expect("temp dir");
        let engine = StorageEngine::new(tmp.path().to_str().unwrap()).expect("storage engine");
        engine.initialize().expect("initialize");
        let router = create_router(
            engine.clone(),
            None,
            None,
            None,
            None,
            Arc::new(ScriptStats::default()),
            None,
            None,
            0,
        );
        let token = common::seed_user_token(&engine, "test_admin", &["admin"]);
        let app = App {
            router,
            token,
            _tmp: tmp,
        };
        app.call("POST", "/_api/database", json!({"name": DB}))
            .await;
        for collection in ["doctors", "log"] {
            app.call(
                "POST",
                &format!("/_api/database/{DB}/collection"),
                json!({"name": collection}),
            )
            .await;
        }
        let (status, out) = app
            .cursor(
                "FOR k IN ['alice', 'bob'] INSERT {_key: k, on_call: true, shifts: 0} INTO doctors",
            )
            .await;
        assert!(status.is_success(), "seeding failed: {out}");
        app
    }

    async fn call(&self, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("Content-Type", "application/json")
                    .header("Authorization", format!("Bearer {}", self.token))
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A query outside any transaction.
    async fn cursor(&self, query: &str) -> (StatusCode, Value) {
        self.call(
            "POST",
            &format!("/_api/database/{DB}/cursor"),
            json!({"query": query}),
        )
        .await
    }

    async fn begin(&self, level: &str) -> String {
        let (status, out) = self
            .call(
                "POST",
                &format!("/_api/database/{DB}/transaction/begin"),
                json!({"isolationLevel": level}),
            )
            .await;
        assert!(status.is_success(), "begin failed: {out}");
        out["id"].as_str().unwrap().to_string()
    }

    async fn query(&self, tx: &str, query: &str) -> (StatusCode, Value) {
        self.call(
            "POST",
            &format!("/_api/database/{DB}/transaction/{tx}/query"),
            json!({"query": query}),
        )
        .await
    }

    /// A query in `tx` that has to succeed; its rows.
    async fn rows(&self, tx: &str, query: &str) -> Value {
        let (status, out) = self.query(tx, query).await;
        assert_eq!(status, StatusCode::OK, "{query}: {out}");
        out["result"].clone()
    }

    async fn commit(&self, tx: &str) -> StatusCode {
        self.call(
            "POST",
            &format!("/_api/database/{DB}/transaction/{tx}/commit"),
            json!({}),
        )
        .await
        .0
    }

    async fn on_call(&self) -> Vec<String> {
        let (_, out) = self
            .cursor("FOR d IN doctors FILTER d.on_call == true SORT d._key RETURN d._key")
            .await;
        out["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }
}

/// "Go off call if someone else stays on call", decided from a scan.
fn leave_if_covered(me: &str) -> String {
    format!(
        "FOR d IN doctors FILTER d._key == '{me}' \
         LET n = LENGTH(FOR x IN doctors FILTER x.on_call == true RETURN 1) \
         FILTER n >= 2 UPDATE d WITH {{on_call: false}} IN doctors RETURN 1"
    )
}

/// The same decision, reading the other doctor by key.
fn leave_if_other_on_call(me: &str, other: &str) -> String {
    format!(
        "FOR d IN doctors FILTER d._key == '{me}' \
         LET o = DOCUMENT('doctors/{other}') \
         FILTER o.on_call == true UPDATE d WITH {{on_call: false}} IN doctors RETURN 1"
    )
}

#[tokio::test]
async fn write_skew_through_a_scan_is_refused_at_serializable() {
    let app = App::new().await;
    let t1 = app.begin("serializable").await;
    let t2 = app.begin("serializable").await;
    assert_eq!(app.rows(&t1, &leave_if_covered("alice")).await, json!([1]));
    assert_eq!(app.rows(&t2, &leave_if_covered("bob")).await, json!([1]));

    assert_eq!(app.commit(&t1).await, StatusCode::OK);
    assert_eq!(app.commit(&t2).await, StatusCode::CONFLICT);
    assert_eq!(app.on_call().await, vec!["bob"]);
}

#[tokio::test]
async fn write_skew_through_reads_by_key_is_refused_at_repeatable_read() {
    let app = App::new().await;
    let t1 = app.begin("repeatable_read").await;
    let t2 = app.begin("repeatable_read").await;
    let leave_alice = leave_if_other_on_call("alice", "bob");
    let leave_bob = leave_if_other_on_call("bob", "alice");
    assert_eq!(app.rows(&t1, &leave_alice).await, json!([1]));
    assert_eq!(app.rows(&t2, &leave_bob).await, json!([1]));

    assert_eq!(app.commit(&t1).await, StatusCode::OK);
    assert_eq!(app.commit(&t2).await, StatusCode::CONFLICT);
    assert_eq!(app.on_call().await, vec!["bob"]);
}

/// `read_committed` is what it was: both commit, nobody is on call.
#[tokio::test]
async fn write_skew_goes_through_at_read_committed() {
    let app = App::new().await;
    let t1 = app.begin("read_committed").await;
    let t2 = app.begin("read_committed").await;
    app.rows(&t1, &leave_if_covered("alice")).await;
    app.rows(&t2, &leave_if_covered("bob")).await;

    assert_eq!(app.commit(&t1).await, StatusCode::OK);
    assert_eq!(app.commit(&t2).await, StatusCode::OK);
    assert!(app.on_call().await.is_empty());
}

/// Reading a document by key does not tie the transaction to the rest of
/// the collection: another document may be written meanwhile.
#[tokio::test]
async fn a_read_by_key_does_not_conflict_with_a_write_to_another_document() {
    let app = App::new().await;
    let tx = app.begin("serializable").await;
    let read = "FOR d IN doctors FILTER d._key == 'alice' RETURN d.shifts";
    assert_eq!(app.rows(&tx, read).await, json!([0]));
    app.rows(
        &tx,
        "FOR d IN doctors FILTER d._key == 'alice' UPDATE d WITH {shifts: d.shifts + 1} IN doctors RETURN NEW.shifts",
    )
    .await;

    let (status, _) = app.cursor("UPDATE 'bob' WITH {shifts: 7} IN doctors").await;
    assert!(status.is_success());
    let (status, _) = app
        .cursor("INSERT {_key: 'carol', on_call: true} INTO doctors")
        .await;
    assert!(status.is_success());

    assert_eq!(app.commit(&tx).await, StatusCode::OK);
}

#[tokio::test]
async fn a_document_read_by_key_that_changed_fails_the_commit() {
    let app = App::new().await;
    let tx = app.begin("serializable").await;
    let read = "FOR d IN doctors FILTER d._key == 'alice' RETURN d.shifts";
    assert_eq!(app.rows(&tx, read).await, json!([0]));
    app.rows(&tx, "INSERT {seen: 0} INTO log RETURN 1").await;

    let (status, _) = app
        .cursor("UPDATE 'alice' WITH {shifts: 5} IN doctors")
        .await;
    assert!(status.is_success());

    assert_eq!(app.commit(&tx).await, StatusCode::CONFLICT);
    let (_, log) = app.cursor("FOR l IN log RETURN l").await;
    assert_eq!(log["result"], json!([]), "nothing of it was written");
}

/// Reading it again is refused at once: the transaction cannot commit any
/// more, and must not go on with two versions of one document.
#[tokio::test]
async fn a_document_read_twice_is_the_same_or_a_conflict() {
    let app = App::new().await;
    let tx = app.begin("repeatable_read").await;
    let read = "FOR d IN doctors FILTER d._key == 'alice' RETURN d.shifts";
    assert_eq!(app.rows(&tx, read).await, json!([0]));
    assert_eq!(app.rows(&tx, read).await, json!([0]));

    app.cursor("UPDATE 'alice' WITH {shifts: 5} IN doctors")
        .await;

    let (status, out) = app.query(&tx, read).await;
    assert_eq!(status, StatusCode::CONFLICT, "{out}");
    assert_eq!(app.commit(&tx).await, StatusCode::CONFLICT);
}

/// Read in one statement, update in the next: the update is computed by the
/// client from the first read, so a write in between must not be overwritten.
#[tokio::test]
async fn read_then_update_in_two_statements_is_not_a_lost_update() {
    let app = App::new().await;
    let tx = app.begin("serializable").await;
    let read = "FOR d IN doctors FILTER d._key == 'alice' RETURN d.shifts";
    assert_eq!(app.rows(&tx, read).await, json!([0]));

    app.cursor("UPDATE 'alice' WITH {shifts: 5} IN doctors")
        .await;

    // 0 + 1, from the stale read.
    let (status, _) = app
        .query(&tx, "UPDATE 'alice' WITH {shifts: 1} IN doctors")
        .await;
    let committed = status == StatusCode::OK && app.commit(&tx).await == StatusCode::OK;
    assert!(!committed, "the stale update went through");
    let (_, out) = app.cursor("RETURN DOCUMENT('doctors/alice').shifts").await;
    assert_eq!(out["result"], json!([5]));
}

/// A key read as absent is a read too.
#[tokio::test]
async fn a_document_read_as_absent_that_appeared_fails_the_commit() {
    for (level, expected) in [
        ("repeatable_read", "RepeatableRead"),
        ("serializable", "Serializable"),
    ] {
        for field in ["isolationLevel", "isolation_level", "isolation"] {
            let app = App::new().await;
            let (status, out) = app
                .call(
                    "POST",
                    &format!("/_api/database/{DB}/transaction/begin"),
                    json!({(field):level}),
                )
                .await;
            assert!(status.is_success(), "{out}");
            assert_eq!(out["isolationLevel"], expected);
            let tx = out["id"].as_str().unwrap().to_string();
            let read = "FOR d IN doctors FILTER d._key == 'dave' RETURN d";
            assert_eq!(app.rows(&tx, read).await, json!([]));
            app.rows(&tx, "INSERT {no: 'dave'} INTO log RETURN 1").await;

            let (status, _) = app.cursor("INSERT {_key: 'dave'} INTO doctors").await;
            assert!(status.is_success());

            let (status, body) = app
                .call(
                    "POST",
                    &format!("/_api/database/{DB}/transaction/{tx}/commit"),
                    json!({}),
                )
                .await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(body["commitOutcome"], "rejected");
            assert_eq!(body["localCommitted"], false);
        }
    }
}

#[tokio::test]
async fn isolation_only_defaults_for_an_absent_option() {
    let app = App::new().await;
    let url = format!("/_api/database/{DB}/transaction/begin");
    let (status, out) = app.call("POST", &url, json!({})).await;
    assert!(status.is_success());
    assert_eq!(out["isolationLevel"], "ReadCommitted");
    for body in [
        json!({"isolation_level":"unknown"}),
        json!({"isolation_level":null}),
        json!({"isolationLevel":false}),
        json!({"isolationLevell":"serializable"}),
        json!({"isolationLevel":"serializable","isolation_level":"read_committed"}),
    ] {
        let (status, _) = app.call("POST", &url, body.clone()).await;
        assert!(status.is_client_error(), "{body}: {status}");
    }
}

/// Soli up to 3.5.0 names the database in the body too. Since 3.8.0 every
/// `transaction` of an application on such a version was refused.
#[tokio::test]
async fn a_begin_may_name_the_database_of_its_url() {
    let app = App::new().await;
    let url = format!("/_api/database/{DB}/transaction/begin");
    let body = json!({"database": DB, "isolationLevel": "serializable"});
    let (status, out) = app.call("POST", &url, body).await;
    assert!(status.is_success(), "{out}");
    assert_eq!(out["isolationLevel"], "Serializable");
    for other in [json!("another"), json!(""), json!(1)] {
        let body = json!({"database": other, "isolationLevel": "serializable"});
        let (status, out) = app.call("POST", &url, body).await;
        assert!(status.is_client_error(), "{other}: {status} {out}");
    }
}

/// A document that appears in a range the transaction read (a phantom).
#[tokio::test]
async fn a_phantom_fails_the_commit_at_serializable() {
    let app = App::new().await;
    let tx = app.begin("serializable").await;
    let rows = app
        .rows(
            &tx,
            "LET n = LENGTH(FOR d IN doctors FILTER d.on_call == true RETURN 1) \
             INSERT {on_call: n} INTO log RETURN n",
        )
        .await;
    assert_eq!(rows, json!([2]));

    let (status, _) = app
        .cursor("INSERT {_key: 'carol', on_call: true} INTO doctors")
        .await;
    assert!(status.is_success());

    assert_eq!(app.commit(&tx).await, StatusCode::CONFLICT);
}

/// Nothing changed under it: a transaction that read by range commits, and
/// so does one that only read.
#[tokio::test]
async fn an_undisturbed_transaction_commits() {
    let app = App::new().await;
    let tx = app.begin("serializable").await;
    assert_eq!(app.rows(&tx, &leave_if_covered("alice")).await, json!([1]));
    assert_eq!(app.commit(&tx).await, StatusCode::OK);
    assert_eq!(app.on_call().await, vec!["bob"]);

    let reader = app.begin("serializable").await;
    app.rows(&reader, "FOR d IN doctors RETURN d._key").await;
    assert_eq!(app.commit(&reader).await, StatusCode::OK);
}

/// A transaction's own writes do not count against its reads.
#[tokio::test]
async fn a_transaction_does_not_conflict_with_itself() {
    let app = App::new().await;
    let tx = app.begin("serializable").await;
    app.rows(&tx, "FOR d IN doctors RETURN d._key").await;
    app.rows(
        &tx,
        "FOR d IN doctors UPDATE d WITH {shifts: d.shifts + 1} IN doctors RETURN 1",
    )
    .await;
    app.rows(
        &tx,
        "INSERT {_key: 'erin', on_call: false} INTO doctors RETURN 1",
    )
    .await;
    assert_eq!(app.commit(&tx).await, StatusCode::OK);
}

/// At every level, a query reads by key what its transaction staged: an
/// update, an insert, and a delete (which reads as missing).
#[tokio::test]
async fn a_query_reads_its_transactions_own_writes_by_key() {
    for level in ["read_committed", "serializable"] {
        let app = App::new().await;
        let tx = app.begin(level).await;
        let bump =
            "FOR d IN doctors FILTER d._key == 'alice' UPDATE d WITH {shifts: d.shifts + 1} IN doctors RETURN NEW.shifts";
        assert_eq!(app.rows(&tx, bump).await, json!([1]), "{level}");
        assert_eq!(
            app.rows(
                &tx,
                "FOR d IN doctors FILTER d._key == 'alice' RETURN d.shifts"
            )
            .await,
            json!([1]),
            "{level}"
        );
        // Computed from the staged value, not from the stored one.
        assert_eq!(app.rows(&tx, bump).await, json!([2]), "{level}");

        app.rows(
            &tx,
            "INSERT {_key: 'frank', shifts: 9} INTO doctors RETURN 1",
        )
        .await;
        assert_eq!(
            app.rows(
                &tx,
                "FOR d IN doctors FILTER d._key == 'frank' RETURN d.shifts"
            )
            .await,
            json!([9]),
            "{level}"
        );

        app.rows(&tx, "REMOVE 'bob' IN doctors RETURN 1").await;
        assert_eq!(
            app.rows(&tx, "FOR d IN doctors FILTER d._key == 'bob' RETURN d._key")
                .await,
            json!([]),
            "{level}"
        );

        assert_eq!(app.commit(&tx).await, StatusCode::OK, "{level}");
        let (_, out) = app
            .cursor("FOR d IN doctors SORT d._key RETURN [d._key, d.shifts]")
            .await;
        assert_eq!(
            out["result"],
            json!([["alice", 2], ["frank", 9]]),
            "{level}"
        );
    }
}

/// Run `workers` tasks, each trying `rounds` transactions at `level`:
/// `query(worker)` then commit. Returns how many committed.
async fn hammer(
    app: &Arc<App>,
    level: &'static str,
    workers: usize,
    rounds: usize,
    query: fn(usize) -> &'static str,
) -> usize {
    hammer_reporting(app, level, workers, rounds, query).await.0
}

/// [`hammer`], with the first refusal it met (which step, status and body):
/// a test that expects none says why there was one.
async fn hammer_reporting(
    app: &Arc<App>,
    level: &'static str,
    workers: usize,
    rounds: usize,
    query: fn(usize) -> &'static str,
) -> (usize, Option<String>) {
    let mut tasks = Vec::new();
    for worker in 0..workers {
        let app = Arc::clone(app);
        tasks.push(tokio::spawn(async move {
            let (mut committed, mut refusal) = (0, None);
            for _ in 0..rounds {
                let tx = app.begin(level).await;
                let (status, out) = app.query(&tx, query(worker)).await;
                if status != StatusCode::OK {
                    refusal.get_or_insert(format!("query: {status} {out}"));
                    continue;
                }
                let status = app.commit(&tx).await;
                if status == StatusCode::OK {
                    committed += 1;
                } else {
                    refusal.get_or_insert(format!("commit: {status}"));
                }
            }
            (committed, refusal)
        }));
    }
    let (mut committed, mut refusal) = (0, None);
    for task in tasks {
        let (count, refused) = task.await.unwrap();
        committed += count;
        refusal = refusal.or(refused);
    }
    (committed, refusal)
}

/// Concurrent transactions that each count a collection (a range read) and
/// insert the count into it. Run one after another, every committed one
/// sees a different count; two that commit the same count both read the
/// collection before either wrote it.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_counts_of_a_collection_are_all_different_at_serializable() {
    let app = Arc::new(App::new().await);
    let committed = hammer(&app, "serializable", 8, 60, |_| {
        "LET n = LENGTH(FOR l IN log RETURN 1) INSERT {seq: n} INTO log RETURN n"
    })
    .await;
    assert!(committed > 0, "nothing committed");

    let (_, out) = app.cursor("FOR l IN log SORT l.seq RETURN l.seq").await;
    let seqs: Vec<u64> = out["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect();
    let expected: Vec<u64> = (0..committed as u64).collect();
    assert_eq!(seqs, expected, "{committed} committed");
}

/// Two kinds of transactions across two collections: one counts `log` and
/// inserts into `doctors`, the other counts `doctors` and inserts into
/// `log`. In any serial order, a row's count is the number of rows of the
/// other kind before it; replaying the rows must never find one of each
/// kind that both saw the state before the other (write skew).
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_cross_collection_counts_have_a_serial_order_at_serializable() {
    let app = Arc::new(App::new().await);
    let (status, _) = app.cursor("FOR d IN doctors REMOVE d IN doctors").await;
    assert!(status.is_success());
    let committed = hammer(&app, "serializable", 8, 60, |worker| {
        if worker % 2 == 0 {
            "LET n = LENGTH(FOR l IN log RETURN 1) INSERT {saw: n} INTO doctors RETURN n"
        } else {
            "LET n = LENGTH(FOR d IN doctors RETURN 1) INSERT {saw: n} INTO log RETURN n"
        }
    })
    .await;
    assert!(committed > 0, "nothing committed");

    let saw = |collection: &'static str| {
        let app = Arc::clone(&app);
        async move {
            let (_, out) = app
                .cursor(&format!("FOR x IN {collection} SORT x.saw RETURN x.saw"))
                .await;
            out["result"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_u64().unwrap() as usize)
                .collect::<Vec<_>>()
        }
    };
    // A row of `doctors` saw a number of `log` rows, and the reverse.
    let (doctors, log) = (saw("doctors").await, saw("log").await);
    assert_eq!(doctors.len() + log.len(), committed);
    let (mut d, mut l) = (0, 0);
    while d < doctors.len() || l < log.len() {
        let doctor_next = d < doctors.len() && doctors[d] == l;
        let log_next = l < log.len() && log[l] == d;
        assert!(
            doctor_next != log_next,
            "no serial order after {d} doctors and {l} log rows: doctors saw {doctors:?}, log saw {log:?}"
        );
        if doctor_next {
            d += 1;
        } else {
            l += 1;
        }
    }
}

/// At `read_committed`, an `UPDATE` in a transaction waits for the lock
/// another transaction holds on its document, then is evaluated again on
/// what that transaction committed: no refusal, and no lost update.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_waits_for_the_lock_and_builds_on_what_was_committed() {
    let app = Arc::new(App::new().await);
    let bump = "FOR d IN doctors FILTER d._key == 'alice' \
                UPDATE d WITH {shifts: d.shifts + 1} IN doctors RETURN NEW.shifts";
    let first = app.begin("read_committed").await;
    assert_eq!(app.rows(&first, bump).await, json!([1]));

    // The second transaction's statement blocks on alice's lock.
    let second = app.begin("read_committed").await;
    let waiting = {
        let (app, second) = (Arc::clone(&app), second.clone());
        tokio::spawn(async move { app.query(&second, bump).await })
    };
    // Whether a statement is still waiting is an absence: it cannot be waited for, only given time (card #1174).
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!waiting.is_finished(), "it did not wait for the lock");

    assert_eq!(app.commit(&first).await, StatusCode::OK);
    let (status, out) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["result"], json!([2]), "computed from the committed 1");
    assert_eq!(app.commit(&second).await, StatusCode::OK);
    let (_, out) = app.cursor("RETURN DOCUMENT('doctors/alice').shifts").await;
    assert_eq!(out["result"], json!([2]));
}

/// At `serializable` the same update does not wait: once the first
/// transaction commits, what the second read is stale, and it would be
/// refused anyway. It is refused at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn at_serializable_the_update_is_refused_without_waiting() {
    let app = Arc::new(App::new().await);
    let bump = "FOR d IN doctors FILTER d._key == 'alice' \
                UPDATE d WITH {shifts: d.shifts + 1} IN doctors RETURN NEW.shifts";
    let first = app.begin("serializable").await;
    assert_eq!(app.rows(&first, bump).await, json!([1]));
    let second = app.begin("serializable").await;
    let started = std::time::Instant::now();
    let (status, out) = app.query(&second, bump).await;
    assert_eq!(status, StatusCode::CONFLICT, "{out}");
    assert!(started.elapsed() < std::time::Duration::from_millis(250));
    assert_eq!(app.commit(&first).await, StatusCode::OK);
}

/// A filter that no longer holds on the committed document leaves the row
/// alone: two transactions cannot both take the last shift.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_row_that_no_longer_passes_its_filter_is_not_written() {
    let app = Arc::new(App::new().await);
    let take = "FOR d IN doctors FILTER d._key == 'alice' FILTER d.on_call == true \
                UPDATE d WITH {on_call: false} IN doctors RETURN 1";
    let first = app.begin("read_committed").await;
    assert_eq!(app.rows(&first, take).await, json!([1]));
    let second = app.begin("read_committed").await;
    let waiting = {
        let (app, second) = (Arc::clone(&app), second.clone());
        tokio::spawn(async move { app.query(&second, take).await })
    };
    // Whether a statement is still waiting is an absence: it cannot be waited for, only given time (card #1174).
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(app.commit(&first).await, StatusCode::OK);
    let (status, out) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["result"], json!([]), "alice was already off call");
    assert_eq!(app.commit(&second).await, StatusCode::OK);
}

/// Many transactions incrementing one document: every one commits (none
/// is refused for a lock, they wait), and none of the increments is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_increments_all_commit_and_none_is_lost() {
    let app = Arc::new(App::new().await);
    let (committed, refusal) = hammer_reporting(&app, "read_committed", 8, 40, |_| {
        "FOR d IN doctors FILTER d._key == 'bob' \
         UPDATE d WITH {shifts: d.shifts + 1} IN doctors RETURN 1"
    })
    .await;
    assert_eq!(committed, 8 * 40, "a transaction was refused: {refusal:?}");
    let (_, out) = app.cursor("RETURN DOCUMENT('doctors/bob').shifts").await;
    assert_eq!(out["result"], json!([committed]));
}

// ── A transaction reads its own writes (card #847) ──────────────────────────

/// `doctors` with an index on `ward`, and four more doctors in two wards.
async fn wards(app: &App) {
    let (status, out) = app
        .call(
            "POST",
            &format!("/_api/database/{DB}/index/doctors"),
            json!({"name": "by_ward", "fields": ["ward"], "type": "persistent"}),
        )
        .await;
    assert!(status.is_success(), "index: {out}");
    let (_, out) = app
        .call(
            "POST",
            &format!("/_api/database/{DB}/explain"),
            json!({"query": "FOR d IN doctors FILTER d.ward == 'a' RETURN d"}),
        )
        .await;
    assert!(
        out.to_string().contains("by_ward"),
        "the index is not used: {out}"
    );
    let (status, out) = app
        .cursor(
            "FOR d IN [{_key: 'carl', ward: 'a', shifts: 1}, {_key: 'dora', ward: 'a', shifts: 2},
                       {_key: 'emil', ward: 'b', shifts: 3}, {_key: 'fay', ward: 'b', shifts: 4}]
               INSERT d INTO doctors",
        )
        .await;
    assert!(status.is_success(), "seeding wards: {out}");
}

/// After an insert, an update and a delete in a transaction, every way of
/// reading the collection in that transaction answers as if they were
/// stored: a scan, a FILTER an index serves, a sorted page, a count, a
/// COLLECT, a join and a subquery. Outside the transaction nothing has
/// changed, and after the commit both agree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transaction_reads_its_own_writes_by_scan_and_by_index() {
    for level in ["read_committed", "repeatable_read", "serializable"] {
        let app = App::new().await;
        wards(&app).await;
        let (status, out) = app
            .call(
                "POST",
                &format!("/_api/database/{DB}/index/doctors"),
                json!({"name":"by_shift","type":"persistent","fields":["shifts"]}),
            )
            .await;
        assert!(status.is_success(), "index: {out}");
        let reads: [(&str, Value, Value); 16] = [
            (
                "FOR d IN doctors SORT d.shifts LIMIT 2,2 RETURN [d.shifts,FULL_COUNT()]",
                json!([[1,6],[2,6]]),
                json!([[2,6],[4,6]]),
            ),
            // By key: read by key, not by a scan of the collection, and
            // still what the transaction staged (card #861).
            (
                "FOR d IN doctors FILTER d._key == 'emil' RETURN [d.ward, d.shifts]",
                json!([["b", 3]]),
                json!([["a", 30]]),
            ),
            (
                "FOR d IN doctors FILTER d._key == 'carl' RETURN d._key",
                json!(["carl"]),
                json!([]),
            ),
            (
                "FOR d IN doctors FILTER d._key IN ['carl', 'gus', 'dora'] SORT d._key RETURN d._key",
                json!(["carl", "dora"]),
                json!(["dora", "gus"]),
            ),
            (
                "FOR d IN doctors FILTER d._id == 'iso:doctors/gus' RETURN d.shifts",
                json!([]),
                json!([9]),
            ),
            (
                "FOR d IN doctors FILTER d._id IN ['iso:doctors/emil', 'iso:doctors/carl'] RETURN d.shifts",
                json!([3, 1]),
                json!([30]),
            ),
            (
                "FOR d IN doctors FILTER d._key == 'emil' FILTER d.shifts > 5 RETURN d._key",
                json!([]),
                json!(["emil"]),
            ),
            (
                "FOR d IN doctors FILTER d.ward == 'a' SORT d._key RETURN d._key",
                json!(["carl", "dora"]),
                json!(["dora", "emil", "gus"]),
            ),
            (
                "FOR d IN doctors FILTER d.ward == 'b' RETURN d._key",
                json!(["emil", "fay"]),
                json!(["fay"]),
            ),
            (
                "FOR d IN doctors FILTER d.ward != null SORT d.shifts DESC LIMIT 2 RETURN [d._key, d.shifts]",
                json!([["fay", 4], ["emil", 3]]),
                json!([["emil", 30], ["gus", 9]]),
            ),
            (
                "FOR d IN doctors SORT d.shifts DESC LIMIT 1 RETURN d._key",
                json!(["fay"]),
                json!(["emil"]),
            ),
            (
                "FOR d IN doctors FILTER d.ward == 'a' COLLECT WITH COUNT INTO n RETURN n",
                json!([2]),
                json!([3]),
            ),
            (
                "RETURN LENGTH(FOR d IN doctors FILTER d.ward == 'a' RETURN 1)",
                json!([2]),
                json!([3]),
            ),
            (
                "FOR d IN doctors FILTER d.ward != null COLLECT w = d.ward AGGREGATE s = SUM(d.shifts) SORT w RETURN [w, s]",
                json!([["a", 3], ["b", 7]]),
                json!([["a", 41], ["b", 4]]),
            ),
            (
                "RETURN COLLECTION_COUNT('doctors')",
                json!([6]),
                json!([6]),
            ),
            (
                "FOR k IN ['carl', 'emil', 'gus'] LET hit = (FOR d IN doctors FILTER d._key == k RETURN d.ward) RETURN hit",
                json!([["a"], ["b"], []]),
                json!([[], ["a"], ["a"]]),
            ),
        ];

        let tx = app.begin(level).await;
        app.rows(
            &tx,
            "INSERT {_key: 'gus', ward: 'a', shifts: 9} INTO doctors",
        )
        .await;
        app.rows(
            &tx,
            "FOR d IN doctors FILTER d._key == 'emil' UPDATE d WITH {ward: 'a', shifts: 30} IN doctors",
        )
        .await;
        let page = "FOR d IN doctors SORT d.shifts LIMIT 6,1 RETURN [d.shifts,FULL_COUNT()]";
        assert_eq!(app.rows(&tx, page).await, json!([[30, 7]]));
        app.rows(&tx, "REMOVE 'carl' IN doctors").await;

        for (query, before, after) in &reads {
            assert_eq!(
                &app.rows(&tx, query).await,
                after,
                "{level}, in the transaction: {query}"
            );
            let (_, out) = app.cursor(query).await;
            assert_eq!(&out["result"], before, "{level}, outside it: {query}");
        }
        assert_eq!(app.commit(&tx).await, StatusCode::OK, "{level}");
        for (query, _, after) in &reads {
            let (_, out) = app.cursor(query).await;
            assert_eq!(&out["result"], after, "{level}, committed: {query}");
        }
    }
}

/// A statement that reads by index what the transaction wrote, then writes
/// from it: the update finds the inserted document, and a second
/// transaction-local delete is not seen again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_in_a_transaction_follows_its_earlier_writes() {
    let app = App::new().await;
    wards(&app).await;
    let tx = app.begin("read_committed").await;
    app.rows(
        &tx,
        "INSERT {_key: 'gus', ward: 'c', shifts: 0} INTO doctors",
    )
    .await;
    assert_eq!(
        app.rows(
            &tx,
            "FOR d IN doctors FILTER d.ward == 'c' UPDATE d WITH {shifts: d.shifts + 5} IN doctors RETURN NEW.shifts",
        )
        .await,
        json!([5])
    );
    app.rows(
        &tx,
        "FOR d IN doctors FILTER d.ward == 'b' REMOVE d IN doctors",
    )
    .await;
    assert_eq!(
        app.rows(
            &tx,
            "FOR d IN doctors FILTER d.ward == 'b' REMOVE d IN doctors RETURN OLD._key"
        )
        .await,
        json!([])
    );
    assert_eq!(app.commit(&tx).await, StatusCode::OK);
    let (_, out) = app
        .cursor("FOR d IN doctors FILTER d.ward != null SORT d._key RETURN [d._key, d.shifts]")
        .await;
    assert_eq!(out["result"], json!([["carl", 1], ["dora", 2], ["gus", 5]]));
}

/// Card #894: a transaction that tracks its reads may read a columnar
/// collection, and its commit is refused when the collection was written
/// meanwhile, as for a document collection read by range. The read used
/// to be refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_columnar_collection_read_in_a_transaction_is_checked_at_commit() {
    let app = App::new().await;
    let (status, out) = app
        .call(
            "POST",
            &format!("/_api/database/{DB}/columnar"),
            json!({"name": "metrics", "columns": [
                {"name": "host", "type": "string"}, {"name": "v", "type": "int64"}]}),
        )
        .await;
    assert!(status.is_success(), "{out}");
    let insert = |from: i64| {
        let rows: Vec<Value> = (from..from + 10)
            .map(|i| json!({"host": format!("h{}", i % 3), "v": i}))
            .collect();
        json!({ "rows": rows })
    };
    let insert_url = format!("/_api/database/{DB}/columnar/metrics/insert");
    let (status, out) = app.call("POST", &insert_url, insert(0)).await;
    assert!(status.is_success(), "{out}");

    // The three ways SDBQL reads one: rows, an aggregate folded from the
    // arrays, a count.
    let reads = [
        "FOR r IN metrics FILTER r.host == 'h1' RETURN r.v",
        "FOR r IN metrics COLLECT h = r.host AGGREGATE s = SUM(r.v) RETURN [h, s]",
        "FOR r IN metrics COLLECT AGGREGATE s = SUM(r.v) RETURN s",
        "RETURN LENGTH(FOR r IN metrics FILTER r.v >= 0 RETURN 1)",
    ];
    for level in ["repeatable_read", "serializable"] {
        for read in reads {
            // Undisturbed: it reads, writes a document, and commits.
            let tx = app.begin(level).await;
            let rows = app.rows(&tx, read).await;
            assert!(!rows.as_array().unwrap().is_empty(), "{read}");
            app.rows(&tx, "INSERT {seen: true} INTO log RETURN 1").await;
            assert_eq!(app.commit(&tx).await, StatusCode::OK, "{level}: {read}");

            // Rows inserted after its read: the commit is refused.
            let tx = app.begin(level).await;
            app.rows(&tx, read).await;
            app.rows(&tx, "INSERT {seen: true} INTO log RETURN 1").await;
            let (status, out) = app.call("POST", &insert_url, insert(100)).await;
            assert!(status.is_success(), "{out}");
            assert_eq!(
                app.commit(&tx).await,
                StatusCode::CONFLICT,
                "{level}: {read}"
            );
        }
    }

    // At read_committed nothing is tracked and nothing is refused.
    let tx = app.begin("read_committed").await;
    app.rows(&tx, reads[0]).await;
    app.call("POST", &insert_url, insert(500)).await;
    assert_eq!(app.commit(&tx).await, StatusCode::OK);
}

#[tokio::test]
async fn document_reads_validate_revisions_and_absences_against_plain_writes() {
    for level in ["read_committed", "repeatable_read", "serializable"] {
        for missing in [false, true] {
            let app = App::new().await;
            let tx = app.begin(level).await;
            let key = if missing { "new" } else { "alice" };
            let (status, _) = app
                .call(
                    "GET",
                    &format!("/_api/database/{DB}/transaction/{tx}/document/doctors/{key}"),
                    Value::Null,
                )
                .await;
            assert_eq!(
                status,
                if missing {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::OK
                }
            );
            let (status, out) = if missing {
                app.call(
                    "POST",
                    &format!("/_api/database/{DB}/document/doctors"),
                    json!({"_key":key}),
                )
                .await
            } else {
                app.call(
                    "PUT",
                    &format!("/_api/database/{DB}/document/doctors/{key}"),
                    json!({"shifts":1}),
                )
                .await
            };
            assert!(status.is_success(), "{out}");
            app.rows(&tx, "INSERT {_key:'derived'} INTO log").await;
            let tracked = level != "read_committed";
            assert_eq!(
                app.commit(&tx).await,
                if tracked {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::OK
                }
            );
            let (status, _) = app
                .call(
                    "GET",
                    &format!("/_api/database/{DB}/document/log/derived"),
                    Value::Null,
                )
                .await;
            assert_eq!(
                status,
                if tracked {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::OK
                }
            );
        }
    }
}

#[tokio::test]
async fn lost_commit_reply_can_be_reconciled_by_operation_key() {
    let app = App::new().await;
    let tx = app.begin("serializable").await;
    app.rows(&tx, "INSERT {_key:'op-1'} INTO log RETURN 1")
        .await;
    app.rows(&tx, "FOR d IN doctors FILTER d._key == 'alice' UPDATE d WITH {shifts:d.shifts+1} IN doctors RETURN 1").await;
    let url = format!("/_api/database/{DB}/transaction/{tx}/commit");
    let (status, reply) = app.call("POST", &url, json!({})).await;
    assert!(status.is_success(), "{reply}");
    assert_eq!(reply["commitOutcome"], "confirmed");
    assert_eq!(reply["localCommitted"], true);
    let (status, again) = app.call("POST", &url, json!({})).await;
    assert!(!status.is_success());
    assert_eq!(again["commitOutcome"], "unknown", "{again}");
    assert!(again["localCommitted"].is_null());
    let (_, out) = app
        .cursor("RETURN [DOCUMENT('log/op-1')._key,DOCUMENT('doctors/alice').shifts]")
        .await;
    assert_eq!(out["result"], json!([["op-1", 1]]));
}
