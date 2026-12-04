//! The queries running now, over HTTP (`/cursor`) and the driver, so an
//! operator can list them and stop one (card #1228).
//!
//! A query is registered by the request that runs it, with the flag its
//! executor checks with its deadline (`QueryExecutor::with_cancel`). The
//! [`RunningQuery`] guard the request holds raises that flag and forgets
//! the query when it drops: when the query ends, and also when the client
//! goes away and the request is dropped with it. A kill raises the flag
//! of a read; a write runs to its end, as it does when its client leaves.

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// The text kept of a query, in characters.
const TEXT_KEPT: usize = 1_024;

struct Entry {
    database: String,
    query: String,
    user: String,
    /// `http` or `driver`.
    via: &'static str,
    mutates: bool,
    started: std::time::Instant,
    started_at: String,
    flag: Arc<AtomicBool>,
}

static RUNNING: Lazy<Mutex<HashMap<u64, Entry>>> = Lazy::new(|| Mutex::new(HashMap::new()));
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A registered query: raises its flag and forgets it when dropped.
pub struct RunningQuery {
    id: u64,
    flag: Arc<AtomicBool>,
}

impl RunningQuery {
    /// The flag the query's executor checks: raised by a kill, or when
    /// this guard drops.
    pub fn flag(&self) -> Arc<AtomicBool> {
        self.flag.clone()
    }

    pub fn id(&self) -> u64 {
        self.id
    }
}

impl Drop for RunningQuery {
    fn drop(&mut self) {
        self.flag.store(true, Ordering::Relaxed);
        RUNNING.lock().remove(&self.id);
    }
}

/// Register a query that starts now.
pub fn register(
    database: &str,
    query: &str,
    user: &str,
    via: &'static str,
    mutates: bool,
) -> RunningQuery {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let flag = Arc::new(AtomicBool::new(false));
    RUNNING.lock().insert(
        id,
        Entry {
            database: database.to_string(),
            query: query.chars().take(TEXT_KEPT).collect(),
            user: user.to_string(),
            via,
            mutates,
            started: std::time::Instant::now(),
            started_at: chrono::Utc::now().to_rfc3339(),
            flag: flag.clone(),
        },
    );
    RunningQuery { id, flag }
}

/// The queries running on `database`, longest running first.
pub fn list(database: &str) -> Vec<serde_json::Value> {
    let running = RUNNING.lock();
    let mut found: Vec<(&u64, &Entry)> = running
        .iter()
        .filter(|(_, entry)| entry.database == database)
        .collect();
    found.sort_by_key(|(id, entry)| (entry.started, **id));
    found
        .into_iter()
        .map(|(id, entry)| {
            serde_json::json!({
                "id": id.to_string(),
                "query": entry.query,
                "user": entry.user,
                "via": entry.via,
                "mutates": entry.mutates,
                "started": entry.started_at,
                "runTime": entry.started.elapsed().as_secs_f64(),
                "killed": entry.flag.load(Ordering::Relaxed),
            })
        })
        .collect()
}

/// Why a query was not stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum NotKilled {
    /// No query of that id runs on that database (it may have ended).
    NotFound,
    /// A write runs to its end.
    Write,
}

/// Stop the read `id` running on `database`: its executor stops at its
/// next check, and its request answers with the cancellation.
pub fn kill(database: &str, id: u64) -> Result<(), NotKilled> {
    let running = RUNNING.lock();
    let entry = running
        .get(&id)
        .filter(|entry| entry.database == database)
        .ok_or(NotKilled::NotFound)?;
    if entry.mutates {
        return Err(NotKilled::Write);
    }
    entry.flag.store(true, Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_is_listed_while_it_runs_and_a_read_can_be_killed() {
        let db = "running_queries_test";
        let read = register(db, "FOR d IN c RETURN d", "alice", "http", false);
        let write = register(
            db,
            "FOR d IN c UPDATE d WITH {} IN c",
            "bob",
            "driver",
            true,
        );
        let listed = list(db);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["id"], read.id().to_string());
        assert_eq!(listed[0]["user"], "alice");
        assert_eq!(listed[1]["via"], "driver");
        assert_eq!(listed[1]["mutates"], true);
        assert!(list("another").is_empty());

        assert_eq!(kill("another", read.id()), Err(NotKilled::NotFound));
        assert_eq!(kill(db, write.id()), Err(NotKilled::Write));
        assert!(!write.flag().load(Ordering::Relaxed));
        let flag = read.flag();
        assert_eq!(kill(db, read.id()), Ok(()));
        assert!(flag.load(Ordering::Relaxed));
        assert_eq!(list(db)[0]["killed"], true);

        let id = read.id();
        drop(read);
        assert_eq!(kill(db, id), Err(NotKilled::NotFound));
        let write_flag = write.flag();
        drop(write);
        assert!(
            write_flag.load(Ordering::Relaxed),
            "dropped, the flag is raised"
        );
        assert!(list(db).is_empty());
    }

    #[test]
    fn the_text_kept_is_bounded() {
        let long = "x".repeat(5_000);
        let q = register("running_queries_bound", &long, "u", "http", false);
        assert_eq!(
            list("running_queries_bound")[0]["query"]
                .as_str()
                .unwrap()
                .len(),
            TEXT_KEPT
        );
        drop(q);
    }
}
