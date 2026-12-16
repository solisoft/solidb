//! Membership is existential. Keep the candidate positions separate from
//! distinct-value operations, which intentionally discard duplicate outputs.
use super::{
    datum::Datum, hash_value, helpers::hash_str, types::Context, values_equal, QueryExecutor,
};
use crate::sdbql::ast::Expression;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

pub(super) const MIN_HASH_LEN: usize = 16;

// Keep every position. Above 2^53 a float can equal two distinct
// integers, so deduplicating candidates can lose a match.
#[derive(Debug)]
pub(super) struct Positions {
    heads: HashMap<u64, usize>,
    links: Vec<usize>,
}

impl Positions {
    pub(super) fn build(rhs: &[Value]) -> Self {
        let mut heads = HashMap::with_capacity(rhs.len());
        let links = rhs
            .iter()
            .enumerate()
            .map(|(i, v)| heads.insert(hash_value(v), i).unwrap_or(usize::MAX))
            .collect();
        Self { heads, links }
    }

    pub(super) fn contains(&self, rhs: &[Value], item: &Value) -> bool {
        self.lookup(rhs, hash_value(item), |v| values_equal(item, v))
    }

    fn lookup(&self, rhs: &[Value], hash: u64, equal: impl Fn(&Value) -> bool) -> bool {
        let mut pos = self.heads.get(&hash).copied().unwrap_or(usize::MAX);
        while let Some(candidate) = rhs.get(pos) {
            if equal(candidate) {
                return true;
            }
            pos = self.links[pos];
        }
        false
    }
}

#[derive(Default, Debug)]
pub(super) struct Probes {
    linear: AtomicUsize,
    pub(super) positions: OnceLock<Positions>,
}

impl Probes {
    // A one-off early exit needs no index. Even one probe per document
    // amortizes the build when the same array is used across a scan.
    fn index(&self, rhs: &[Value]) -> Option<&Positions> {
        if let Some(index) = self.positions.get() {
            return Some(index);
        }
        if rhs.len() < MIN_HASH_LEN || self.linear.fetch_add(1, Ordering::Relaxed) < 4 {
            return None;
        }
        Some(self.positions.get_or_init(|| Positions::build(rhs)))
    }

    pub(super) fn contains(&self, rhs: &[Value], item: &Value) -> bool {
        match self.index(rhs) {
            Some(index) => index.contains(rhs, item),
            None => rhs.iter().any(|v| values_equal(item, v)),
        }
    }

    pub(super) fn contains_datum(&self, rhs: &[Value], d: &Datum<'_>) -> bool {
        let Some(index) = self.index(rhs) else {
            return rhs.iter().any(|v| d.eq_value(v));
        };
        let hash = match d {
            Datum::Str(s) => hash_str(s),
            Datum::Num(n) => hash_value(&Value::Number(n.clone())),
            Datum::Bool(b) => hash_value(&Value::Bool(*b)),
            Datum::Null => hash_value(&Value::Null),
            Datum::Val(v) => hash_value(v),
        };
        index.lookup(rhs, hash, |v| d.eq_value(v))
    }
}

#[derive(Default)]
pub(super) struct Cache {
    // Bind values are immutable for the lifetime of the executor. Key by
    // the resolved array so different paths into one bind cannot alias.
    binds: HashMap<usize, Arc<Probes>>,
    variables: HashMap<String, (Weak<Value>, usize, Arc<Probes>)>,
    literals: HashMap<usize, (Weak<Expression>, Arc<Probes>)>,
}

fn root(mut expr: &Expression) -> &Expression {
    while let Expression::FieldAccess(base, _) | Expression::OptionalFieldAccess(base, _) = expr {
        expr = base;
    }
    expr
}

impl QueryExecutor<'_> {
    /// Only cache arrays borrowed from a stable source. In particular a
    /// missing @bind can resolve to a row-local backtick variable.
    pub(super) fn shared_probes(
        &self,
        expr: &Expression,
        ctx: &Context,
        value: &Value,
    ) -> Option<Arc<Probes>> {
        let array = value.as_array()?;
        if array.len() < MIN_HASH_LEN {
            return None;
        }
        let id = array.as_ptr() as usize;
        match root(expr) {
            Expression::BindVariable(name) if self.bind_vars.contains_key(name) => Some(
                self.caches
                    .membership
                    .lock()
                    .binds
                    .entry(id)
                    .or_default()
                    .clone(),
            ),
            // Document fields change on each row. Only retain a direct LET
            // binding here. Bind paths above are immutable across rows.
            Expression::Variable(name) if matches!(expr, Expression::Variable(_)) => {
                let binding = ctx.get_shared(name)?;
                // A weak reference prevents address reuse and makes mutations
                // copy-on-write. A new row replaces the previous entry.
                let mut cache = self.caches.membership.lock();
                if let Some((old, old_id, probes)) = cache.variables.get(name) {
                    if *old_id == id && old.as_ptr() == Arc::as_ptr(binding) {
                        return Some(probes.clone());
                    }
                }
                let probes = Arc::new(Probes::default());
                cache
                    .variables
                    .insert(name.clone(), (Arc::downgrade(binding), id, probes.clone()));
                Some(probes)
            }
            _ => None,
        }
    }

    pub(super) fn quantified_probes(
        &self,
        expr: &Arc<Expression>,
        ctx: &Context,
        value: &Value,
    ) -> Option<Arc<Probes>> {
        if !matches!(expr.as_ref(), Expression::Literal(_)) {
            return self.shared_probes(expr, ctx, value);
        }
        let mut cache = self.caches.membership.lock();
        let id = Arc::as_ptr(expr) as usize;
        if let Some((_, probes)) = cache.literals.get(&id) {
            return Some(probes.clone());
        }
        if cache.literals.len() >= 16 {
            cache.literals.retain(|_, (e, _)| e.strong_count() > 0);
        }
        let probes = Arc::new(Probes::default());
        cache
            .literals
            .insert(id, (Arc::downgrade(expr), probes.clone()));
        Some(probes)
    }
}

#[cfg(test)]
impl Cache {
    pub(super) fn is_empty(&self) -> bool {
        self.variables.is_empty() && self.binds.is_empty() && self.literals.is_empty()
    }
}
