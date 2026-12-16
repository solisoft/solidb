//! SoliDB Rust Client
//!
//! High-performance native driver client for SoliDB with HTTP and TCP transport support.
//! Includes offline-first synchronization capabilities.
//!
//! # HTTP Example (Default)
//!
//! ```rust,no_run
//! use solidb_client::{SoliDBClientBuilder, HttpClient};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), solidb_client::DriverError> {
//!     let client = SoliDBClientBuilder::new("http://localhost:6745")
//!         .auth("mydb", "admin", "password")
//!         .build_http()
//!         .await?;
//!
//!     let databases = client.list_databases().await?;
//!     println!("Databases: {:?}", databases);
//!     Ok(())
//! }
//! ```
//!
//! # Offline Sync Example
//!
//! ```rust,no_run
//! use solidb_client::{SoliDBClientBuilder, SyncManager, SyncConfig, LocalStore};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//!     // Create client and sync manager
//!     let client = SoliDBClientBuilder::new("http://localhost:6745")
//!         .build_http()
//!         .await?;
//!     
//!     let local_store = LocalStore::open_default("myapp", "device-123".to_string())?;
//!     let mut sync = SyncManager::new(local_store, client, SyncConfig::default());
//!     sync.start().await;
//!     
//!     // Works offline!
//!     sync.save_document("docs", "doc-1", &serde_json::json!({"title": "Hello"})).await?;
//!     
//!     Ok(())
//! }
//! ```

pub mod client;
pub mod protocol;
pub mod sync;

// Mobile FFI module - for iOS and Android bindings (requires 'mobile' feature)
#[cfg(feature = "mobile")]
pub mod mobile_ffi;

pub use client::TransactionOutcome;
pub use client::{
    HttpClient, QueryStats, QueryWithStats, SoliDBClient, SoliDBClientBuilder, Transport,
};
pub use protocol::{Command, DriverError, Response, TransactionStep};
pub use sync::{LocalStore, PendingChange, SyncCommand, SyncConfig, SyncManager, SyncResult};

// Re-export mobile types when building for mobile
#[cfg(feature = "mobile")]
pub use mobile_ffi::{SyncConfig as MobileSyncConfig, SyncManager as MobileSyncManager, UniFfiTag};

/// Interpret a commit result without mistaking a lost reply for a rollback.
/// Only an explicit pre-commit refusal proves this attempt was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitOutcome {
    Confirmed,
    Rejected,
    Unknown,
}
impl CommitOutcome {
    pub fn from_result(result: &Result<(), DriverError>) -> Self {
        match result {
            Ok(()) => Self::Confirmed,
            Err(DriverError::TransactionError(m)) if m.starts_with("COMMIT_REJECTED: ") => {
                Self::Rejected
            }
            Err(_) => Self::Unknown,
        }
    }
}

#[test]
fn commit_outcomes_are_conservative() {
    use CommitOutcome::*;
    assert_eq!(CommitOutcome::from_result(&Ok(())), Confirmed);
    assert_eq!(
        CommitOutcome::from_result(&Err(DriverError::TransactionError(
            "COMMIT_REJECTED: lease".into()
        ))),
        Rejected
    );
    for e in [
        DriverError::TransactionError("COMMIT_UNKNOWN: timeout".into()),
        DriverError::ConnectionError("lost".into()),
        DriverError::TransactionError("transaction not found".into()),
    ] {
        assert_eq!(CommitOutcome::from_result(&Err(e)), Unknown);
    }
}
