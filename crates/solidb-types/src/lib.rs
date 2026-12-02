//! Shared core types, error definitions, and pure utilities for SoliDB.
//!
//! This leaf crate sits at the bottom of the workspace DAG and has no
//! dependency on storage, SDBQL, cluster, or HTTP layers (aside from the
//! optional `http` feature providing `axum::response::IntoResponse` for
//! [`DbError`]).

pub mod blob;
pub mod cluster;
pub mod crypto;
pub mod datetime;
pub mod delta;
pub mod error;
pub mod exact_sum;
pub mod golden;
pub mod shard;
pub mod ssrf;
pub mod text;

pub use blob::{record_chunk_layout, CHUNK_SIZES_FIELD, CHUNK_SIZE_FIELD};
pub use cluster::ClusterConfig;
pub use crypto::constant_time_eq;
pub use datetime::{number_to_epoch_ms, parse_date_str, ParsedDate, SECONDS_EPOCH_THRESHOLD};
pub use delta::{apply_patch, JsonPatch, PatchError, PatchOperation};
pub use error::{DbError, DbResult};
pub use exact_sum::ExactSum;
pub use shard::{CollectionShardConfig, ShardAssignment, ShardTable};
pub use text::{stringify, text_of, write_value};
