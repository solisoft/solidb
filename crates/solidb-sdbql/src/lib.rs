//! SDBQL query language (lexer, parser, AST, executor, builtins, query cache)
//! and graph analytics engine for SoliDB.

#[cfg(feature = "cluster")]
pub use solidb_cluster::{cluster, sharding, sync};
#[cfg(not(feature = "cluster"))]
mod no_cluster;
#[cfg(not(feature = "cluster"))]
pub use no_cluster::{cluster, sharding, sync};
pub use solidb_storage::{observability, storage, transaction};
pub use solidb_types::{error, DbError, DbResult};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use std::time::Instant;
#[cfg(target_arch = "wasm32")]
pub(crate) use web_time::Instant;

pub mod graph;
pub mod sdbql;

pub use sdbql::{parse, BindVars, QueryExecutor, QueryExplain};
