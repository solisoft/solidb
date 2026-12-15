//! Query execution modules for SDBQL executor.
//!
//! This module organizes execution code into submodules:
//! - entry: Main execution entry points (execute, execute_with_stats)
//! - streaming: Bulk insert and mutation logging
//! - clauses: Body clause processing (FOR, FILTER, JOIN, etc.)
//! - collect: COLLECT grouping and streaming aggregation
//! - scan_collect: a full-scan COLLECT folded while the collection is read
//! - typed_scan: its keys, arguments and FILTERs read from the stored bytes
//! - scan_threads: how many threads such a scan may use
//! - index_count: `FILTER v.f == x COLLECT WITH COUNT` read from an index
//! - index_sort: `FILTER v.a == x SORT v.b LIMIT n` (or a range on `v.b`) read in
//!   SORT order from an index, stopping at the LIMIT
//! - hash_probe: a correlated FILTER no index serves, probed in a per-query hash
//! - subquery: Correlated subquery execution
//! - mutations: per-row INSERT / UPDATE / REPLACE / REMOVE with OPTIONS, OLD / NEW
//! - array_ops: array comparison operators and inline array expressions

mod advisor;
mod array_ops;
mod array_subquery;
mod block_scan;
pub(super) mod clauses;
mod collect;
mod columnar_rows;
mod columnar_scan;
mod columnar_top;
mod entry;
mod graph;
mod graph_rag;
mod guards;
pub(super) mod hash_probe;
mod index_count;
mod index_sort;
mod index_top_k;
mod mutations;
mod par_rows;
mod paths;
mod raw_scan;
mod return_moves;
mod sample;
mod scan_collect;
mod scan_remove;
mod scan_threads;
mod streaming;
mod subquery;
mod typed_scan;
mod update_guard;

// All functionality is provided via impl blocks on QueryExecutor
// in the submodules; the one re-export is a constant the index planner's
// row-building loop shares.
pub(super) use array_ops::QuantifiedCache;
pub(super) use array_subquery::SharedElements;
pub(super) use clauses::BUDGET_CHECK_INTERVAL;
pub(in crate::sdbql::executor) use collect::{GROUPING_MASK, GROUP_VARS};
pub(super) use entry::has_window_functions;
pub use raw_scan::SmallRaw;
pub(super) use scan_collect::has_collect;
pub(super) use scan_threads::ScanSettings;
pub use update_guard::update_guard;
