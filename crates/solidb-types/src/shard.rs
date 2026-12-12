use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Configuration for sharding a collection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct CollectionShardConfig {
    pub num_shards: u16,
    pub shard_key: String,
    pub replication_factor: u16,
    /// Each document kept in the zone of one of its values (card #1130).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zones: Option<ZoneRouting>,
}

/// Where a zoned collection keeps each document (card #1130): its `field`
/// names a value (`"FR"`), `map` the zone of each value (`"FR" ->
/// "eu-ovh"`), `default` the zone of any other value. The value is also
/// the start of the document's key (`FR:…`), so that a key alone finds its
/// shard. The shards are split evenly between the zones, in the order of
/// [`ZoneRouting::names`], and a shard's copies stay on the nodes of its
/// zone.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ZoneRouting {
    pub field: String,
    pub map: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

/// Between a zone value and the rest of a zoned document's key.
pub const ZONE_KEY_SEPARATOR: char = ':';

impl ZoneRouting {
    /// The zones, sorted, each once.
    pub fn names(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .map
            .values()
            .cloned()
            .chain(self.default.iter().cloned())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// The zone of a value, `None` when it has none.
    pub fn zone_of_value(&self, value: &str) -> Option<&str> {
        self.map
            .get(value)
            .map(String::as_str)
            .or(self.default.as_deref())
    }

    /// The value a key starts with (`FR` of `FR:42`).
    pub fn value_of_key(key: &str) -> Option<&str> {
        key.split_once(ZONE_KEY_SEPARATOR).map(|(v, _)| v)
    }

    /// The zone of the document with this key.
    pub fn zone_of_key(&self, key: &str) -> Option<&str> {
        match Self::value_of_key(key) {
            Some(value) => self.zone_of_value(value),
            None => self.default.as_deref(),
        }
    }

    /// Shards per zone, `num_shards` being a multiple of the zone count.
    pub fn shards_per_zone(&self, num_shards: u16) -> u16 {
        let zones = self.names().len().max(1) as u16;
        (num_shards / zones).max(1)
    }

    /// The zone of a shard.
    pub fn zone_of_shard(&self, shard: u16, num_shards: u16) -> Option<String> {
        let names = self.names();
        let index = (shard / self.shards_per_zone(num_shards)) as usize;
        names.get(index).cloned()
    }

    /// The shard of a key: one of its zone's, by the key's hash. A key of
    /// no zone goes to the first zone's shards (it is refused before it is
    /// written; this keeps the route total).
    pub fn shard_of_key(&self, key: &str, num_shards: u16, hash: u64) -> u16 {
        let per_zone = self.shards_per_zone(num_shards);
        let index = self
            .zone_of_key(key)
            .and_then(|zone| self.names().iter().position(|n| n == zone))
            .unwrap_or(0) as u16;
        index * per_zone + (hash % per_zone as u64) as u16
    }

    /// The key of a new document, which starts with its zone value (card
    /// #1130): given, it must start with the document's value; absent, it
    /// is `<value>:<fresh>`. A document without the field takes it from
    /// its key; one with neither goes to the default zone, or is refused
    /// when there is none. A value of no zone is refused.
    pub fn key_for(
        &self,
        doc: &mut serde_json::Value,
        fresh: impl FnOnce() -> String,
    ) -> Result<String, String> {
        let value = match doc.get(&self.field) {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(v)) => Some(v.clone()),
            Some(other) => {
                return Err(format!(
                    "'{}' decides the document's zone and must be a string, not {other}",
                    self.field
                ))
            }
        };
        let given = doc.get("_key").and_then(|k| k.as_str()).map(str::to_string);
        let prefix = given
            .as_deref()
            .and_then(Self::value_of_key)
            .map(str::to_string);
        let value = match (value, prefix) {
            (Some(v), Some(p)) if v != p => {
                return Err(format!(
                    "the key '{}' must start with '{v}{ZONE_KEY_SEPARATOR}', the document's '{}'",
                    given.unwrap_or_default(),
                    self.field
                ))
            }
            (Some(v), _) => Some(v),
            (None, Some(p)) if self.map.contains_key(&p) => Some(p),
            (None, _) => None,
        };
        if let Some(v) = &value {
            if v.is_empty() || v.contains(ZONE_KEY_SEPARATOR) {
                return Err(format!(
                    "'{}' value '{v}' cannot start a key (empty, or holds '{ZONE_KEY_SEPARATOR}')",
                    self.field
                ));
            }
            if self.zone_of_value(v).is_none() {
                return Err(format!("'{}' value '{v}' has no zone", self.field));
            }
        } else if self.default.is_none() {
            return Err(format!(
                "a document of this collection needs '{}': it decides its zone",
                self.field
            ));
        }
        let key = match (given, &value) {
            (Some(k), Some(v)) if Self::value_of_key(&k).is_none() => {
                return Err(format!(
                    "the key '{k}' must start with '{v}{ZONE_KEY_SEPARATOR}', the document's '{}'",
                    self.field
                ))
            }
            (Some(k), _) => k,
            (None, Some(v)) => format!("{v}{ZONE_KEY_SEPARATOR}{}", fresh()),
            (None, None) => fresh(),
        };
        if let (Some(v), Some(obj)) = (&value, doc.as_object_mut()) {
            obj.insert(self.field.clone(), serde_json::Value::String(v.clone()));
            obj.insert("_key".to_string(), serde_json::Value::String(key.clone()));
        } else if let Some(obj) = doc.as_object_mut() {
            obj.insert("_key".to_string(), serde_json::Value::String(key.clone()));
        }
        Ok(key)
    }

    /// Why a write to the document `key` cannot set what `doc` sets: its
    /// field may change only to a value of the same zone, since the
    /// document stays where its key puts it (card #1130).
    pub fn check_change(&self, key: &str, doc: &serde_json::Value) -> Result<(), String> {
        let Some(value) = doc.get(&self.field) else {
            return Ok(());
        };
        let Some(value) = value.as_str() else {
            return Err(format!(
                "'{}' decides the document's zone and must be a string",
                self.field
            ));
        };
        let here = self.zone_of_key(key);
        let there = self.zone_of_value(value);
        if there.is_none() || there != here {
            return Err(format!(
                "'{}' cannot move the document '{key}' to another zone ({} to {}): insert it \
                 again under a key starting with '{value}{ZONE_KEY_SEPARATOR}', then remove this one",
                self.field,
                here.unwrap_or("none"),
                there.unwrap_or("none")
            ));
        }
        Ok(())
    }

    /// Why this routing cannot shard a collection into `num_shards`.
    pub fn check(&self, num_shards: u16, shard_key: &str) -> Result<(), String> {
        if self.field.is_empty() || self.field.starts_with('_') {
            return Err("zones.field must name a document attribute".to_string());
        }
        if self.map.is_empty() && self.default.is_none() {
            return Err("zones needs a map of values to zones, or a default zone".to_string());
        }
        if let Some(bad) = self
            .map
            .keys()
            .find(|v| v.is_empty() || v.contains(ZONE_KEY_SEPARATOR))
        {
            return Err(format!(
                "zone value '{bad}' cannot start a key (empty, or holds '{ZONE_KEY_SEPARATOR}')"
            ));
        }
        if shard_key != "_key" {
            return Err(
                "a zoned collection is sharded by _key (its key starts with its zone value)"
                    .to_string(),
            );
        }
        let zones = self.names().len() as u16;
        if num_shards < zones || !num_shards.is_multiple_of(zones) {
            return Err(format!(
                "numShards ({num_shards}) must be a multiple of the zone count ({zones}): the \
                 shards are split evenly between the zones"
            ));
        }
        Ok(())
    }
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
    /// The collection's zones: each shard's copies stay on the nodes of
    /// its zone (card #1130).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zones: Option<ZoneRouting>,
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

#[cfg(test)]
mod zone_tests {
    use super::*;

    fn zones() -> ZoneRouting {
        ZoneRouting {
            field: "country".to_string(),
            map: [("FR", "eu"), ("DE", "eu"), ("US", "us")]
                .into_iter()
                .map(|(v, z)| (v.to_string(), z.to_string()))
                .collect(),
            default: Some("eu".to_string()),
        }
    }

    #[test]
    fn each_key_goes_to_a_shard_of_its_zone() {
        let z = zones();
        assert_eq!(z.names(), vec!["eu", "us"]);
        // 4 shards: s0, s1 in eu, s2, s3 in us.
        for hash in 0..10u64 {
            assert!(z.shard_of_key("FR:1", 4, hash) < 2);
            assert!(z.shard_of_key("DE:1", 4, hash) < 2);
            assert!(z.shard_of_key("US:1", 4, hash) >= 2);
            // An unmapped value and a key without one: the default zone.
            assert!(z.shard_of_key("JP:1", 4, hash) < 2);
            assert!(z.shard_of_key("plain", 4, hash) < 2);
        }
        assert_eq!(z.zone_of_shard(0, 4).as_deref(), Some("eu"));
        assert_eq!(z.zone_of_shard(3, 4).as_deref(), Some("us"));
    }

    #[test]
    fn a_key_starts_with_its_zone_value() {
        let z = zones();
        let mut doc = serde_json::json!({"country": "FR", "name": "a"});
        assert_eq!(z.key_for(&mut doc, || "1".into()).unwrap(), "FR:1");
        assert_eq!(doc["_key"], "FR:1");
        // The field from the key.
        let mut doc = serde_json::json!({"_key": "US:7"});
        assert_eq!(z.key_for(&mut doc, || "x".into()).unwrap(), "US:7");
        assert_eq!(doc["country"], "US");
        // A key that disagrees, a key without the value.
        assert!(z
            .key_for(
                &mut serde_json::json!({"_key": "US:7", "country": "FR"}),
                || "x".into()
            )
            .is_err());
        assert!(z
            .key_for(
                &mut serde_json::json!({"_key": "7", "country": "FR"}),
                || "x".into()
            )
            .is_err());
        // No field: the default zone, a plain key.
        let mut doc = serde_json::json!({"name": "b"});
        assert_eq!(z.key_for(&mut doc, || "9".into()).unwrap(), "9");
        // Without a default, a value of no zone and a missing one are refused.
        let strict = ZoneRouting {
            default: None,
            ..zones()
        };
        assert!(strict
            .key_for(&mut serde_json::json!({"country": "JP"}), || "x".into())
            .is_err());
        assert!(strict
            .key_for(&mut serde_json::json!({"name": "c"}), || "x".into())
            .is_err());
    }

    #[test]
    fn a_document_stays_in_its_zone() {
        let z = zones();
        assert!(z
            .check_change("FR:1", &serde_json::json!({"country": "DE"}))
            .is_ok());
        assert!(z
            .check_change("FR:1", &serde_json::json!({"name": "x"}))
            .is_ok());
        assert!(z
            .check_change("FR:1", &serde_json::json!({"country": "US"}))
            .is_err());
    }

    #[test]
    fn a_shard_count_must_split_evenly() {
        let z = zones();
        assert!(z.check(4, "_key").is_ok());
        assert!(z.check(3, "_key").is_err());
        assert!(z.check(1, "_key").is_err());
        assert!(z.check(4, "country").is_err());
    }
}

/// Physical collections have the exact suffix emitted by the shard router.
pub fn physical_shard_name(name: &str) -> bool {
    name.rsplit_once("_s").is_some_and(|(base, suffix)| {
        !base.is_empty()
            && suffix
                .parse::<u16>()
                .is_ok_and(|id| id.to_string() == suffix)
    })
}

#[test]
fn shard_suffix_must_be_a_canonical_number() {
    assert!(physical_shard_name("order_sales_s12"));
    for name in [
        "order_sales2026",
        "orders2026",
        "order_sales",
        "events",
        "events_s01",
        "events_s",
    ] {
        assert!(!physical_shard_name(name));
    }
}
