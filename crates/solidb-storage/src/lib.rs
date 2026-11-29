//! Document, columnar, time-series, vector/HNSW storage engine, ACID
//! transactions, and trace-context propagation for SoliDB.

pub use solidb_types::error;
pub mod observability;
pub mod storage;
pub mod transaction;

pub use error::{DbError, DbResult};
pub use storage::schema::{
    CollectionSchema as JsonSchema, SchemaCompilationError, SchemaValidationError,
    SchemaValidationMode, SchemaValidator, ValidationResult, ValidationViolation,
};
pub use storage::{
    distance_meters, AggregateOp, Collection, ColumnDef, ColumnFilter, ColumnType,
    ColumnarCollection, ColumnarCollectionMeta, ColumnarStats, CompressionType, Document, GeoIndex,
    GeoIndexStats, GeoPoint, Index, IndexStats, IndexType, StorageEngine, TtlIndex, TtlIndexStats,
};
pub use transaction::{
    manager::TransactionManager, IsolationLevel, Operation, Transaction, TransactionId,
    TransactionState,
};
