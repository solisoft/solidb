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
    RETURN { query: q.query, ms: q.execution_time_ms, churn: q.cf_ops_during }";

pub async fn index_advisor(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<Value>, DbError> {
    tokio::task::spawn_blocking(move || {
        let db = state.storage.get_database(&name)?;
        if matches!(
            db.get_collection("_slow_queries"),
            Err(DbError::CollectionNotFound(_))
        ) {
            return Ok(Json(json!({"sample_size": 0, "result": []})));
        }
        let rows = QueryExecutor::with_database(&state.storage, name)
            .with_principal(principal_from_claims(&claims))
            .with_timeout(Duration::from_secs(10))
            .execute(&parse(RECENT)?)?;
        Ok(Json(recommendations(&db, &rows)))
    })
    .await
    .map_err(|e| DbError::InternalError(e.to_string()))?
}

fn recommendations(db: &crate::storage::Database, rows: &[Value]) -> Value {
    let mut groups = BTreeMap::new();
    for row in rows {
        let (Some(text), Some(ms)) = (row["query"].as_str(), row["ms"].as_f64()) else {
            continue;
        };
        if text.len() > 8192
            || ms < SLOW_QUERY_THRESHOLD_MS
            || row["churn"].as_u64().unwrap_or_default() > 0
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
