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
    /// Bumped by the node that decides placement (the elected writer) at
    /// every change; a node takes a table only if it is newer than the one
    /// it has (card #1093).
    #[serde(default)]
    pub version: u64,
    /// Per shard, nodes being filled before they become replicas: they
    /// receive every write, are never read from nor promoted (cards #1092,
    /// #1094).
    #[serde(default)]
    pub syncing: HashMap<u16, Vec<String>>,
    /// Writes refused while the documents move to a new shard count
    /// (card #1095).
    #[serde(default)]
    pub frozen: bool,
}

impl ShardTable {
    /// Every node that holds or is receiving `shard`.
    pub fn holders(&self, shard: u16) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(a) = self.assignments.get(&shard) {
            out.push(a.primary_node.clone());
            out.extend(a.replica_nodes.iter().cloned());
        }
        if let Some(s) = self.syncing.get(&shard) {
            out.extend(s.iter().cloned());
        }
        out.dedup();
        out
    }
}
