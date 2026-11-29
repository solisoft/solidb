//! Unified capability bitflags for a [`Collection`].
//!
//! Write-side fast paths (`holds_documents_only` in `crud.rs`, `raw_write_ready`
//! in `raw_insert.rs`) previously re-derived overlapping sets of checks against
//! collection metadata, sometimes scanning KV index definitions repeatedly.
//! [`CollectionCaps`] captures every write-relevant capability in one compact
//! `u32` mask computed from the cached [`IndexMetaSnapshot`] and collection
//! state so all write paths share a single source of truth.

use super::*;
use crate::storage::collection::index_meta::IndexMetaSnapshot;
use std::sync::Arc;

/// Compact capability bitmask describing what a collection maintains on writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct CollectionCaps(u32);

impl CollectionCaps {
    pub const EMPTY: Self = Self(0);
    /// Collection type is `"blob"`.
    pub const BLOB: Self = Self(1 << 0);
    /// Collection type is neither `"document"` nor `"timeseries"` (e.g. edge, blob).
    pub const NON_DOC_OR_TS: Self = Self(1 << 1);
    /// Collection has a JSON schema (`stored_schema().is_some()`).
    pub const SCHEMA: Self = Self(1 << 2);
    /// Collection has field rules (`!meta.rules.is_empty()`).
    pub const FIELD_RULES: Self = Self(1 << 3);
    /// Collection tracks document version history (`is_versioned()`).
    pub const VERSIONING: Self = Self(1 << 4);
    /// Collection declares one or more gapless counter fields.
    pub const COUNTERS: Self = Self(1 << 5);
    /// Collection participates in any foreign key (child or parent).
    pub const FOREIGN_KEYS: Self = Self(1 << 6);
    /// Collection has at least one non-vector secondary index (hash/persistent/geo/fulltext/ttl).
    pub const SECONDARY_INDEXES: Self = Self(1 << 7);
    /// Collection has at least one vector index.
    pub const VECTOR_INDEXES: Self = Self(1 << 8);
    /// Collection has active changefeed / live-query subscribers.
    pub const CHANGE_SUBSCRIBERS: Self = Self(1 << 9);

    /// Capabilities that prevent `write_existing_batch` from taking the
    /// documents-only shortcut (`holds_documents_only`).
    pub const DOCUMENTS_ONLY_BLOCKERS: Self = Self(
        Self::BLOB.0
            | Self::COUNTERS.0
            | Self::FOREIGN_KEYS.0
            | Self::VERSIONING.0
            | Self::VECTOR_INDEXES.0
            | Self::CHANGE_SUBSCRIBERS.0
            | Self::SECONDARY_INDEXES.0,
    );

    /// Capabilities that prevent a driver write from taking the zero-decode
    /// raw write path (`raw_write_ready`). Note that `FIELD_RULES` and
    /// `SECONDARY_INDEXES` stay allowed on the raw path (checked on
    /// `indexed_view`), and `FOREIGN_KEYS` is checked separately for whether
    /// all outgoing FK fields are covered by `meta.read_fields`.
    pub const RAW_WRITE_BLOCKERS: Self = Self(
        Self::NON_DOC_OR_TS.0
            | Self::SCHEMA.0
            | Self::VERSIONING.0
            | Self::COUNTERS.0
            | Self::VECTOR_INDEXES.0,
    );

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

impl Collection {
    /// Snapshot the write-relevant capabilities of this collection together
    /// with its cached [`IndexMetaSnapshot`] (single cache lookup, no per-index
    /// KV prefix scans).
    pub(crate) fn capabilities(&self) -> (CollectionCaps, Option<Arc<IndexMetaSnapshot>>) {
        let mut caps = CollectionCaps::EMPTY;
        {
            let ty = self.collection_type.read();
            match ty.as_str() {
                "document" | "timeseries" => {}
                "blob" => {
                    caps.insert(CollectionCaps::BLOB);
                    caps.insert(CollectionCaps::NON_DOC_OR_TS);
                }
                _ => {
                    caps.insert(CollectionCaps::NON_DOC_OR_TS);
                }
            }
        }
        if self.stored_schema().is_some() {
            caps.insert(CollectionCaps::SCHEMA);
        }
        if self.is_versioned() {
            caps.insert(CollectionCaps::VERSIONING);
        }
        if !self.ks.state().has_no_counter() && !self.counter_defs().is_empty() {
            caps.insert(CollectionCaps::COUNTERS);
        }
        if self.fk().is_some() {
            caps.insert(CollectionCaps::FOREIGN_KEYS);
        }
        if self.change_sender.receiver_count() > 0 {
            caps.insert(CollectionCaps::CHANGE_SUBSCRIBERS);
        }
        let meta = self.index_meta();
        if let Some(ref m) = meta {
            if !m.rules.is_empty() {
                caps.insert(CollectionCaps::FIELD_RULES);
            }
            if !m.indexes.is_empty()
                || !m.geo.is_empty()
                || !m.fulltext.is_empty()
                || !m.ttl.is_empty()
            {
                caps.insert(CollectionCaps::SECONDARY_INDEXES);
            }
            if !m.vector.is_empty() {
                caps.insert(CollectionCaps::VECTOR_INDEXES);
            }
        } else {
            // If index metadata could not be loaded, conservatively block fast paths.
            caps.insert(CollectionCaps::SECONDARY_INDEXES);
            caps.insert(CollectionCaps::VECTOR_INDEXES);
        }
        (caps, meta)
    }
}
