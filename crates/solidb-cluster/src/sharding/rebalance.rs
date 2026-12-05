//! Shard rebalancing operations
//!
//! The helpers `ShardCoordinator::rebalance` uses around a reshard: the
//! pause healing takes after one, and the broadcast of removed shards.

#![allow(
    clippy::too_many_arguments,
    clippy::type_complexity,
    clippy::result_large_err
)]

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, RwLock,
};

use crate::cluster::manager::ClusterManager;
use crate::storage::http_client::get_http_client;
use crate::DbError;

/// Check if we recently completed resharding (to avoid aggressive healing)
pub fn check_recent_resharding(
    is_rebalancing: &AtomicBool,
    last_reshard_time: &RwLock<Option<std::time::Instant>>,
) -> bool {
    // Check if we're currently rebalancing
    if is_rebalancing.load(Ordering::SeqCst) {
        return true;
    }

    // Check if resharding completed within the last 10 seconds
    // This gives the cluster time to stabilize before healing runs
    if let Ok(last_time) = last_reshard_time.read() {
        if let Some(instant) = *last_time {
            let elapsed = instant.elapsed();
            if elapsed.as_secs() < 10 {
                tracing::debug!("check_recent_resharding: resharding completed {}s ago, still in stabilization period", elapsed.as_secs());
                return true;
            }
        }
    }

    false
}

/// Record that resharding has completed - used to prevent aggressive healing
pub fn mark_reshard_completed(last_reshard_time: &RwLock<Option<std::time::Instant>>) {
    if let Ok(mut last_time) = last_reshard_time.write() {
        *last_time = Some(std::time::Instant::now());
        tracing::info!("RESHARD: Marked resharding as completed, delaying healing for 10 seconds");
    }
}

/// Broadcast reshard requests for removed shards to all nodes
pub async fn broadcast_reshard_removed_shards(
    cluster_manager: &Option<Arc<ClusterManager>>,
    cluster_secret: &str,
    db_name: &str,
    coll_name: &str,
    old_shards: u16,
    new_shards: u16,
) -> Result<(), DbError> {
    let mgr = match cluster_manager {
        Some(m) => m,
        None => return Ok(()), // Single node, no broadcast needed
    };

    let client = get_http_client();

    // For each removed shard, broadcast reshard request to all nodes
    for removed_shard_id in new_shards..old_shards {
        tracing::info!(
            "BROADCAST: Sending reshard requests for removed shard {}_s{} to all nodes",
            coll_name,
            removed_shard_id
        );

        for member in mgr.state().get_all_members() {
            let node_id = &member.node.id;
            let addr = &member.node.api_address;

            let request = serde_json::json!({
                "database": db_name,
                "collection": coll_name,
                "old_shards": old_shards,
                "new_shards": new_shards,
                "removed_shard_id": removed_shard_id
            });

            let url = crate::cluster::http::peer_url(addr, "/_api/cluster/reshard");

            match tokio::time::timeout(
                std::time::Duration::from_secs(30),
                client
                    .post(&url)
                    .header("X-Cluster-Secret", cluster_secret)
                    .json(&request)
                    .send(),
            )
            .await
            {
                Ok(Ok(response)) => {
                    if response.status().is_success() {
                        tracing::debug!(
                            "BROADCAST: Successfully sent reshard request to {} for shard {}",
                            node_id,
                            removed_shard_id
                        );
                    } else {
                        tracing::warn!(
                            "BROADCAST: Failed to send reshard request to {}: status {}",
                            node_id,
                            response.status()
                        );
                    }
                }
                Ok(Err(e)) => {
                    tracing::error!(
                        "BROADCAST: Failed to send reshard request to {}: {}",
                        node_id,
                        e
                    );
                }
                Err(_) => {
                    tracing::error!(
                        "BROADCAST: Timeout sending reshard request to {} for shard {}",
                        node_id,
                        removed_shard_id
                    );
                }
            }
        }
    }

    Ok(())
}
