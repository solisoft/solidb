//! `FILTER … SORT … LIMIT` through a compound index whose order is not the
//! SORT's (`index_top_k`): the matches are streamed and only the rows the
//! LIMIT can keep are held.
//!
//! The case that brought it: the claim query of a job queue, `state IN
//! [...] AND run_at <= now SORT priority DESC, run_at ASC LIMIT 4` over an
//! index `[state, run_at, priority]`. With a few hundred thousand failed
//! jobs every poll read them all into memory, and a worker polling every
//! couple of seconds stacked those reads until the server was killed.

use serde_json::{json, Value};
use solidb::sdbql::{parse, BindVars, QueryExecutor};
use solidb::storage::{IndexType, StorageEngine};
use tempfile::TempDir;

const DB: &str = "topk";
const JOBS: usize = 2000;

const CLAIM: &str = "FOR doc IN jobs OPTIONS { indexHint: \"idx_jobs_claim\" } \
    FILTER doc.state IN [\"pending\", \"scheduled\", \"failed\"] AND doc.run_at <= \"2026-12-09T00:30:00Z\" \
    SORT doc.priority DESC, doc.run_at ASC LIMIT 4 RETURN doc._key";

fn engine() -> (StorageEngine, TempDir) {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.create_database(DB.to_string()).unwrap();
    let db = engine.get_database(DB).unwrap();
    db.create_collection("jobs".to_string(), None).unwrap();
    let jobs = db.get_collection("jobs").unwrap();
    let states = ["pending", "scheduled", "failed", "done", "running"];
    let docs: Vec<Value> = (0..JOBS)
        .map(|i| {
            json!({
                "_key": format!("j{i:05}"),
                "state": states[i % states.len()],
                // Minutes 00..59 of the hour: half of them are due.
                "run_at": format!("2026-12-09T00:{:02}:00Z", (i * 7) % 60),
                // Few distinct priorities: plenty of ties for the run_at
                // and the read order to break.
                "priority": (i * 13) % 4,
                "note": i,
            })
        })
        .collect();
    jobs.insert_batch(docs).unwrap();
    jobs.create_index(
        "idx_jobs_claim".to_string(),
        vec!["state".into(), "run_at".into(), "priority".into()],
        IndexType::Persistent,
        false,
    )
    .unwrap();
    (engine, tmp)
}

fn run(engine: &StorageEngine, q: &str, ceiling: Option<usize>) -> Result<Vec<Value>, String> {
    let query = parse(q).map_err(|e| format!("parse: {e}"))?;
    let exec = QueryExecutor::with_database_and_bind_vars(engine, DB.to_string(), BindVars::new());
    let exec = match ceiling {
        Some(rows) => exec.with_max_intermediate_rows(rows),
        None => exec,
    };
    exec.execute(&query).map_err(|e| e.to_string())
}

/// The rows `q` (which ends in `LIMIT <limit>`) returns, as the full sort
/// of the same index read gives them: the query without its LIMIT, sliced.
fn expected(
    engine: &StorageEngine,
    q: &str,
    limit: &str,
    offset: usize,
    count: usize,
) -> Vec<Value> {
    let unlimited = q.replace(limit, "");
    assert_ne!(unlimited, q, "{limit} not in {q}");
    let all = run(engine, &unlimited, None).unwrap();
    all.into_iter().skip(offset).take(count).collect()
}

#[test]
fn a_claim_query_holds_only_what_its_limit_keeps() {
    let (engine, _tmp) = engine();
    // 1200 jobs are due in the three states; a ceiling of 100 rows used to
    // fail the query, which read all of them before sorting.
    let got = run(&engine, CLAIM, Some(100)).unwrap();
    let want = expected(&engine, CLAIM, "LIMIT 4", 0, 4);
    assert_eq!(got.len(), 4);
    assert_eq!(got, want);

    // The same without the hint: the planner picks the compound read.
    let plain = CLAIM.replace(" OPTIONS { indexHint: \"idx_jobs_claim\" }", "");
    assert_ne!(plain, CLAIM);
    let got = run(&engine, &plain, Some(100)).unwrap();
    assert_eq!(got, expected(&engine, &plain, "LIMIT 4", 0, 4));
}

#[test]
fn offsets_ties_and_every_direction_match_the_full_sort() {
    let (engine, _tmp) = engine();
    let filter = "FOR d IN jobs FILTER d.state IN [\"failed\", \"pending\"] AND d.run_at >= \"2026-12-09T00:10:00Z\"";
    for sort in [
        "SORT d.priority DESC, d.run_at ASC",
        "SORT d.priority ASC",
        "SORT d.priority DESC",
        "SORT d.note DESC",
        "SORT d.priority, d.note DESC",
        "SORT d.run_at DESC, d.priority",
        "SORT d.missing",
    ] {
        for (offset, count) in [(0, 1), (0, 4), (3, 5), (10, 50), (0, 150), (180, 10)] {
            let limit = format!("LIMIT {offset}, {count}");
            let q = format!("{filter} {sort} {limit} RETURN d._key");
            let got = run(&engine, &q, Some(200)).unwrap_or_else(|e| panic!("{q}: {e}"));
            assert_eq!(got, expected(&engine, &q, &limit, offset, count), "{q}");
        }
    }
}

#[test]
fn residual_filters_lets_and_projections_are_applied() {
    let (engine, _tmp) = engine();
    let limit = "LIMIT 2, 6";
    let q = format!(
        "FOR d IN jobs FILTER d.state == \"failed\" AND d.run_at < \"2026-12-09T00:40:00Z\" \
         FILTER d.note % 3 != 0 LET twice = d.note * 2 SORT d.priority DESC, d.note {limit} \
         LET k = d._key RETURN {{ k, twice }}"
    );
    let got = run(&engine, &q, Some(100)).unwrap();
    assert_eq!(got.len(), 6);
    assert_eq!(got, expected(&engine, &q, limit, 2, 6));
    for row in &got {
        let note: i64 = row["k"].as_str().unwrap()[1..].parse().unwrap();
        assert_ne!(note % 3, 0);
        assert_eq!(row["twice"], json!(note * 2));
    }
}

#[test]
fn a_sort_on_a_let_or_a_forced_hint_elsewhere_keeps_the_ordinary_path() {
    let (engine, _tmp) = engine();
    // SORT reads a LET: evaluated on every row, by the ordinary path.
    let limit = "LIMIT 3";
    let q = format!(
        "FOR d IN jobs FILTER d.state == \"pending\" AND d.run_at <= \"2026-12-09T00:30:00Z\" \
         LET p = -d.priority SORT p, d.note {limit} RETURN d._key"
    );
    assert_eq!(
        run(&engine, &q, None).unwrap(),
        expected(&engine, &q, limit, 0, 3)
    );

    // A forced hint naming an index that does not exist still fails.
    let q = "FOR d IN jobs OPTIONS { indexHint: \"nope\", forceIndexHint: true } \
             FILTER d.state == \"pending\" AND d.run_at <= \"2026-12-09T00:30:00Z\" \
             SORT d.priority DESC LIMIT 2 RETURN d._key";
    assert!(run(&engine, q, None).is_err(), "{q}");
}

#[test]
fn an_unbound_variable_in_the_sort_still_fails_the_query() {
    let (engine, _tmp) = engine();
    let q = "FOR d IN jobs FILTER d.state == \"pending\" AND d.run_at <= \"2026-12-09T00:30:00Z\" \
             SORT d.priority * @factor LIMIT 2 RETURN d._key";
    assert!(run(&engine, q, None).is_err(), "{q}");
}
