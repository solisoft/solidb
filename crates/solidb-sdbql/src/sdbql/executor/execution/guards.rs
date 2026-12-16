//! Centralized fast-path guards for SDBQL execution.
//!
//! Every execution shortcut (`raw_scan`, `index_count`, `index_sort`,
//! `scan_collect`, `scan_remove`, `block_scan`) used to spell out its own
//! ad-hoc list of clause and runtime checks (`system_time`, `valid_time`,
//! `sample`, `qualify`, `row_policy_applies`, `tx_wrote`, …), so adding a new
//! `ForClause` or `Query` modifier risked a fast path silently bypassing it.
//!
//! Putting the allowlist checks here ensures one single place defines what a
//! "plain collection loop" and a "bare query" mean; any new modifier added to
//! [`ForClause`] or [`Query`] automatically steps aside from every fast path
//! that does not explicitly opt in.

use crate::sdbql::ast::{ForClause, Query};
use crate::sdbql::executor::types::Context;
use crate::sdbql::executor::QueryExecutor;

/// Modifiers on a [`ForClause`] that a fast path may explicitly opt into.
///
/// By default (`PLAIN`), none are allowed: a `FOR` carrying `source_expression`,
/// `sample`, `system_time`, `valid_time`, `options`, an empty collection name,
/// or a `source_variable` different from `collection` must stay on the full
/// pipeline.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ForLoopAllow {
    pub options: bool,
}

impl ForLoopAllow {
    /// Strictest form: plain `FOR v IN collection` with no modifiers or options.
    pub const PLAIN: Self = Self { options: false };

    /// Allows `OPTIONS { ... }` on the `FOR` (e.g. an index hint the caller
    /// inspects separately), while still forbidding expressions, sampling, and
    /// time-travel.
    pub const WITH_OPTIONS: Self = Self { options: true };
}

/// Returns `true` iff `for_clause` is a plain loop over a named collection
/// carrying only modifiers allowed by `allow`.
#[inline]
pub(super) fn is_plain_collection_loop(for_clause: &ForClause, allow: ForLoopAllow) -> bool {
    !(for_clause.collection.is_empty()
        || for_clause.source_expression.is_some()
        || for_clause.sample.is_some()
        || for_clause.system_time.is_some()
        || for_clause.valid_time.is_some()
        || (!allow.options && for_clause.options.is_some())
        || for_clause
            .source_variable
            .as_ref()
            .is_some_and(|src| src != &for_clause.collection))
}

/// Top-level [`Query`] clauses that a fast path may explicitly opt into.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct QueryAllow {
    pub sort: bool,
    pub limit: bool,
    pub lets: bool,
    pub post_limit_lets: bool,
}

impl QueryAllow {
    /// No `SORT`, `LIMIT`, `LET`, `QUALIFY`, `EXPLAIN`, `JOIN`, `WITH`,
    /// `WINDOW`, `SET` ops, `STREAM`, `MATERIALIZED VIEW`, or `SAMPLE`.
    pub const BARE: Self = Self {
        sort: false,
        limit: false,
        lets: false,
        post_limit_lets: false,
    };

    /// Allows `SORT`, `LIMIT`, and `LET` / `post_limit_lets` (used by
    /// `index_sort`), while still forbidding every other top-level clause.
    pub const SORT_LIMIT_WITH_LETS: Self = Self {
        sort: true,
        limit: true,
        lets: true,
        post_limit_lets: true,
    };
}

/// Returns `true` iff `query` has no top-level clauses outside `allow` and does
/// not require the full pipeline (`EXPLAIN`, `QUALIFY`, `SAMPLE`).
#[inline]
pub(super) fn query_allows_fast_path(query: &Query, allow: QueryAllow) -> bool {
    !query.paginated() && allows_page_path(query, allow)
}

/// The ordered index walk can count all entries while selecting the page.
pub(super) fn allows_page_path(query: &Query, allow: QueryAllow) -> bool {
    !query.requires_full_input()
        && query.set_operations.is_empty()
        && query.join_clauses.is_empty()
        && query.with_clause.is_none()
        && query.window_clause.is_none()
        && query.create_stream_clause.is_none()
        && query.create_materialized_view_clause.is_none()
        && query.refresh_materialized_view_clause.is_none()
        && (allow.sort || query.sort_clause.is_none())
        && (allow.limit || query.limit_clause.is_none())
        && (allow.lets || query.let_clauses.is_empty())
        && (allow.post_limit_lets || query.post_limit_lets.is_empty())
}

impl<'a> QueryExecutor<'a> {
    /// Runtime guard shared by index/raw fast paths: returns `true` only when
    /// `collection_name` is not shadowed by an in-scope variable, has no active
    /// row policy for this caller, and has no staged writes in the active
    /// transaction.
    #[inline]
    pub(super) fn collection_allows_fast_path(
        &self,
        collection_name: &str,
        bindings: Option<&Context>,
    ) -> bool {
        if let Some(ctx) = bindings {
            if ctx.contains_key(collection_name) {
                return false;
            }
        }
        !self.row_policy_applies(collection_name) && !self.tx_wrote(collection_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdbql::parse;

    #[test]
    fn plain_loop_rejects_sample_and_time_travel() {
        for q_str in [
            "FOR d IN users SAMPLE 10 RETURN d",
            "FOR d IN users SAMPLE 5 PERCENT RETURN d",
            "FOR d IN users SYSTEM_TIME AS OF '2026-01-01T00:00:00Z' RETURN d",
            "FOR d IN [1, 2, 3] RETURN d",
        ] {
            let q = parse(q_str).expect(q_str);
            let Some(crate::sdbql::ast::BodyClause::For(fc)) = q.body_clauses.first() else {
                panic!("expected FOR in {q_str}");
            };
            assert!(
                !is_plain_collection_loop(fc, ForLoopAllow::PLAIN),
                "should reject: {q_str}"
            );
        }

        let plain = parse("FOR d IN users RETURN d").unwrap();
        let crate::sdbql::ast::BodyClause::For(fc) = &plain.body_clauses[0] else {
            unreachable!()
        };
        assert!(is_plain_collection_loop(fc, ForLoopAllow::PLAIN));
    }

    #[test]
    fn query_guard_rejects_qualify_and_explain() {
        for q_str in [
            "FOR d IN users QUALIFY ROW_NUMBER() OVER (ORDER BY d.a) <= 1 RETURN d",
            "EXPLAIN FOR d IN users RETURN d",
            "FOR d IN users SAMPLE 5 RETURN d",
        ] {
            let q = parse(q_str).expect(q_str);
            assert!(
                !query_allows_fast_path(&q, QueryAllow::SORT_LIMIT_WITH_LETS),
                "should reject: {q_str}"
            );
        }
    }

    /// A collection shadowed by a variable in scope takes no fast path;
    /// one with no policy and no transaction does (card #1188).
    #[test]
    fn a_shadowed_collection_takes_no_fast_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let engine = crate::storage::StorageEngine::new(dir.path().to_str().unwrap()).unwrap();
        let exec = QueryExecutor::with_database(&engine, "d".to_string());
        assert!(exec.collection_allows_fast_path("users", None));
        let mut ctx = Context::default();
        assert!(exec.collection_allows_fast_path("users", Some(&ctx)));
        ctx.insert("users".to_string(), serde_json::json!([1, 2]));
        assert!(!exec.collection_allows_fast_path("users", Some(&ctx)));
        assert!(exec.collection_allows_fast_path("orders", Some(&ctx)));
    }

    /// A FOR with no collection name is no plain loop, whatever else it
    /// lacks (card #1188).
    #[test]
    fn a_loop_without_a_collection_is_not_plain() {
        let q = parse("FOR d IN users RETURN d").unwrap();
        let Some(crate::sdbql::ast::BodyClause::For(fc)) = q.body_clauses.first() else {
            panic!("expected a FOR");
        };
        assert!(is_plain_collection_loop(fc, ForLoopAllow::PLAIN));
        let mut unnamed = fc.clone();
        unnamed.collection = String::new();
        unnamed.source_variable = None;
        assert!(!is_plain_collection_loop(&unnamed, ForLoopAllow::PLAIN));
    }
}
