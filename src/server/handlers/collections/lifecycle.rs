use super::super::system::{is_protected_collection, AppState};
use crate::{
    error::DbError,
    storage::{http_client::get_http_client, query_cache},
    sync::{LogEntry, Operation},
};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Json,
};
use serde::{Deserialize, Serialize};

// ==================== Structs ====================

#[derive(Debug, Deserialize)]
pub struct CreateCollectionRequest {
    pub name: String,
    /// Collection type: "document" (default), "edge", or "blob"
    #[serde(rename = "type")]
    pub collection_type: Option<String>,
    /// Number of shards (optional - if not set, collection is not sharded)
    #[serde(rename = "numShards")]
    pub num_shards: Option<u16>,
    /// Field to use for sharding key (default: "_key")
    #[serde(rename = "shardKey")]
    pub shard_key: Option<String>,
    /// Replication factor (optional, default: 1 = no replicas)
    #[serde(rename = "replicationFactor")]
    pub replication_factor: Option<u16>,
    /// Keep each document in the zone of one of its values (card #1130):
    /// `{"field": "country", "map": {"FR": "eu-ovh", "US": "us"},
    /// "default": "eu-ovh"}`. Needs `numShards`, a multiple of the zones.
    #[serde(default)]
    pub zones: Option<solidb_types::shard::ZoneRouting>,
    /// JSON Schema for validation (optional)
    #[serde(rename = "schema")]
    pub schema: Option<serde_json::Value>,
    /// Validation mode: "off", "strict", or "lenient"
    #[serde(rename = "validationMode", default = "default_validation_mode")]
    pub validation_mode: String,
    /// Enable document versioning (time-travel history) on creation.
    #[serde(default)]
    pub versioning: Option<bool>,
    /// Enable query-driven auto-indexes on creation.
    #[serde(default, rename = "autoIndex", alias = "auto_index")]
    pub auto_index: Option<bool>,
}

fn default_validation_mode() -> String {
    "off".to_string()
}

#[derive(Debug, Serialize)]
pub struct CreateCollectionResponse {
    pub name: String,
    pub status: String,
    /// Number of shards (if sharded)
    #[serde(rename = "numShards", skip_serializing_if = "Option::is_none")]
    pub num_shards: Option<u16>,
    /// Shard key field (if sharded)
    #[serde(rename = "shardKey", skip_serializing_if = "Option::is_none")]
    pub shard_key: Option<String>,
    /// Replication factor (if sharded)
    #[serde(rename = "replicationFactor", skip_serializing_if = "Option::is_none")]
    pub replication_factor: Option<u16>,
}

// ==================== Handlers ====================

/// Why a zoned collection cannot be created as asked (card #1130): its
/// routing, its kind, and a node in every zone, with as many as its copies.
fn check_zones(
    state: &AppState,
    req: &CreateCollectionRequest,
    zones: &solidb_types::shard::ZoneRouting,
) -> Result<(), DbError> {
    let Some(num_shards) = req.num_shards.filter(|n| *n > 0) else {
        return Err(DbError::BadRequest(
            "zones needs numShards: a zoned collection is sharded".to_string(),
        ));
    };
    if !matches!(
        req.collection_type.as_deref(),
        None | Some("document") | Some("edge")
    ) {
        return Err(DbError::BadRequest(
            "zones are for document and edge collections".to_string(),
        ));
    }
    let shard_key = req.shard_key.as_deref().unwrap_or("_key");
    zones
        .check(num_shards, shard_key)
        .map_err(DbError::BadRequest)?;
    let Some(coordinator) = state.shard_coordinator.as_ref() else {
        return Err(DbError::BadRequest(
            "zones need a cluster whose nodes are started with --zone".to_string(),
        ));
    };
    let node_zones = coordinator.node_zones();
    let copies = req.replication_factor.unwrap_or(1) as usize;
    for zone in zones.names() {
        let nodes = node_zones.values().filter(|z| **z == zone).count();
        if nodes == 0 {
            return Err(DbError::BadRequest(format!(
                "no node of zone '{zone}' is known: start its nodes with --zone {zone}"
            )));
        }
        if nodes < copies {
            return Err(DbError::BadRequest(format!(
                "replicationFactor {copies} is more than the {nodes} node(s) of zone '{zone}'"
            )));
        }
    }
    Ok(())
}

pub async fn create_collection(
    State(state): State<AppState>,
    Path(db_name): Path<String>,
    Json(req): Json<CreateCollectionRequest>,
) -> Result<Json<CreateCollectionResponse>, DbError> {
    let database = state.storage.get_database(&db_name)?;
    if let Some(zones) = &req.zones {
        check_zones(&state, &req, zones)?;
    }

    if let Some(count) = req.num_shards {
        for name in database.list_collections() {
            if let Some(number) = name.strip_prefix(&format!("{}_s", req.name)) {
                if number
                    .parse::<u16>()
                    .is_ok_and(|n| n < count && n.to_string() == number)
                {
                    return Err(DbError::CollectionAlreadyExists(name));
                }
            }
        }
    }
    // Parse validation mode
    let validation_mode = match req.validation_mode.to_lowercase().as_str() {
        "strict" => crate::storage::schema::SchemaValidationMode::Strict,
        "lenient" => crate::storage::schema::SchemaValidationMode::Lenient,
        "off" => crate::storage::schema::SchemaValidationMode::Off,
        _ => {
            return Err(DbError::BadRequest(
                "validationMode must be strict, lenient or off".into(),
            ))
        }
    };
    let schema = req.schema.map(|value| {
        crate::storage::schema::CollectionSchema::new("default".to_string(), value, validation_mode)
    });
    if let Some(schema) = &schema {
        schema.validate_definition()?;
    }
    database.create_collection(req.name.clone(), req.collection_type.clone())?;
    let collection = database.get_collection(&req.name)?;
    if let Some(schema) = schema {
        collection.set_json_schema(schema)?;
    }

    // Enable document versioning if requested at creation time
    if req.versioning == Some(true) {
        collection.enable_versioning()?;
    }

    if let Some(enabled) = req.auto_index {
        if enabled {
            collection.enable_auto_index()?;
        } else {
            collection.disable_auto_index()?;
        }
    }

    // Store sharding configuration if specified
    // Auto-configure sharding for blob collections OR use explicitly provided config
    let shard_config = if let Some(num_shards) = req.num_shards {
        // Explicit sharding configuration provided
        Some(crate::sharding::coordinator::CollectionShardConfig {
            num_shards,
            shard_key: req.shard_key.clone().unwrap_or_else(|| "_key".to_string()),
            replication_factor: req.replication_factor.unwrap_or(1),
            zones: req.zones.clone(),
        })
    } else if req.collection_type.as_deref() == Some("blob") {
        // Blob collections are NOT auto-sharded by default - users can explicitly shard them if needed
        // Chunks will be distributed across cluster for fault tolerance
        tracing::info!(
            "Blob collection {} will use cluster-wide chunk distribution",
            req.name
        );
        None
    } else {
        None
    };

    // Apply sharding configuration if present
    if let Some(config) = shard_config {
        // Store shard config in collection metadata
        collection.set_shard_config(&config)?;

        // Initialize sharding via coordinator if available
        if let Some(ref coordinator) = state.shard_coordinator {
            tracing::info!(
                "Initializing sharding for {}.{}: {:?}",
                db_name,
                req.name,
                config
            );

            // 1. Compute assignments (in-memory)
            let table = coordinator
                .init_collection(&db_name, &req.name, &config)
                .map_err(|e| DbError::InternalError(format!("Failed to init sharding: {}", e)))?;

            // 2. Create physical shards (distributed)
            coordinator
                .create_shards(&db_name, &req.name)
                .await
                .map_err(|e| DbError::InternalError(format!("Failed to create shards: {}", e)))?;

            // 3. The placement, version 1, to every node now: a node that
            // worked one out on its own would route elsewhere (card #1093).
            coordinator.publish_table(table).await;
        }
    }

    // Set persistence type if blob
    if let Some(ctype) = &req.collection_type {
        if ctype == "blob" {
            collection.set_type("blob")?;
        }
    }

    // Record to replication log
    if let Some(ref log) = state.replication_log {
        let metadata = serde_json::json!({
            "type": req.collection_type.clone().unwrap_or_else(|| "document".to_string()),
            "shardConfig": if let Some(num_shards) = req.num_shards {
                Some(serde_json::json!({
                    "num_shards": num_shards,
                    "shard_key": req.shard_key.clone().unwrap_or_else(|| "_key".to_string()),
                    "replication_factor": req.replication_factor.unwrap_or(1),
                    "zones": req.zones,
                }))
            } else {
                None::<serde_json::Value>
            }
        });

        let entry = LogEntry {
            sequence: 0,
            node_id: "".to_string(),
            database: db_name.clone(),
            collection: req.name.clone(),
            operation: Operation::CreateCollection,
            key: "".to_string(),
            data: serde_json::to_vec(&metadata).ok(),
            timestamp: chrono::Utc::now().timestamp_millis() as u64,
            origin_sequence: None,
        };
        let _ = log.append(entry);
        // After the creation: a peer applies it to a collection it has.
        crate::sync::validation::log_schema(&collection, Some(log), &db_name, &req.name);
        if collection.is_versioned() {
            let _ = log.append(crate::sync::log::LogEntry::new_op(
                &db_name,
                &req.name,
                Operation::SetVersioning,
                "",
                serde_json::to_vec(&serde_json::json!({ "enabled": true })).ok(),
            ));
        }
    }

    Ok(Json(CreateCollectionResponse {
        name: req.name,
        status: "created".to_string(),
        num_shards: req.num_shards,
        shard_key: req.shard_key,
        replication_factor: req.replication_factor,
    }))
}

/// Admin-only. A generic document DELETE must never write the protected
/// catalog. Check the kind before touching a same-named collection.
pub async fn delete_materialized_view(
    State(state): State<AppState>,
    Path((db, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, DbError> {
    if name.contains(':') || crate::storage::is_write_denied_collection(&name) {
        return Err(DbError::CollectionNotFound(name));
    }
    let database = state.storage.get_database(&db)?;
    let views = database.system_collection("_views")?;
    let definition = views.get(&name)?;
    if definition.get("type").as_ref().and_then(|v| v.as_str()) != Some("materialized") {
        return Err(DbError::CollectionNotFound(name));
    }
    let id = definition
        .get("backing_id")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| DbError::ConflictError("Cannot verify legacy view ownership".into()))?;
    drop_collection(state, db.clone(), name.clone(), headers, Some(id)).await?;

    query_cache::invalidate_collection(&db, "_views");
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete_collection(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, DbError> {
    drop_collection(state, db_name, coll_name, headers, None).await
}

async fn drop_collection(
    state: AppState,
    db_name: String,
    coll_name: String,
    headers: HeaderMap,
    expected: Option<u64>,
) -> Result<StatusCode, DbError> {
    // Protect system collections
    if is_protected_collection(&db_name, &coll_name) {
        return Err(DbError::BadRequest(format!(
            "Cannot delete protected system collection: {}",
            coll_name
        )));
    }

    let database = state.storage.get_database(&db_name)?;

    if let Some(id) = expected {
        let target = database.system_collection(&coll_name)?;
        if target.backing_id()? != id || target.is_sharded() {
            return Err(DbError::ConflictError(
                "View backing collection has changed".into(),
            ));
        }
    } else {
        match database
            .system_collection("_views")
            .and_then(|v| v.get(&coll_name))
        {
            Ok(view)
                if view.get("type").as_ref().and_then(|v| v.as_str()) == Some("materialized") =>
            {
                return Err(DbError::ConflictError(
                    "Use the materialized-view endpoint to delete this collection".into(),
                ))
            }
            Ok(_) | Err(DbError::DocumentNotFound(_) | DbError::CollectionNotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }

    // Check if this is a direct shard delete request (internal)
    let is_shard_direct = headers.contains_key("X-Shard-Direct");

    // For sharded collections, delete all physical shards (local and remote)
    if let Ok(collection) = database.get_collection(&coll_name) {
        if let Some(shard_config) = collection.get_shard_config() {
            if shard_config.num_shards > 0 && !is_shard_direct {
                // Get nodes for remote deletion
                let remote_nodes: Vec<(String, String)> =
                    if let Some(ref mgr) = state.cluster_manager {
                        let my_id = mgr.local_node_id();
                        mgr.state()
                            .get_all_members()
                            .into_iter()
                            .filter(|m| m.node.id != my_id)
                            .map(|m| (m.node.id.clone(), m.node.api_address.clone()))
                            .collect()
                    } else {
                        vec![]
                    };

                // Delete physical shards locally
                for shard_id in 0..shard_config.num_shards {
                    let physical_name = format!("{}_s{}", coll_name, shard_id);
                    match database.delete_collection(&physical_name) {
                        Ok(()) | Err(DbError::CollectionNotFound(_)) => {}
                        Err(e) => return Err(e),
                    }
                }

                // Delete physical shards on remote nodes
                if !remote_nodes.is_empty() {
                    let client = get_http_client();
                    let secret = state.cluster_secret();

                    for shard_id in 0..shard_config.num_shards {
                        let physical_name = format!("{}_s{}", coll_name, shard_id);

                        for (_node_id, addr) in &remote_nodes {
                            let url = crate::cluster::http::peer_url(
                                addr,
                                &format!("/_api/database/{db_name}/collection/{physical_name}"),
                            );
                            let response = client
                                .delete(&url)
                                .header("X-Shard-Direct", "true")
                                .header("X-Cluster-Secret", &secret)
                                .timeout(std::time::Duration::from_secs(10))
                                .send()
                                .await
                                .map_err(|e| {
                                    DbError::InternalError(format!(
                                        "Failed to delete {physical_name}: {e}"
                                    ))
                                })?;
                            if !response.status().is_success()
                                && response.status() != StatusCode::NOT_FOUND
                            {
                                return Err(DbError::InternalError(format!(
                                    "Failed to delete {physical_name}: {}",
                                    response.status()
                                )));
                            }
                        }
                    }
                }
            }
        }
    }

    // Delete the logical collection
    let view_token = if expected.is_some() {
        let row = database
            .system_collection("_views")?
            .get(&coll_name)?
            .to_value();
        row["view_id"]
            .as_str()
            .or_else(|| row["created_at"].as_str())
            .unwrap_or_default()
            .to_owned()
    } else {
        String::new()
    };
    database.delete_collection_if_current(&coll_name, expected)?;

    // Invalidate query cache for this collection
    query_cache::get_query_cache().invalidate_collection(&coll_name);

    // Record to replication log
    if let Some(ref log) = state.replication_log {
        let entry = LogEntry {
            sequence: 0,
            node_id: "".to_string(), // Log assigns it
            database: db_name.clone(),
            collection: coll_name.clone(),
            operation: if expected.is_some() {
                Operation::DropView
            } else {
                Operation::DeleteCollection
            },
            key: view_token,
            data: None,
            timestamp: chrono::Utc::now().timestamp_millis() as u64,
            origin_sequence: None,
        };
        let _ = log.append(entry);
    }

    Ok(StatusCode::NO_CONTENT)
}
