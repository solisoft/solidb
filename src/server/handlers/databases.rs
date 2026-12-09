use super::system::AppState;
use crate::error::DbError;
use crate::server::authorization::{AuthorizationService, PermissionAction};
use crate::sync::{LogEntry, Operation};
use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::Json,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub struct CreateDatabaseRequest {
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct CreateDatabaseResponse {
    pub name: String,
    pub status: String,
}

#[derive(Debug, Serialize)]
pub struct ListDatabasesResponse {
    pub databases: Vec<String>,
}

pub async fn create_database(
    State(state): State<AppState>,
    Extension(claims): Extension<crate::server::auth::Claims>,
    Json(req): Json<CreateDatabaseRequest>,
) -> Result<Json<CreateDatabaseResponse>, DbError> {
    if req.name.is_empty() {
        return Err(DbError::BadRequest(
            "Database name cannot be empty".to_string(),
        ));
    }
    AuthorizationService::check_permission(&claims, &state, PermissionAction::Admin, None).await?;
    state.storage.create_database(req.name.clone())?;

    // Record to replication log
    // Record to replication log
    if let Some(ref log) = state.replication_log {
        let entry = LogEntry {
            sequence: 0,
            node_id: "".to_string(),
            database: req.name.clone(),
            collection: "".to_string(),
            operation: Operation::CreateDatabase,
            key: "".to_string(),
            data: None,
            timestamp: chrono::Utc::now().timestamp_millis() as u64,
            origin_sequence: None,
        };
        let _ = log.append(entry);
    }

    // `_scripts` and `_slow_queries` used to be created here, on the theory
    // that pre-creating `_slow_queries` avoided a race between concurrent
    // slow-query log tasks. That race is already handled where it happens:
    // `handlers::query` creates the collection and then retries the lookup ten
    // times, and `script_handlers` creates `_scripts` on first use.
    //
    // Creating them eagerly cost two `create_cf` calls — two full OPTIONS
    // rewrites, each proportional to the instance's *total* column-family
    // count — for every database, whether or not it ever ran a script or a
    // slow query. Measured on a dev instance: 43 `_scripts` and 42
    // `_slow_queries` column families across 46 databases, almost all empty.
    //
    // A peer that receives a write for one of these collections auto-creates
    // it (`sync::worker`), so nothing needs announcing up front.

    Ok(Json(CreateDatabaseResponse {
        name: req.name,
        status: "created".to_string(),
    }))
}

pub async fn list_databases(
    State(state): State<AppState>,
    Extension(claims): Extension<crate::server::auth::Claims>,
) -> Json<ListDatabasesResponse> {
    // Only list databases the caller can at least read, so a low-privilege
    // or db-scoped principal can't enumerate every database on the server.
    let permissions = AuthorizationService::get_effective_permissions(&claims, &state)
        .await
        .unwrap_or_default();
    let scoped = claims.scoped_databases.as_deref();
    let databases = state
        .storage
        .list_databases()
        .into_iter()
        .filter(|db| {
            AuthorizationService::check_permission_raw(
                &permissions,
                PermissionAction::Read,
                Some(db),
                scoped,
            )
            .is_ok()
        })
        .collect();
    Json(ListDatabasesResponse { databases })
}

pub async fn delete_database(
    State(state): State<AppState>,
    Extension(claims): Extension<crate::server::auth::Claims>,
    Path(name): Path<String>,
) -> Result<StatusCode, DbError> {
    // Pass the target database so db-scoped admin keys can only delete
    // databases inside their scope.
    AuthorizationService::check_permission(&claims, &state, PermissionAction::Admin, Some(&name))
        .await?;
    state.storage.delete_database(&name)?;

    // Record to replication log
    // Record to replication log
    if let Some(ref log) = state.replication_log {
        let entry = LogEntry {
            sequence: 0,
            node_id: "".to_string(),
            database: name.clone(),
            collection: "".to_string(),
            operation: Operation::DeleteDatabase,
            key: "".to_string(),
            data: None,
            timestamp: chrono::Utc::now().timestamp_millis() as u64,
            origin_sequence: None,
        };
        let _ = log.append(entry);
    }

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub struct RenameDatabaseRequest {
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct RenameDatabaseResponse {
    pub name: String,
    pub previous_name: String,
    pub status: String,
}

/// `PUT /_api/database/{name}/rename` with `{"name": "new"}` (card #1334).
///
/// The storage engine moves the catalog; the grants naming the database
/// (`_roles` permissions, `_user_roles` assignments, `_api_keys` scopes)
/// move here, so the same principals reach it under its new name. Tokens
/// already issued with a database scope keep the old name, and so lose access
/// until they are issued again: a rename never widens a grant.
///
/// Needs global Admin: a database-scoped admin would otherwise move a
/// database, and its own scope with it, to any name.
pub async fn rename_database(
    State(state): State<AppState>,
    Extension(claims): Extension<crate::server::auth::Claims>,
    Path(name): Path<String>,
    Json(req): Json<RenameDatabaseRequest>,
) -> Result<Json<RenameDatabaseResponse>, DbError> {
    AuthorizationService::check_permission(&claims, &state, PermissionAction::Admin, None).await?;
    let to = req.name.trim().to_string();
    if to.is_empty() {
        return Err(DbError::BadRequest(
            "Database name cannot be empty".to_string(),
        ));
    }

    // A sharded collection is spread over nodes whose shard tables name it
    // by database; moving those is not done here. Sharded means at least one
    // shard, as everywhere else: `PUT .../properties` used to store a config
    // of 0 shards on any collection whose type it set, which solidb-restore
    // does for every blob collection.
    if let Ok(db) = state.storage.get_database(&name) {
        let sharded: Vec<String> = db
            .list_collections()
            .into_iter()
            .filter(|c| {
                db.get_collection(c)
                    .is_ok_and(|coll| coll.get_shard_config().is_some_and(|c| c.num_shards > 0))
            })
            .collect();
        if !sharded.is_empty() {
            return Err(DbError::BadRequest(format!(
                "Database '{}' cannot be renamed: collection(s) {} are sharded",
                name,
                sharded.join(", ")
            )));
        }
    }

    state.storage.rename_database(&name, &to)?;

    if let Some(ref log) = state.replication_log {
        let _ = log.append(LogEntry {
            sequence: 0,
            node_id: "".to_string(),
            database: name.clone(),
            collection: "".to_string(),
            operation: Operation::RenameDatabase,
            key: "".to_string(),
            data: serde_json::to_vec(&serde_json::json!({ "name": to })).ok(),
            timestamp: chrono::Utc::now().timestamp_millis() as u64,
            origin_sequence: None,
        });
    }

    if let Err(e) = move_grants(&state, &name, &to) {
        tracing::error!(
            "Database '{}' renamed to '{}', but its grants were not all moved: {}",
            name,
            to,
            e
        );
        return Err(DbError::InternalError(format!(
            "Database renamed to '{}', but its grants were not all moved: {}",
            to, e
        )));
    }

    Ok(Json(RenameDatabaseResponse {
        name: to,
        previous_name: name,
        status: "renamed".to_string(),
    }))
}

/// Rewrite every `_system` grant naming database `from` to name `to`, and
/// drop the caches that hold them.
fn move_grants(state: &AppState, from: &str, to: &str) -> Result<(), DbError> {
    use crate::server::auth::{AuthService, API_KEYS_COLL};
    use crate::server::authorization::{ROLES_COLLECTION, USER_ROLES_COLLECTION};
    use serde_json::Value;

    let system = state.storage.get_database("_system")?;
    let renamed = |v: &mut Value| -> bool {
        if v.as_str() == Some(from) {
            *v = Value::String(to.to_string());
            true
        } else {
            false
        }
    };

    for (collection, rewrite) in [
        (
            ROLES_COLLECTION,
            &(|doc: &mut Value| {
                let mut changed = false;
                if let Some(perms) = doc.get_mut("permissions").and_then(Value::as_array_mut) {
                    for perm in perms {
                        if let Some(db) = perm.get_mut("database") {
                            changed |= renamed(db);
                        }
                    }
                }
                changed
            }) as &dyn Fn(&mut Value) -> bool,
        ),
        (USER_ROLES_COLLECTION, &|doc: &mut Value| {
            doc.get_mut("database").is_some_and(&renamed)
        }),
        (API_KEYS_COLL, &|doc: &mut Value| {
            let mut changed = false;
            if let Some(dbs) = doc
                .get_mut("scoped_databases")
                .and_then(Value::as_array_mut)
            {
                for db in dbs {
                    changed |= renamed(db);
                }
            }
            changed
        }),
    ] {
        let Ok(coll) = system.system_collection(collection) else {
            continue;
        };
        for doc in coll.scan(None) {
            let key = doc.key.clone();
            let mut value = doc.to_value();
            if !rewrite(&mut value) {
                continue;
            }
            coll.update(&key, value.clone())?;
            if let Some(ref log) = state.replication_log {
                let _ = log.append(LogEntry {
                    sequence: 0,
                    node_id: "".to_string(),
                    database: "_system".to_string(),
                    collection: collection.to_string(),
                    operation: Operation::Update,
                    key: key.clone(),
                    data: serde_json::to_vec(&value).ok(),
                    timestamp: chrono::Utc::now().timestamp_millis() as u64,
                    origin_sequence: None,
                });
            }
            if collection == USER_ROLES_COLLECTION {
                if let Some(user) = value.get("username").and_then(Value::as_str) {
                    AuthService::invalidate_user_roles_cache(user);
                }
            }
        }
    }

    // Role definitions are cached without a TTL, permissions per principal.
    state.permission_cache.clear();
    if let Ok(coll) = system.system_collection(ROLES_COLLECTION) {
        for doc in coll.scan(None) {
            if let Ok(role) =
                serde_json::from_value::<crate::server::authorization::Role>(doc.to_value())
            {
                state.permission_cache.set_role(role);
            }
        }
    }
    let _ = AuthService::load_api_key_cache(&state.storage);
    Ok(())
}
