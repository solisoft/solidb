//! Unique values on a cluster (card #1075).
//!
//! `Collection::check_unique_constraints` looks at this node's data. Two
//! nodes could each insert the same value, both pass, and replication then
//! stored both documents everywhere. On a cluster the server registers an
//! arbiter per engine: once a value passed the local check, the arbiter has
//! the writer node claim it for the document (`server::unique_claims`),
//! refusing a value another document holds there or claimed through
//! another node and that has not been replicated yet.

use super::RocksDb as DB;
use crate::error::DbResult;
use dashmap::DashMap;
use once_cell::sync::Lazy;
use serde_json::Value;
use std::sync::Arc;

/// A claim for the unique values of one document.
pub struct Claim<'a> {
    /// The collection, `db:coll`.
    pub collection: &'a str,
    pub key: &'a str,
    /// The document as it will be stored (its unique fields are read off it).
    pub document: &'a Value,
    /// One token per unique index the document has a value for
    /// (`Collection::unique_tokens`).
    pub tokens: Vec<String>,
}

pub type Arbiter = Arc<dyn Fn(&Claim<'_>) -> DbResult<()> + Send + Sync>;

static ARBITERS: Lazy<DashMap<usize, Arbiter>> = Lazy::new(DashMap::new);

/// Have `arbiter` claim, for `db`, every unique value a write takes.
pub fn set(db: &Arc<DB>, arbiter: Arbiter) {
    ARBITERS.insert(Arc::as_ptr(db) as usize, arbiter);
}

/// The arbiter of `db`, when one is set and the write is not a replicated
/// one (`foreign_keys::unchecked`: what a peer sends was claimed there).
pub(crate) fn of(db: &Arc<DB>) -> Option<Arbiter> {
    if super::foreign_keys::is_unchecked() {
        return None;
    }
    ARBITERS
        .get(&(Arc::as_ptr(db) as usize))
        .map(|a| Arc::clone(&a))
}
