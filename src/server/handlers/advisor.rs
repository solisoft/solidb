//! On-demand analysis of the same recent HTTP executions as the admin log.
use super::{principal_from_claims, AppState};
use crate::{
    error::DbError,
    sdbql::{parse, BodyClause, QueryExecutor},
    server::{auth::Claims, query_metrics::SLOW_QUERY_THRESHOLD_MS},
};
use axum::{
    extract::{Path, State},
    Extension, Json,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::BTreeMap, time::Duration};

#[derive(Serialize)]
struct Suggestion {
    collection: String,
    fields: Vec<String>,
    reason: &'static str,
    executions: usize,
    total_ms: f64,
    example: String,
}

const RECENT: &str = "FOR q IN _slow_queries SORT q.timestamp DESC LIMIT 200
    RETURN q";

pub async fn index_advisor(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Extension(claims): Extension<Claims>,
    axum::extract::Query(options): axum::extract::Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, DbError> {
    tokio::task::spawn_blocking(move || {
        let db = state.storage.get_database(&name)?;
        let admin = principal_from_claims(&claims).can_admin;
        let rows = match db.get_collection("_slow_queries") {
            Err(DbError::CollectionNotFound(_)) => Vec::new(),
            Err(e) => return Err(e),
            Ok(_) => QueryExecutor::with_database(&state.storage, name)
                .with_principal(principal_from_claims(&claims))
                .with_timeout(Duration::from_secs(10))
                .execute(&parse(RECENT)?)?,
        };
        let mut result = recommendations(&db, &rows);
        if options.get("include_history").is_some_and(|v| v == "true") {
            result["history"] = Value::Array(rows);
        }
        state.advisor.report(&db, &mut result, admin);
        Ok(Json(result))
    })
    .await
    .map_err(|e| DbError::InternalError(e.to_string()))?
}

fn recommendations(db: &crate::storage::Database, rows: &[Value]) -> Value {
    let mut groups = BTreeMap::new();
    for row in rows {
        let (Some(text), Some(ms)) = (row["query"].as_str(), row["execution_time_ms"].as_f64())
        else {
            continue;
        };
        if text.len() > 8192
            || ms < SLOW_QUERY_THRESHOLD_MS
            || row["cf_ops_during"].as_u64().unwrap_or_default() > 0
        {
            continue;
        }
        // The log is writable. Never execute, explain or cache a stored statement.
        let Ok(query) = parse(text) else { continue };
        let Some(BodyClause::For(source)) = query.body_clauses.first() else {
            continue;
        };
        let Ok(collection) = db.get_collection(&source.collection) else {
            continue;
        };
        let Some((fields, reason)) = query.missing_index(&collection) else {
            continue;
        };
        let entry = groups
            .entry((source.collection.clone(), fields.clone()))
            .or_insert_with(|| Suggestion {
                collection: source.collection.clone(),
                fields,
                reason,
                executions: 0,
                total_ms: 0.,
                example: text.to_owned(),
            });
        entry.executions += 1;
        entry.total_ms += ms;
    }
    let mut result: Vec<_> = groups.into_values().collect();
    result.sort_by(|a, b| b.total_ms.total_cmp(&a.total_ms));
    json!({"sample_size": rows.len(), "result": result})
}

use crate::storage::Database;
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicBool, Ordering},
};

const WINDOW: usize = 11;
const MAX_SERIES: usize = 1024;
const MIN_READS: usize = 5;

fn median(samples: impl Iterator<Item = f64>) -> f64 {
    let mut sorted: Vec<_> = samples.collect();
    sorted.sort_by(f64::total_cmp);
    (sorted[(sorted.len() - 1) / 2] + sorted[sorted.len() / 2]) / 2.
}

#[derive(Default)]
struct Series {
    recent: VecDeque<f64>,
    last: u64,
    alert: Option<(f64, f64)>,
    trial: Option<Trial>,
}

#[derive(Serialize)]
struct Trial {
    status: &'static str,
    before_ms: f64,
    after_ms: Option<f64>,
    gain_percent: Option<f64>,
    fields: Vec<String>,
    index: Option<String>,
    bytes: usize,
    error: Option<String>,
    #[serde(skip)]
    after: Vec<f64>,
    seeks: usize,
}

impl Trial {
    fn active(&self) -> bool {
        matches!(self.status, "building" | "validating")
    }

    fn observe(&mut self, ms: f64, seek: Option<&str>) {
        if self.status == "validating" {
            self.after.push(ms);
            if seek.is_some() && seek == self.index.as_deref() {
                self.seeks += 1;
            }
            if self.after.len() >= MIN_READS {
                let after = median(self.after.iter().copied());
                let gain = 100. * (self.before_ms - after) / self.before_ms;
                self.after_ms = Some(after);
                self.gain_percent = Some(gain);
                let used = self.seeks >= 3;
                self.status = if used && gain >= 20. {
                    "validated"
                } else {
                    "unconfirmed"
                };
            }
        }
    }
}

impl Series {
    fn record(&mut self, ms: f64) -> bool {
        if self.recent.len() == WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back(ms);
        if self.recent.len() != WINDOW {
            return false;
        }
        let base = median(self.recent.iter().take(8).copied());
        let current = median(self.recent.iter().skip(8).copied());
        let new_alert = self.alert.is_none() && current >= base * 3.0 && current >= base + 25.;
        if new_alert {
            self.alert = Some((base, current));
        }
        if self.alert.is_some_and(|(old, _)| current < old * 1.5 + 5.) {
            self.alert = None;
        }
        new_alert
    }
}

// Keys never contain query text, credentials or bind values. A replacement
// collection cannot inherit measurements from a previous generation.
type Key = (String, String, u64, u64, bool);

pub(crate) struct Workload {
    series: Mutex<BTreeMap<Key, Series>>,
    policy: Option<(String, usize)>,
    busy: AtomicBool,
    minimum_ms: f64,
}

impl Default for Workload {
    fn default() -> Self {
        let policy = std::env::var("SOLIDB_AUTOPILOT_DATABASE")
            .ok()
            .filter(|db| !db.is_empty() && !db.starts_with('_'))
            .zip(
                std::env::var("SOLIDB_AUTOPILOT_BYTES")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .filter(|n| *n > 0),
            );
        Self {
            series: Mutex::default(),
            policy,
            busy: AtomicBool::new(false),
            minimum_ms: std::env::var("SOLIDB_AUTOPILOT_MIN_MS")
                .ok()
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|n| n.is_finite() && *n >= 1.)
                .unwrap_or(SLOW_QUERY_THRESHOLD_MS),
        }
    }
}

impl Workload {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn observe(
        &self,
        state: &AppState,
        db: &str,
        text: &str,
        query: &crate::sdbql::Query,
        ms: f64,
        admin: bool,
        seek: Option<&str>,
    ) {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let Some(BodyClause::For(source)) = query.body_clauses.first() else {
            return;
        };
        let name = &source.collection;
        if text.len() > 8192
            || name.starts_with('_')
            || name.contains(':')
            || query.explain.is_some()
        {
            return;
        }
        let Ok(coll) = state.storage.get_collection(&format!("{db}:{name}")) else {
            return;
        };
        let Ok(id) = coll.backing_id() else { return };
        let mut h = DefaultHasher::new();
        text.hash(&mut h);
        let fingerprint = h.finish();
        let key = (db.to_owned(), name.clone(), id, fingerprint, admin);
        let mut series = self.series.lock();
        if series.len() >= MAX_SERIES && !series.contains_key(&key) {
            let Some(victim) = series
                .iter()
                .filter(|(_, s)| !s.trial.as_ref().is_some_and(Trial::active))
                .min_by_key(|(_, s)| s.last)
                .map(|(k, _)| k.clone())
            else {
                return;
            };
            series.remove(&victim);
        }
        let sample = series.entry(key.clone()).or_default();
        sample.last = state.query_counter.load(Ordering::Relaxed);
        if sample.record(ms) {
            tracing::warn!(database=db,collection=name,fingerprint,?sample.alert,"Query latency regression");
        }
        if let Some(trial) = &mut sample.trial {
            trial.observe(ms, seek);
            return;
        }
        let Some((allowed, budget)) = &self.policy else {
            return;
        };
        if !admin
            || db != allowed
            || state
                .cluster_manager
                .as_ref()
                .is_some_and(|m| m.is_joining() || m.cluster_size() > 1)
            || !state.cluster_secret().is_empty()
            || sample.recent.len() < MIN_READS
            || !sample
                .recent
                .iter()
                .rev()
                .take(MIN_READS)
                .all(|t| *t >= self.minimum_ms)
        {
            return;
        }
        let Some((fields, _)) = query.missing_index(&coll) else {
            return;
        };
        if self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let before_ms = median(sample.recent.iter().rev().take(MIN_READS).copied());
        sample.trial = Some(Trial {
            status: "building",
            fields: fields.clone(),
            before_ms,
            after_ms: None,
            gain_percent: None,
            index: None,
            bytes: 0,
            error: None,
            after: vec![],
            seeks: 0,
        });
        drop(series);
        let state = state.clone();
        let budget = *budget;
        tokio::task::spawn_blocking(move || {
            let result = (|| -> Result<_, DbError> {
                let database = state.storage.get_database(&key.0)?;
                let mut remaining = budget;
                for name in database.list_collections() {
                    if name.starts_with('_') {
                        continue;
                    }
                    remaining =
                        remaining.saturating_sub(database.get_collection(&name)?.advised_bytes()?);
                }
                if remaining == 0 {
                    return Err(DbError::BadRequest("Index budget exhausted".into()));
                }
                coll.build_advised_index(fields, remaining)
            })();
            let advisor = &state.advisor;
            if let Some(trial) = advisor
                .series
                .lock()
                .get_mut(&key)
                .and_then(|s| s.trial.as_mut())
            {
                match result {
                    Ok((name, bytes)) => {
                        trial.status = "validating";
                        trial.index = Some(name);
                        trial.bytes = bytes;
                    }
                    Err(e) => {
                        trial.status = "skipped";
                        trial.error = Some(e.to_string());
                    }
                }
            }
            advisor.busy.store(false, Ordering::Release);
        });
    }

    fn report(&self, db: &Database, result: &mut Value, admin: bool) {
        if !admin {
            return;
        }
        let mut alerts = Vec::new();
        let mut trials = Vec::new();
        let mut unused = Vec::new();
        let mut spent = 0usize;
        let mut current_ids = BTreeMap::new();
        for name in db.list_collections() {
            if name.starts_with('_') || db.is_physical_shard(&name) {
                continue;
            }
            let Ok(coll) = db.get_collection(&name) else {
                continue;
            };
            let Ok(id) = coll.backing_id() else { continue };
            spent = spent.saturating_add(coll.advised_bytes().unwrap_or_default());
            for index in coll.get_all_indexes() {
                if index.unique
                    || !matches!(
                        index.index_type,
                        crate::storage::index::IndexType::Persistent
                            | crate::storage::index::IndexType::Hash
                    )
                {
                    continue;
                }
                let (reads, writes) = coll.ks.state().index_activity(&index.name);
                if reads == 0 && writes >= 10 && unused.len() < 100 {
                    unused.push(json!({"collection":name,"index":index.name,"write_batches":writes,"fields":index.fields}));
                }
            }
            current_ids.insert(name, id);
        }
        {
            for ((database, name, generation, fp, _), sample) in self.series.lock().iter() {
                if *database != db.name || current_ids.get(name) != Some(generation) {
                    continue;
                }
                if let Some((base, current)) = sample.alert {
                    alerts.push(json!({"collection":name,"fingerprint":format!("{fp:016x}"),"baseline_ms":base,"recent_ms":current}));
                }
                if let Some(trial) = &sample.trial {
                    trials.push(
                        json!({"collection":name,"fingerprint":format!("{fp:016x}"),"trial":trial}),
                    );
                }
            }
        }
        result["regressions"] = json!(alerts);
        result["unused_indexes"] = json!(unused);
        result["autopilot"] = json!({"minimum_ms":self.minimum_ms,"budget_bytes":self.policy.as_ref().filter(|(d,_)|d==&db.name).map(|(_,b)|*b),"spent_bytes":spent,"trials":trials});
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn regression_needs_repeated_slow_reads_and_clears_after_recovery() {
        let mut sample = Series::default();
        for _ in 0..9 {
            assert!(!sample.record(10.));
        }
        assert!(!sample.record(1000.));
        assert!(sample.record(75.));
        assert!(sample.alert.is_some());
        sample.record(9.);
        sample.record(10.);
        assert!(sample.alert.is_none());
    }

    #[test]
    fn validation_requires_both_median_gain_and_seeks_on_this_index() {
        for (elapsed, hits, expected) in [
            (80., 3, "validated"),
            (81., 5, "unconfirmed"),
            (1., 2, "unconfirmed"),
        ] {
            let mut trial = Trial {
                status: "validating",
                before_ms: 100.,
                after_ms: None,
                gain_percent: None,
                fields: vec!["tenant".into()],
                index: Some("new".into()),
                bytes: 10,
                error: None,
                after: vec![],
                seeks: 0,
            };
            for i in 0..5 {
                assert!(trial.active());
                assert_eq!(trial.status, "validating");
                trial.observe(
                    if i == 0 { 900. } else { elapsed },
                    Some(if i < hits { "new" } else { "other" }),
                );
            }
            assert_eq!(trial.status, expected);
            assert!(!trial.active());
            trial.observe(999., None);
            assert_eq!(trial.after_ms, Some(elapsed));
            assert_eq!(trial.seeks, hits);
        }
    }
}
