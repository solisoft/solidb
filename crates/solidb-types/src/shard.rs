use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Configuration for sharding a collection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct CollectionShardConfig {
    pub num_shards: u16,
    pub shard_key: String,
    pub replication_factor: u16,
}

/// Shard assignment information.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ShardAssignment {
    pub shard_id: u16,
    pub primary_node: String,
    pub replica_nodes: Vec<String>,
}

/// Shard table for a collection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShardTable {
    pub database: String,
    pub collection: String,
    pub num_shards: u16,
    pub replication_factor: u16,
    pub shard_key: String,
    pub assignments: HashMap<u16, ShardAssignment>,
}
