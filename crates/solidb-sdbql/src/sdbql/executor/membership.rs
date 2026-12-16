//! Membership is existential. Keep the candidate positions separate from
//! distinct-value operations, which intentionally discard duplicate outputs.
use super::{
    datum::{Datum, PreHashedBuild},
    helpers::write_value_hash,
    types::Context,
    values_equal, QueryExecutor,
};
use crate::sdbql::ast::Expression;
use foldhash::fast::RandomState;
use serde_json::Value;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

pub(super) const MIN_HASH_LEN: usize = 16;

// Index into either the complete input (membership) or the first
// representatives seen so far (distinct). Above 2^53 a float can equal
// two distinct integers, so these indexes must never be interchanged.
#[derive(Debug, Default, Clone)]
pub(super) struct Positions {
    seed: RandomState,
    heads: HashMap<u64, usize, PreHashedBuild>,
    links: Vec<usize>,
}

// These fingerprints live only as long as the index. Use its random
// seed and feed each hash directly to the table. Nothing is persisted.
#[inline]
fn fingerprint(seed: &RandomState, value: &Value) -> u64 {
    if let Value::String(s) = value {
        return seed.hash_one(s);
    }
    let mut h = seed.build_hasher();
    write_value_hash(value, &mut h);
    h.finish()
}

impl Positions {
    pub(super) fn build(rhs: &[Value]) -> Self {
        let seed = RandomState::default();
        let mut heads = HashMap::with_capacity_and_hasher(rhs.len(), PreHashedBuild::default());
        // A distinct list usually has no collisions. Allocate the chain
        // only if two positions actually have the same fingerprint.
        let mut links = Vec::new();
        // Each insertion prepends to the chain. Build backwards so a
        // lookup can stop at the first equal value in source order.
        for (i, v) in rhs.iter().enumerate().rev() {
            if let Some(previous) = heads.insert(fingerprint(&seed, v), i) {
                if links.is_empty() {
                    links.resize(rhs.len(), usize::MAX);
                }
                links[i] = previous;
            }
        }
        Self { seed, heads, links }
    }

    #[inline]
    fn datum_hash(&self, d: &Datum<'_>) -> u64 {
        match d {
            Datum::Str(s) => self.seed.hash_one(*s),
            Datum::Num(n) => fingerprint(&self.seed, &Value::Number(n.clone())),
            Datum::Bool(b) => fingerprint(&self.seed, &Value::Bool(*b)),
            Datum::Null => fingerprint(&self.seed, &Value::Null),
            Datum::Val(v) => fingerprint(&self.seed, v),
        }
    }

    pub(super) fn reserve_distinct(&mut self, additional: usize) {
        self.heads.reserve(additional);
    }

    /// For DISTINCT folds only. Index the next position if this key is
    /// new. The caller appends the key to `keys` exactly when this returns
    /// true. Membership indexes must keep *all* positions via `build`.
    pub(super) fn insert_distinct<T: std::borrow::Borrow<Value>>(
        &mut self,
        keys: &[T],
        key: &Datum<'_>,
    ) -> bool {
        self.distinct_position(keys, key) == keys.len()
    }

    /// Return the first matching representative, or reserve the next slot.
    /// The caller must append the key when the result is `keys.len()`.
    pub(super) fn distinct_position<T: std::borrow::Borrow<Value>>(
        &mut self,
        keys: &[T],
        key: &Datum<'_>,
    ) -> usize {
        use std::collections::hash_map::Entry;
        let next = keys.len();
        match self.heads.entry(self.datum_hash(key)) {
            Entry::Vacant(slot) => {
                slot.insert(next);
            }
            Entry::Occupied(mut head) => {
                let mut pos = *head.get();
                // Newest first. A float can match two distinct large
                // integers, so follow the chain back to the earliest one.
                let mut found = None;
                while let Some(previous) = keys.get(pos) {
                    if key.eq_value(previous.borrow()) {
                        found = Some(pos);
                    }
                    pos = self.links.get(pos).copied().unwrap_or(usize::MAX);
                }
                if let Some(pos) = found {
                    return pos;
                }
                // Unequal keys with one hash, including adjacent integers
                // above 2^53. Only such collisions need an extra link.
                self.links.resize(next, usize::MAX);
                self.links.push(head.insert(next));
            }
        }
        next
    }

    #[inline]
    fn position(&self, rhs: &[Value], item: &Value) -> Option<usize> {
        if let Value::String(text) = item {
            return self.lookup(rhs, self.seed.hash_one(text), |v| v.as_str() == Some(text));
        }
        self.lookup(rhs, fingerprint(&self.seed, item), |v| {
            values_equal(item, v)
        })
    }

    #[inline]
    pub(super) fn contains(&self, rhs: &[Value], item: &Value) -> bool {
        self.position(rhs, item).is_some()
    }

    #[inline]
    fn lookup(&self, rhs: &[Value], hash: u64, equal: impl Fn(&Value) -> bool) -> Option<usize> {
        let mut pos = *self.heads.get(&hash)?;
        while let Some(candidate) = rhs.get(pos) {
            if equal(candidate) {
                return Some(pos);
            }
            pos = *self.links.get(pos)?;
        }
        None
    }
}

pub(super) fn linear_position<'a>(
    mut items: impl Iterator<Item = &'a Value>,
    needle: &Value,
) -> Option<usize> {
    match needle {
        Value::String(text) => items.position(|v| v.as_str() == Some(text)),
        _ => items.position(|v| values_equal(v, needle)),
    }
}

// Avoid dispatching recursive equality for every visited element when
// the needle is a string. Only a string can match it, even in a mixed list.
#[inline]
fn contains_str(rhs: &[Value], text: &str) -> bool {
    rhs.iter().any(|v| v.as_str() == Some(text))
}

pub(super) fn linear_contains(rhs: &[Value], item: &Value) -> bool {
    match item {
        Value::String(s) => contains_str(rhs, s),
        _ => rhs.iter().any(|v| values_equal(item, v)),
    }
}

#[derive(Default, Debug)]
pub(super) struct Probes {
    linear: AtomicUsize,
    pub(super) positions: OnceLock<Positions>,
}

impl Probes {
    /// Set operations visit the entire first array. Skip trial probes
    /// when a large number of lookups is already certain.
    pub(super) fn prepare(&self, rhs: &[Value], probes: usize) {
        if rhs.len() >= MIN_HASH_LEN && probes >= MIN_HASH_LEN {
            self.positions.get_or_init(|| Positions::build(rhs));
        }
    }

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

    pub(super) fn position(&self, rhs: &[Value], item: &Value) -> Option<usize> {
        if let Some(index) = self.positions.get() {
            return index.position(rhs, item);
        }
        // A rank list may be long even when every lookup hits one of
        // its first few entries. Only charge longer probes to the build.
        let (prefix, rest) = rhs.split_at(rhs.len().min(4));
        if let Some(i) = linear_position(prefix.iter(), item) {
            return Some(i);
        }
        match self.index(rhs) {
            Some(index) => index.position(rhs, item),
            None => linear_position(rest.iter(), item).map(|i| prefix.len() + i),
        }
    }

    #[inline]
    pub(super) fn contains(&self, rhs: &[Value], item: &Value) -> bool {
        match self.index(rhs) {
            Some(index) => index.contains(rhs, item),
            None => linear_contains(rhs, item),
        }
    }

    /// Lists of IDs often follow the same ordering, even if a page
    /// starts partway through the permission list or runs backwards.
    /// Use the first linear probe to find a starting position. A nearby
    /// match proves membership, but a miss must search the full list.
    pub(super) fn contains_all(&self, rhs: &[Value], items: &[Value]) -> bool {
        if items.len() < MIN_HASH_LEN || rhs.len() < MIN_HASH_LEN {
            return items.iter().all(|v| self.contains(rhs, v));
        }
        if let Some(index) = self.index(rhs) {
            return items.iter().all(|v| index.contains(rhs, v));
        }

        let first = &items[0];
        let pos = linear_position(rhs.iter(), first);
        let Some(mut pos) = pos else { return false };
        let mut rest = &items[1..];
        while let [Value::String(s), tail @ ..] = rest {
            if rhs.get(pos + 1).and_then(Value::as_str) == Some(s) {
                pos += 1;
            } else if pos > 0 && rhs[pos - 1].as_str() == Some(s) {
                pos -= 1;
            } else if rhs[pos].as_str() != Some(s) {
                break;
            }
            rest = tail;
        }
        self.prepare(rhs, rest.len());
        rest.iter().all(|v| self.contains(rhs, v))
    }

    pub(super) fn contains_datum(&self, rhs: &[Value], d: &Datum<'_>) -> bool {
        let Some(index) = self.index(rhs) else {
            return match d {
                Datum::Str(s) => contains_str(rhs, s),
                _ => rhs.iter().any(|v| d.eq_value(v)),
            };
        };
        index
            .lookup(rhs, index.datum_hash(d), |v| d.eq_value(v))
            .is_some()
    }
}

#[derive(Default)]
struct Binding {
    owner: Weak<Value>,
    arrays: HashMap<usize, Arc<Probes>>,
}

#[derive(Default)]
pub(super) struct Cache {
    // Bind values are immutable for the lifetime of the executor. Key by
    // the resolved array so different paths into one bind cannot alias.
    binds: HashMap<usize, Arc<Probes>>,
    variables: HashMap<String, Binding>,
    literals: HashMap<usize, (Weak<Expression>, Arc<Probes>)>,
}

fn root(mut expr: &Expression) -> &Expression {
    while let Expression::FieldAccess(base, _)
    | Expression::OptionalFieldAccess(base, _)
    | Expression::ArrayAccess(base, _)
    | Expression::DynamicFieldAccess(base, _) = expr
    {
        expr = base;
    }
    expr
}

impl QueryExecutor<'_> {
    /// Pass only a value borrowed via resolve_ref. A computed key can
    /// produce a temporary array whose address might be reused next row.
    /// A missing @bind can resolve to a row-local backtick variable.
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
            Expression::Variable(name) => {
                let binding = ctx.get_shared(name)?;
                // A nested path on a row-local document changes on every
                // iteration. Only retain paths on a shared outer binding.
                if !matches!(expr, Expression::Variable(_)) && Arc::strong_count(binding) == 1 {
                    return None;
                }
                let mut cache = self.caches.membership.lock();
                let entry = match cache.variables.get_mut(name) {
                    Some(entry) => entry,
                    None => cache.variables.entry(name.clone()).or_default(),
                };
                // A weak reference prevents address reuse and ensures a
                // mutation moves the owner. Dynamic keys may alternate
                // between several arrays in the same immutable object.
                if entry.owner.as_ptr() != Arc::as_ptr(binding) {
                    entry.owner = Arc::downgrade(binding);
                    entry.arrays.clear();
                }
                Some(entry.arrays.entry(id).or_default().clone())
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn subset_walk_falls_back_to_full_membership() {
        let rhs: Vec<_> = (0..64).map(|i| json!(format!("id{i}"))).collect();
        let mut items: Vec<_> = rhs[10..42].iter().rev().cloned().collect();
        let set = Probes::default();
        assert!(set.contains_all(&rhs, &items));
        assert!(set.positions.get().is_none());

        // Repeated ID, direction change and then a non-adjacent match.
        items[1] = items[0].clone();
        items[2] = rhs[42].clone();
        items[3] = rhs[0].clone();
        assert!(set.contains_all(&rhs, &items));
        assert!(set.positions.get().is_some());
        for pos in [0, 1, 7, items.len() - 1] {
            let mut missing = items.clone();
            missing[pos] = json!("absent");
            assert!(!Probes::default().contains_all(&rhs, &missing));
            assert!(!set.contains_all(&rhs, &missing));
        }
    }

    #[test]
    fn chains_are_allocated_only_on_a_repeated_fingerprint() {
        let rhs = [json!(9007199254740992.0), json!(9007199254740992_u64)];
        assert!(Positions::build(&rhs[..1]).links.is_empty());
        let index = Positions::build(&rhs);
        assert!(!index.links.is_empty());
        // The probe equals only the first candidate in source order.
        assert!(index.contains(&rhs, &json!(9007199254740993_u64)));
    }

    #[test]
    fn short_position_probes_do_not_trigger_a_build() {
        let mut rhs: Vec<_> = (0..64).map(|i| json!(i)).collect();
        rhs[31] = json!(2.0);
        let probes = Probes::default();
        for _ in 0..32 {
            assert_eq!(probes.position(&rhs, &json!(2)), Some(2));
        }
        for _ in 0..4 {
            assert_eq!(probes.position(&rhs, &json!(63)), Some(63));
        }
        assert!(probes.positions.get().is_none());
        assert!(probes.contains(&rhs, &json!(5)));
        assert!(probes.positions.get().is_some());
        assert_eq!(probes.position(&rhs, &json!(2.0)), Some(2));
        assert_eq!(probes.position(&rhs, &json!(31)), None);
    }
}
