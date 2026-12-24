//! Minimal single-node stubs for `cluster`, `sharding`, and `sync` when
//! `solidb-sdbql` is built without the `cluster` feature (e.g. `wasm32`).

pub mod cluster {
    pub mod http {
        pub fn cluster_scheme() -> &'static str {
            "http"
        }
    }
}

pub mod sync {
    pub use protocol::Operation;

    pub mod protocol {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Operation {
            Insert,
            Update,
            Delete,
            CreateCollection,
            DropCollection,
            CreateIndex,
            DropIndex,
            PublishView,
        }
    }

    pub mod log {
        use super::protocol::Operation;

        #[derive(Debug, Clone)]
        pub struct LogEntry {
            pub sequence: u64,
            pub node_id: String,
            pub database: String,
            pub collection: String,
            pub operation: Operation,
            pub key: String,
            pub data: Option<Vec<u8>>,
            pub timestamp: u64,
            pub origin_sequence: Option<u64>,
        }

        impl LogEntry {
            pub fn new_op<C: Into<String>, K: Into<String>>(
                database: &str,
                collection: C,
                operation: Operation,
                key: K,
                data: Option<Vec<u8>>,
            ) -> Self {
                Self {
                    sequence: 0,
                    node_id: String::new(),
                    database: database.to_string(),
                    collection: collection.into(),
                    operation,
                    key: key.into(),
                    data,
                    timestamp: 0,
                    origin_sequence: None,
                }
            }
        }

        #[derive(Debug, Clone)]
        pub struct SyncLog;

        impl SyncLog {
            pub fn is_active(&self) -> bool {
                false
            }
            pub fn watch(&self) -> Option<()> {
                None
            }
            pub fn append(&self, _entry: LogEntry) -> u64 {
                0
            }
            pub fn append_batch(&self, _entries: Vec<LogEntry>) -> u64 {
                0
            }
            pub fn log_document_op<K: Into<String>>(
                &self,
                _database: &str,
                _collection: &str,
                _operation: Operation,
                _key: K,
                _data: Option<Vec<u8>>,
            ) {
            }
        }
    }

    pub mod columnar {
        use crate::storage::{ColumnarCollection, Database};
        use crate::DbResult;
        use serde_json::Value;

        pub fn insert(
            db: &Database,
            _log: Option<&super::log::SyncLog>,
            name: &str,
            rows: Vec<Value>,
        ) -> DbResult<Vec<String>> {
            let col = ColumnarCollection::load(name.to_string(), &db.name, db.db_arc())?;
            col.insert_rows(rows)
        }
    }
}

pub mod sharding {
    pub use coordinator::ShardCoordinator;

    pub mod coordinator {
        use crate::{DbError, DbResult};
        use serde_json::Value;
        use std::collections::HashMap;

        pub use solidb_types::CollectionShardConfig;

        #[derive(Debug, Clone)]
        pub struct ShardTable {
            pub num_shards: u16,
            pub assignments: HashMap<u16, ShardAssignment>,
        }

        #[derive(Debug, Clone)]
        pub struct ShardAssignment {
            pub primary_node: String,
            pub replica_nodes: Vec<String>,
        }

        pub struct ShardCoordinator;

        impl ShardCoordinator {
            pub fn my_node_id(&self) -> String {
                "local".to_string()
            }
            pub fn get_node_api_address(&self, _node: &str) -> Option<String> {
                None
            }
            pub fn cluster_secret(&self) -> String {
                String::new()
            }
            pub fn get_shard_table(&self, _db: &str, _coll: &str) -> Option<ShardTable> {
                None
            }
            pub async fn get(&self, _db: &str, _coll: &str, _key: &str) -> DbResult<Value> {
                Err(DbError::OperationNotSupported(
                    "sharding is disabled in embedded/wasm build".to_string(),
                ))
            }
            pub async fn insert_batch(
                &self,
                _db: &str,
                _coll: &str,
                _config: &CollectionShardConfig,
                _docs: Vec<Value>,
            ) -> DbResult<(usize, usize)> {
                Err(DbError::OperationNotSupported(
                    "sharding is disabled in embedded/wasm build".to_string(),
                ))
            }
            pub async fn insert(
                &self,
                _db: &str,
                _coll: &str,
                _config: &CollectionShardConfig,
                _doc: Value,
            ) -> DbResult<Value> {
                Err(DbError::OperationNotSupported(
                    "sharding is disabled in embedded/wasm build".to_string(),
                ))
            }
            pub async fn update(
                &self,
                _db: &str,
                _coll: &str,
                _config: &CollectionShardConfig,
                _key: &str,
                _doc: Value,
            ) -> DbResult<Value> {
                Err(DbError::OperationNotSupported(
                    "sharding is disabled in embedded/wasm build".to_string(),
                ))
            }
            pub async fn replace(
                &self,
                _db: &str,
                _coll: &str,
                _config: &CollectionShardConfig,
                _key: &str,
                _doc: Value,
            ) -> DbResult<Value> {
                Err(DbError::OperationNotSupported(
                    "sharding is disabled in embedded/wasm build".to_string(),
                ))
            }
            pub async fn update_guarded(
                &self,
                _db: &str,
                _coll: &str,
                _config: &CollectionShardConfig,
                _key: &str,
                _doc: Value,
                _expected_rev: Option<&str>,
            ) -> DbResult<Option<Value>> {
                Err(DbError::OperationNotSupported(
                    "sharding is disabled in embedded/wasm build".to_string(),
                ))
            }
            pub async fn delete(
                &self,
                _db: &str,
                _coll: &str,
                _config: &CollectionShardConfig,
                _key: &str,
            ) -> DbResult<()> {
                Err(DbError::OperationNotSupported(
                    "sharding is disabled in embedded/wasm build".to_string(),
                ))
            }
            #[allow(clippy::too_many_arguments)]
            pub async fn search_vectors(
                &self,
                _db: &str,
                _coll: &str,
                _index: &str,
                _vector: &[f32],
                _k: usize,
                _overfetch: usize,
                _ef: Option<usize>,
                _filter: &serde_json::Map<String, Value>,
            ) -> DbResult<Vec<(Value, f32)>> {
                Err(DbError::OperationNotSupported(
                    "sharded vector search is disabled in embedded/wasm build".to_string(),
                ))
            }
        }
    }

    pub mod columnar {
        use super::coordinator::ShardCoordinator;
        use crate::storage::columnar::ColumnarShards;
        use crate::storage::{ColumnarCollection, Database};
        use crate::{DbError, DbResult};
        use serde_json::{Map, Value};

        pub type IdRow = (String, Map<String, Value>);

        pub fn physical(name: &str, shard: u16) -> String {
            format!("{name}_s{shard}")
        }

        pub fn insert(
            _coord: Option<&ShardCoordinator>,
            _db: &Database,
            _name: &str,
            _rows: Vec<Value>,
        ) -> DbResult<Vec<String>> {
            Err(DbError::OperationNotSupported(
                "sharded columnar is disabled in embedded/wasm build".to_string(),
            ))
        }

        pub fn gather(
            _coord: Option<&ShardCoordinator>,
            _db: &Database,
            _name: &str,
            _shards: &ColumnarShards,
        ) -> DbResult<Vec<IdRow>> {
            Err(DbError::OperationNotSupported(
                "sharded columnar is disabled in embedded/wasm build".to_string(),
            ))
        }

        pub fn fold_shard(
            _coord: Option<&ShardCoordinator>,
            _db: &Database,
            _name: &str,
            _shards: &ColumnarShards,
            _shard: u16,
            _request: &Value,
            _local: impl FnOnce(&ColumnarCollection) -> DbResult<Vec<u8>>,
        ) -> DbResult<Vec<u8>> {
            Err(DbError::OperationNotSupported(
                "sharded columnar is disabled in embedded/wasm build".to_string(),
            ))
        }
    }
}
