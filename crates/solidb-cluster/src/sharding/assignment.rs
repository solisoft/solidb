//! Shard assignment and routing logic

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

/// Route a key to a shard ID using consistent hashing
pub fn route_key(key: &str, num_shards: u16) -> u16 {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    let hash = hasher.finish();
    (hash % u64::from(num_shards)) as u16
}

/// Get replica nodes for a given key and config
pub fn get_replicas_for_key(
    key: &str,
    assignments: &HashMap<u16, crate::sharding::ShardAssignment>,
) -> Vec<String> {
    let num_shards = assignments.len() as u16;
    let shard_id = route_key(key, num_shards);
    if let Some(assignment) = assignments.get(&shard_id) {
        let mut replicas = vec![assignment.primary_node.clone()];
        replicas.extend(assignment.replica_nodes.clone());
        replicas
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sharding::ShardAssignment;

    #[test]
    fn a_key_routes_to_one_shard_and_its_holders() {
        for n in [1u16, 3, 8] {
            for k in ["a", "b", "zz", ""] {
                let s = route_key(k, n);
                assert!(s < n);
                assert_eq!(s, route_key(k, n), "stable");
            }
        }
        let assignments: HashMap<u16, ShardAssignment> = (0..3)
            .map(|s| {
                (
                    s,
                    ShardAssignment {
                        shard_id: s,
                        primary_node: format!("p{s}"),
                        replica_nodes: vec![format!("r{s}")],
                    },
                )
            })
            .collect();
        let s = route_key("k", 3);
        assert_eq!(
            get_replicas_for_key("k", &assignments),
            vec![format!("p{s}"), format!("r{s}")]
        );
        // One assignment, for a shard the key does not route to.
        let lone: HashMap<u16, ShardAssignment> = [(
            7,
            ShardAssignment {
                shard_id: 7,
                primary_node: "p".into(),
                replica_nodes: vec![],
            },
        )]
        .into_iter()
        .collect();
        assert!(get_replicas_for_key("k", &lone).is_empty());
    }
}
