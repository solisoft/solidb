use super::super::system::AppState;
use crate::error::DbError;
use crate::storage::http_client::get_http_client;
use axum::{
    extract::{Path, State},
    response::Json,
};
use serde::{Deserialize, Serialize};

// ==================== Structs ====================

#[derive(Debug, Deserialize, serde::Serialize, Clone)]
pub struct UpdateCollectionPropertiesRequest {
    /// Collection type: "document", "edge", or "blob"
    #[serde(rename = "type")]
    pub type_: Option<String>,
    /// Number of shards (updating this triggers rebalance)
    #[serde(rename = "numShards", alias = "num_shards")]
    pub num_shards: Option<u16>,
    /// Replication factor (optional, default: 1 = no replicas)
    #[serde(rename = "replicationFactor", alias = "replication_factor")]
    pub replication_factor: Option<u16>,
    /// Whether to propagate this update to other nodes (default: true)
    #[serde(default)]
    pub propagate: Option<bool>,
    /// JSON Schema for validation (optional)
    #[serde(rename = "schema")]
    pub schema: Option<serde_json::Value>,
    /// Validation mode: "off", "strict", or "lenient"
    #[serde(rename = "validationMode")]
    pub validation_mode: Option<String>,
    /// Enable/disable document versioning (time-travel history) on the collection.
    #[serde(default)]
    pub versioning: Option<bool>,
    /// Enable query-driven auto-indexes (FILTER/SORT create `_auto_*` indexes).
    #[serde(default, rename = "autoIndex", alias = "auto_index")]
    pub auto_index: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct CollectionPropertiesResponse {
    pub name: String,
    pub status: String,
    #[serde(rename = "shardConfig")]
    pub shard_config: crate::sharding::coordinator::CollectionShardConfig,
    /// Whether document versioning (time-travel) is enabled on the collection.
    pub versioning: bool,
    /// Whether query-driven auto-indexes are enabled on the collection.
    #[serde(rename = "autoIndex")]
    pub auto_index: bool,
}

// ==================== Handlers ====================

pub async fn update_collection_properties(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
    Json(payload): Json<UpdateCollectionPropertiesRequest>,
) -> Result<Json<CollectionPropertiesResponse>, DbError> {
    tracing::info!(
        "update_collection_properties called: db={}, coll={}, payload={:?}",
        db_name,
        coll_name,
        payload
    );

    let database = state.storage.get_database(&db_name)?;
    let collection = database.get_collection(&coll_name)?;

    collection.ensure_writable_rows()?;
    // Validate all supplied settings before changing metadata or logging it.
    let schema = if payload.schema.is_some() || payload.validation_mode.is_some() {
        let old = collection.get_json_schema();
        let mode = match &payload.validation_mode {
            Some(m) => super::super::schema::validation_mode(m)?,
            None => old
                .as_ref()
                .map(|s| s.validation_mode)
                .unwrap_or(crate::storage::schema::SchemaValidationMode::Strict),
        };
        let value = payload
            .schema
            .clone()
            .or_else(|| old.map(|s| s.schema))
            .ok_or_else(|| DbError::BadRequest("validationMode requires a schema".into()))?;
        let schema = crate::storage::schema::CollectionSchema::new("default".into(), value, mode);
        schema.validate_definition()?;
        Some(schema)
    } else {
        None
    };
    let mut config = collection
        .get_shard_config()
        .unwrap_or_else(crate::sharding::coordinator::CollectionShardConfig::default);

    tracing::info!("Current config before update: {:?}", config);

    let old_num_shards = config.num_shards;
    let mut shard_count_changed = false;

    // Get healthy node count for capping shard/replica values
    let healthy_node_count = if let Some(ref coordinator) = state.shard_coordinator {
        let count = coordinator.get_node_addresses().len();
        tracing::info!("Coordinator reports {} nodes", count);
        count
    } else {
        tracing::info!("No coordinator, using 1 node");
        1
    };

    // Update num_shards if specified
    if let Some(num_shards) = payload.num_shards {
        if num_shards < 1 {
            return Err(DbError::BadRequest(
                "Number of shards must be >= 1".to_string(),
            ));
        }
        // Several shards per node are fine (creation never capped them),
        // and they are what lets a collection spread over nodes added
        // later: 8 asked on 3 nodes used to give 3 (card #1095).
        // A zoned collection splits its shards evenly between its zones
        // (card #1130).
        if let Some(zones) = &config.zones {
            zones
                .check(num_shards, &config.shard_key)
                .map_err(DbError::BadRequest)?;
        }
        if num_shards != config.num_shards {
            tracing::info!(
                "Updating num_shards for {}.{} from {} to {}",
                db_name,
                coll_name,
                config.num_shards,
                num_shards
            );
            if old_num_shards == 0 {
                config.shard_key = "_key".into();
                config.replication_factor = config.replication_factor.max(1);
            }
            config.num_shards = num_shards;
            shard_count_changed = true;
        } else {
            tracing::info!("num_shards unchanged ({})", num_shards);
        }
    } else {
        tracing::warn!("Update payload missing num_shards. Valid keys: numShards, num_shards");
    }

    // Update replication_factor if specified
    if let Some(rf) = payload.replication_factor {
        if rf < 1 {
            return Err(DbError::BadRequest(
                "Replication factor must be >= 1".to_string(),
            ));
        }

        // More copies than nodes cannot be placed: refused, never lowered
        // without a word (card #1095). In a zoned collection, than the
        // nodes of each zone (card #1130).
        if let (Some(zones), Some(coordinator)) = (&config.zones, state.shard_coordinator.as_ref())
        {
            let node_zones = coordinator.node_zones();
            for zone in zones.names() {
                let nodes = node_zones.values().filter(|z| **z == zone).count();
                if rf as usize > nodes {
                    return Err(DbError::BadRequest(format!(
                        "replicationFactor {rf} is more than the {nodes} node(s) of zone '{zone}'"
                    )));
                }
            }
        }
        if rf as usize > healthy_node_count {
            return Err(DbError::BadRequest(format!(
                "replicationFactor {rf} needs {rf} nodes; {healthy_node_count} are available"
            )));
        }

        config.replication_factor = rf;
    }

    // Saved only when the request is about sharding: a request that set the
    // type (solidb-restore sends one for every blob, edge and timeseries
    // collection) left a config of 0 shards behind, which made the database
    // refuse a rename as "sharded".
    if payload.num_shards.is_some() || payload.replication_factor.is_some() {
        if let Some(new_shards) = payload.num_shards {
            if collection.get_type() == "blob" && new_shards != old_num_shards {
                return Err(DbError::BadRequest(format!(
                    "resharding blob collection {}/{} is not supported yet (chunk copy missing)",
                    db_name, coll_name
                )));
            }
        }
        tracing::info!("Saving config: {:?}", config);
        database.configure_shards(&coll_name, &config)?;
    }

    // Update collection type if specified
    if let Some(new_type) = &payload.type_ {
        collection.set_type(new_type)?;
        tracing::info!(
            "Updated collection type for {}/{} to {}",
            db_name,
            coll_name,
            new_type
        );
    }

    // Enable/disable document versioning if specified
    if let Some(versioning) = payload.versioning {
        crate::sync::validation::set_versioning(
            &collection,
            state.replication_log.as_deref(),
            &db_name,
            &coll_name,
            versioning,
        )?;
        if let Ok(db) = state.storage.get_database(&db_name) {
            crate::sharding::versioning::sync_shard_versioning(&db, &coll_name);
        }
        tracing::info!(
            "Set document versioning for {}/{} to {}",
            db_name,
            coll_name,
            versioning
        );
    }

    if let Some(auto_index) = payload.auto_index {
        if auto_index {
            collection.enable_auto_index()?;
        } else {
            collection.disable_auto_index()?;
        }
        tracing::info!(
            "Set auto-index for {}/{} to {}",
            db_name,
            coll_name,
            auto_index
        );
    }

    if let Some(schema) = schema {
        crate::sync::validation::set_schema(
            &collection,
            state.replication_log.as_deref(),
            &db_name,
            &coll_name,
            Some(schema),
        )?;
    }

    // Trigger rebalance if shard count changed
    if shard_count_changed {
        if let Some(ref coordinator) = state.shard_coordinator {
            tracing::info!(
                "Shard count changed from {} to {} for {}/{}, triggering rebalance",
                old_num_shards,
                config.num_shards,
                db_name,
                coll_name
            );
            // Spawn rebalance as background task to avoid blocking the response
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                if let Err(e) = coordinator.rebalance().await {
                    tracing::error!("Failed to trigger rebalance: {}", e);
                }
            });
        }
    }

    // Broadcast metadata update to other cluster nodes to ensure consistency
    // This prevents "split brain" where only the coordinator node knows the new config
    let propagate = payload.propagate.unwrap_or(true);

    if propagate {
        if let Some(ref manager) = state.cluster_manager {
            let my_node_id = manager.local_node_id();
            let secret = state.cluster_secret();
            let client = get_http_client();

            // Clone payload and set propagate = false
            let mut forward_payload = payload.clone();
            forward_payload.propagate = Some(false);

            for member in manager.state().get_all_members() {
                if member.node.id == my_node_id {
                    continue;
                }

                let address = &member.node.api_address;
                let url = format!(
                    "{}://{}/_api/database/{}/collection/{}/properties",
                    crate::cluster::http::cluster_scheme(),
                    address,
                    db_name,
                    coll_name
                );

                tracing::info!(
                    "Propagating config update to node {} ({})",
                    member.node.id,
                    address
                );

                // Spawn background task for propagation to avoid latency
                let client = client.clone();
                let payload = forward_payload.clone();
                let secret = secret.clone();
                let url = url.clone();

                tokio::spawn(async move {
                    match client
                        .put(&url)
                        .header("X-Cluster-Secret", &secret)
                        .header("X-Shard-Direct", "true") // Bylass auth check
                        .json(&payload)
                        .send()
                        .await
                    {
                        Ok(res) => {
                            if !res.status().is_success() {
                                tracing::warn!(
                                    "Failed to propagate config to {}: {}",
                                    url,
                                    res.status()
                                );
                            } else {
                                tracing::debug!("Successfully propagated config to {}", url);
                            }
                        }
                        Err(e) => {
                            tracing::warn!("Failed to send propagation request to {}: {}", url, e);
                        }
                    }
                });
            }
        }
    }

    let versioning = collection.is_versioned();
    let auto_index = collection.auto_index_enabled();

    Ok(Json(CollectionPropertiesResponse {
        name: coll_name,
        status: if shard_count_changed {
            "updated_rebalancing".to_string()
        } else {
            "updated".to_string()
        },
        shard_config: config,
        versioning,
        auto_index,
    }))
}
