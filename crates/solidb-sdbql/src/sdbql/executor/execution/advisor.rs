//! Infer an index shape without evaluating anything from the slow log.
//! Bind values aren't logged, so this is deliberately conservative.
use super::{guards, index_sort::sort_path};
use crate::sdbql::{BinaryOperator as Op, BodyClause, Expression as Expr, Query};
use crate::storage::index::IndexType;
use crate::storage::Collection;
use std::collections::BTreeSet;

fn identifier(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn field(expr: &Expr, var: &str) -> Option<String> {
    let path = sort_path(expr, var)?;
    (path.len() <= 128 && path.split('.').all(identifier)).then_some(path)
}

fn scalar(expr: &Expr) -> bool {
    matches!(expr, Expr::BindVariable(_))
        || matches!(expr, Expr::Literal(v) if v.is_boolean() || v.is_number() || v.is_string())
}

impl Query {
    /// Ordered persistent index fields and their purpose, if a simple read
    /// lacks a covering key pattern. Equality fields can occur in any order.
    pub fn missing_index(&self, collection: &Collection) -> Option<(Vec<String>, &'static str)> {
        let (BodyClause::For(source), filters) = self.body_clauses.split_first()? else {
            return None;
        };
        if !guards::query_allows_fast_path(
            self,
            guards::QueryAllow {
                sort: true,
                limit: true,
                ..Default::default()
            },
        ) || !guards::is_plain_collection_loop(source, guards::ForLoopAllow::PLAIN)
            || self.explain.is_some()
            || self.has_mutations()
            || self.return_clause.is_none()
            || source.collection.starts_with('_')
            || !identifier(&source.collection)
            || collection.get_type() != "document"
            || collection.is_sharded()
        {
            return None;
        }

        let var = &source.variable;
        let mut equal = BTreeSet::new();
        let mut range = BTreeSet::new();
        for clause in filters {
            let BodyClause::Filter(filter) = clause else {
                return None;
            };
            let mut pending = vec![&filter.expression];
            while let Some(expr) = pending.pop() {
                let Expr::BinaryOp { left, op, right } = expr else {
                    return None;
                };
                if *op == Op::And {
                    pending.extend([left.as_ref(), right.as_ref()]);
                    continue;
                }
                let name = if scalar(right) {
                    field(left, var)?
                } else if scalar(left) {
                    field(right, var)?
                } else {
                    return None;
                };
                match op {
                    Op::Equal => equal.insert(name),
                    Op::LessThan
                    | Op::LessThanOrEqual
                    | Op::GreaterThan
                    | Op::GreaterThanOrEqual => range.insert(name),
                    _ => return None,
                };
            }
        }
        if equal.contains("_key") || range.len() > 1 || !range.is_disjoint(&equal) {
            return None;
        }
        let mut fields: Vec<_> = equal.iter().cloned().collect();
        let reason = if let Some(sort) = &self.sort_clause {
            let [(expr, _)] = sort.fields.as_slice() else {
                return None;
            };
            self.limit_clause.as_ref()?.count.as_ref()?;
            let key = field(expr, var)?;
            if equal.contains(&key) || (!range.is_empty() && !range.contains(&key)) {
                return None;
            }
            fields.push(key);
            "sort_limit"
        } else if let Some(key) = range.first() {
            fields.push(key.clone());
            "range"
        } else {
            "equality"
        };
        if fields.is_empty()
            || fields.len() > 4
            || (equal.is_empty() && (filters.is_empty() || fields[0] == "_key"))
        {
            return None;
        }

        let covered = collection.index_meta()?.indexes.iter().any(|idx| {
            matches!(idx.index_type, IndexType::Persistent | IndexType::Hash)
                && idx.fields.len() >= fields.len()
                && (reason != "sort_limit" || idx.fields.len() == fields.len())
                && equal
                    .iter()
                    .all(|key| idx.fields[..equal.len()].contains(key))
                && idx.fields[equal.len()..fields.len()] == fields[equal.len()..]
        });
        (!covered).then_some((fields, reason))
    }
}
