pub use solidb_cli as cli;
pub use solidb_cluster::cluster;
#[cfg(unix)]
pub mod daemon;
pub mod driver;
pub mod error;
pub mod fd_limit;
pub use solidb_sdbql::graph;
pub use solidb_storage::observability;
pub mod queue;
pub mod scripting;
pub use solidb_sdbql::sdbql;
pub mod server;
pub use solidb_cluster::sharding;
pub use solidb_sql as sql;
pub use solidb_storage::storage;
pub use solidb_storage::transaction;
pub mod triggers;
pub mod ttl;

// Synchronization module (new architecture)
pub use solidb_cluster::sync;

// Stream Processing module
pub mod stream;

// Schema validation module
pub use storage::schema::{
    CollectionSchema as JsonSchema, SchemaCompilationError, SchemaValidationError,
    SchemaValidationMode, SchemaValidator, ValidationResult, ValidationViolation,
};

pub use error::{DbError, DbResult};
pub use sdbql::{parse, BindVars, QueryExecutor, QueryExplain};
pub use server::create_router;
pub use storage::{
    distance_meters,
    // Columnar storage types
    AggregateOp,
    Collection,
    ColumnDef,
    ColumnFilter,
    ColumnType,
    ColumnarCollection,
    ColumnarCollectionMeta,
    ColumnarStats,
    CompressionType,
    Document,
    GeoIndex,
    GeoIndexStats,
    GeoPoint,
    Index,
    IndexStats,
    IndexType,
    StorageEngine,
    TtlIndex,
    TtlIndexStats,
};
pub use transaction::{
    manager::TransactionManager, IsolationLevel, Operation, Transaction, TransactionId,
    TransactionState,
};
