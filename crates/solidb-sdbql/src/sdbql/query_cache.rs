//! SDBQL AST-aware query cache key derivation, collection analysis, and
//! columnar tag extraction.
//!
//! The underlying AST-free LRU store and invalidation hooks live in
//! [`crate::storage::query_cache`].

use crate::storage::query_cache::index_name;
pub use crate::storage::query_cache::{
    current_generation, get_query_cache, invalidate_all, invalidate_collection,
    invalidate_database, QueryCache, QueryCacheConfig, QueryCacheStats, MAX_CACHED_ROWS,
};
use std::collections::{HashMap, HashSet};

/// Stable fingerprint of the caller, so two principals never share a cached
/// result: row policies, `CURRENT_USER()`, `CURRENT_ROLES()` and `CAN()` all
/// make a query's rows depend on who runs it (audit H1).
fn hash_principal<H: std::hash::Hasher>(principal: &crate::sdbql::QueryPrincipal, hasher: &mut H) {
    use std::hash::Hash;
    "principal".hash(hasher);
    principal.user.hash(hasher);
    let mut roles: Vec<&String> = principal.roles.iter().collect();
    roles.sort();
    roles.dedup();
    roles.hash(hasher);
    principal.can_read.hash(hasher);
    principal.can_write.hash(hasher);
    principal.can_admin.hash(hasher);
}

/// Generate a cache key for a read query.
///
/// The key format is `"db/coll1,coll2:hash"` so the cache is partitioned per
/// database (same query text on different databases must not collide) and
/// `invalidate_collection` can still match by collection name. The hash
/// covers the database, the query text, the bind variables and the principal.
///
/// `collections` must come from [`cacheable_collections`] (or
/// [`cache_key_for`], which does both steps); a query whose collection set is
/// unknown must not be cached at all.
pub fn hash_query(
    db_name: &str,
    query: &str,
    bind_vars: &std::collections::HashMap<String, serde_json::Value>,
    principal: &crate::sdbql::QueryPrincipal,
    collections: &[String],
) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    db_name.hash(&mut hasher);
    query.hash(&mut hasher);

    // Include bind vars in hash
    let mut sorted_vars: Vec<_> = bind_vars.iter().collect();
    sorted_vars.sort_by(|a, b| a.0.cmp(b.0));
    for (k, v) in sorted_vars {
        k.hash(&mut hasher);
        v.hash(&mut hasher);
    }

    hash_principal(principal, &mut hasher);

    let mut names: Vec<&str> = collections.iter().map(|c| index_name(c)).collect();
    names.sort_unstable();
    names.dedup();
    format!("{}/{}:{:x}", db_name, names.join(","), hasher.finish())
}

/// Full cache-key derivation for a parsed read query: `None` means "do not
/// cache" — the query's collection set cannot be determined from the AST, it
/// names something that is not a collection of `db_name` (a search view, a
/// named graph), or its result depends on state no invalidation tracks.
pub fn cache_key_for(
    storage: &crate::storage::StorageEngine,
    db_name: &str,
    query_text: &str,
    query: &crate::sdbql::Query,
    bind_vars: &std::collections::HashMap<String, serde_json::Value>,
    principal: &crate::sdbql::QueryPrincipal,
) -> Option<String> {
    let refs = cacheable_collections(query)?;
    let exists = |name: &str| {
        let full = if name.contains(':') {
            name.to_string()
        } else {
            format!("{}:{}", db_name, name)
        };
        storage.get_collection(&full).is_ok()
    };
    let mut collections = Vec::with_capacity(refs.required.len());
    for name in refs.required {
        // A search view or a graph name resolves to other collections at run
        // time; invalidating by its own name would never fire.
        if !exists(&name) {
            return None;
        }
        collections.push(name);
    }
    for name in refs.maybe {
        if exists(&name) {
            collections.push(name);
        }
    }
    Some(hash_query(
        db_name,
        query_text,
        bind_vars,
        principal,
        &collections,
    ))
}

/// Collections a query reads, as far as the AST says.
#[derive(Debug, Default, PartialEq)]
pub struct CollectionRefs {
    /// Names used as a collection that are not bound as a variable anywhere
    /// in the query: they must resolve to a real collection.
    pub required: Vec<String>,
    /// `FOR x IN name` where `name` is also bound by a LET/CTE/FOR somewhere:
    /// it is a collection only if one by that name exists.
    pub maybe: Vec<String>,
}

/// Functions whose result depends on the caller or on state the cache cannot
/// invalidate on (models, named graphs, vertex look-ups by `_id`, the catalog).
/// A query that calls one of these is never cached.
const UNCACHEABLE_FUNCTIONS: &[&str] = &[
    "COLLECTION_CHANGES",
    "COLLECTION_REVISION",
    "COLLECTION_REVISIONS",
    // Principal-dependent; the key carries the principal, this is defence in
    // depth (audit H1).
    "CURRENT_USER",
    "CURRENT_ROLES",
    "CAN",
    "ROW_POLICY",
    // Dynamic dispatch hides the function (and its collection) from the AST.
    "APPLY",
    "CALL",
    // Models and network calls.
    "EMBED",
    "EMBED_BATCH",
    "EXTRACT",
    "LLM",
    "CLASSIFY",
    "CHAT",
    "RERANK",
    "RAG_PIPELINE",
    // Graph functions read edge collections chosen at run time plus whatever
    // vertex collections their `_id`s point at.
    "NEIGHBORS",
    "GRAPH_RAG",
    "GRAPH_RAG_SEARCH",
    "COMMUNITY_SEARCH",
    "PAGERANK",
    "DEGREE_CENTRALITY",
    "CONNECTED_COMPONENTS",
    "BETWEENNESS",
    "CLOSENESS",
    "TRIANGLE_COUNT",
    "SHORTEST_PATH",
    "K_PATHS",
    "GRAPH_INFO",
    // Catalog DDL (also mutating, so never reaches the cache anyway).
    "CREATE_VIEW",
    "DROP_VIEW",
    "CREATE_GRAPH",
    "DROP_GRAPH",
];

/// Functions whose first argument names the collection they read. The name
/// must be a literal for the query to be cacheable.
const COLLECTION_ARG_FUNCTIONS: &[&str] = &[
    "DOCUMENT_FIELD",
    "DOCUMENT_FIELDS",
    "FULLTEXT",
    "NEAR",
    "SAMPLE",
    "COLLECTION_COUNT",
    "HYBRID_SEARCH",
    "VECTOR_SEARCH",
    "VECTOR_INDEX_STATS",
    "DOC_AS_OF",
    "VERSION_TAG",
    "DOC_HISTORY",
    "SNAPSHOT_DIFF",
    "SEARCH_INDEX",
];

#[derive(Default)]
struct CollectionWalk {
    /// Names read as a collection (FOR/JOIN sources, function arguments).
    sources: std::collections::BTreeSet<String>,
    /// Names only FOR sources can be confused with: LET, CTE and loop variables.
    bound: HashSet<String>,
    /// Set once something makes the collection set unknowable.
    unknown: bool,
    /// Each FOR over a named source, with the tag it reads at
    /// (`OPTIONS {tag}`, card #981).
    tags: Vec<(String, Option<String>)>,
}

impl CollectionWalk {
    fn source(&mut self, name: &str) {
        let name = name.trim_matches('`');
        if name.is_empty() {
            return;
        }
        self.sources.insert(name.to_string());
    }

    fn query(&mut self, q: &crate::sdbql::Query) {
        use crate::sdbql::ast::BodyClause;

        if q.create_stream_clause.is_some()
            || q.create_materialized_view_clause.is_some()
            || q.refresh_materialized_view_clause.is_some()
            || q.window_clause.is_some()
        {
            self.unknown = true;
            return;
        }
        if let Some(with) = &q.with_clause {
            for cte in &with.ctes {
                self.bound.insert(cte.name.clone());
                self.query(&cte.query);
            }
        }
        for l in q.let_clauses.iter().chain(q.post_limit_lets.iter()) {
            self.bound.insert(l.variable.clone());
            self.expr(&l.expression);
        }
        // `for_clauses` and `filter_clauses` repeat the body's FORs and
        // FILTERs: read them only for a query built without a body. Read
        // twice, a subquery nested in a FILTER was walked twice, and twice
        // again at every level below it (card #1363).
        let legacy = q.body_clauses.is_empty();
        for f in q.for_clauses.iter().filter(|_| legacy) {
            self.for_clause(f);
        }
        for j in &q.join_clauses {
            self.join(j);
        }
        for f in q.filter_clauses.iter().filter(|_| legacy) {
            self.expr(&f.expression);
        }
        if let Some(sort) = &q.sort_clause {
            for (e, _) in &sort.fields {
                self.expr(e);
            }
        }
        if let Some(limit) = &q.limit_clause {
            for e in limit.facet_inputs() {
                self.expr(e);
            }
            self.expr(&limit.offset);
            if let Some(c) = &limit.count {
                self.expr(c);
            }
        }
        if let Some(r) = &q.return_clause {
            self.expr(&r.expression);
        }
        // QUALIFY may read a collection nothing else names (a subquery).
        if let Some(qualify) = &q.qualify {
            self.expr(qualify);
        }
        // An EXPLAIN ANALYZE runs the query to measure it, and a plan is
        // not worth a cache entry.
        if q.explain.is_some() {
            self.unknown = true;
        }
        // A SAMPLE draws again at each run: its rows are not the query's
        // answer to keep.
        if q.body_clauses
            .iter()
            .any(|c| matches!(c, BodyClause::For(f) if f.sample.is_some()))
        {
            self.unknown = true;
        }
        for clause in &q.body_clauses {
            match clause {
                BodyClause::For(f) => self.for_clause(f),
                BodyClause::Let(l) => {
                    self.bound.insert(l.variable.clone());
                    self.expr(&l.expression);
                }
                BodyClause::Filter(f) | BodyClause::Search(f) => self.expr(&f.expression),
                BodyClause::Join(j) => self.join(j),
                // Traversals fetch vertices from whatever collections the
                // edges' `_from`/`_to` name, and a graph name resolves through
                // `_graphs` at run time.
                BodyClause::GraphTraversal(_) | BodyClause::ShortestPath(_) => {
                    self.unknown = true;
                }
                BodyClause::Collect(c) => {
                    for (v, e) in &c.group_vars {
                        self.bound.insert(v.clone());
                        self.expr(e);
                    }
                    for a in &c.aggregates {
                        self.bound.insert(a.variable.clone());
                        if let Some(e) = &a.argument {
                            self.expr(e);
                        }
                        for e in &a.options {
                            self.expr(e);
                        }
                    }
                    if let Some(v) = &c.into_var {
                        self.bound.insert(v.clone());
                    }
                    if let Some(v) = &c.count_var {
                        self.bound.insert(v.clone());
                    }
                }
                BodyClause::Insert(i) => {
                    self.source(&i.collection);
                    self.expr(&i.document);
                }
                BodyClause::Update(u) => {
                    self.source(&u.collection);
                    self.expr(&u.selector);
                    self.expr(&u.changes);
                }
                BodyClause::Upsert(u) => {
                    self.source(&u.collection);
                    self.expr(&u.search);
                    self.expr(&u.insert);
                    self.expr(&u.update);
                }
                BodyClause::Remove(r) => {
                    self.source(&r.collection);
                    self.expr(&r.selector);
                }
                BodyClause::Window(_) => self.unknown = true,
            }
        }
        for op in &q.set_operations {
            self.query(&op.query);
        }
    }

    fn for_clause(&mut self, f: &crate::sdbql::ast::ForClause) {
        use crate::sdbql::ast::ValidTimeSpec;
        self.bound.insert(f.variable.clone());
        if let Some(e) = &f.source_expression {
            self.expr(e);
        } else {
            self.source(&f.collection);
            self.tags.push((
                f.collection.trim_matches('`').to_string(),
                f.options.as_ref().and_then(|o| o.tag.clone()),
            ));
        }
        if let Some(e) = &f.system_time {
            self.expr(e);
        }
        match &f.valid_time {
            Some(ValidTimeSpec::AsOf(e)) => self.expr(e),
            Some(ValidTimeSpec::Range { from, to }) => {
                self.expr(from);
                self.expr(to);
            }
            None => {}
        }
    }

    fn join(&mut self, j: &crate::sdbql::ast::JoinClause) {
        self.bound.insert(j.variable.clone());
        self.source(&j.collection);
        self.expr(&j.condition);
        if let Some(asof) = &j.asof {
            self.expr(&asof.left_time);
            self.expr(&asof.right_time);
            if let Some(t) = &asof.tolerance {
                self.expr(t);
            }
        }
    }

    fn expr(&mut self, e: &crate::sdbql::ast::Expression) {
        use crate::sdbql::ast::{BinaryOperator, Expression};
        if self.unknown {
            return;
        }
        match e {
            Expression::Subquery(q) => self.query(q),
            Expression::FunctionCall { name, args } => {
                self.function(name, args);
                for a in args {
                    self.expr(a);
                }
            }
            Expression::WindowFunctionCall { function, .. } => {
                if UNCACHEABLE_FUNCTIONS
                    .iter()
                    .any(|f| function.eq_ignore_ascii_case(f))
                {
                    self.unknown = true;
                }
                e.for_each_child(&mut |c| self.expr(c));
            }
            // `~~` embeds its operands with a model.
            Expression::BinaryOp {
                op: BinaryOperator::SemanticMatch,
                ..
            } => self.unknown = true,
            Expression::Lambda { params, body } => {
                self.bound.extend(params.iter().cloned());
                self.expr(body);
            }
            other => other.for_each_child(&mut |c| self.expr(c)),
        }
    }

    fn function(&mut self, name: &str, args: &[crate::sdbql::ast::Expression]) {
        use crate::sdbql::ast::Expression;
        let upper = name.to_ascii_uppercase();
        if UNCACHEABLE_FUNCTIONS.contains(&upper.as_str()) {
            self.unknown = true;
            return;
        }
        // Without their date these two read the clock: the answer of one
        // minute is not the next one's.
        if matches!(upper.as_str(), "CRON_NEXT" | "CRON_MATCHES") && args.len() < 2 {
            self.unknown = true;
            return;
        }
        if COLLECTION_ARG_FUNCTIONS.contains(&upper.as_str()) {
            match args.first() {
                Some(Expression::Literal(serde_json::Value::String(c))) => self.source(c),
                _ => self.unknown = true,
            }
            return;
        }
        if upper == "DOCUMENT" {
            // DOCUMENT("c/k"), DOCUMENT(["c/k", ...]) or DOCUMENT("c", "k"):
            // cacheable only when every collection is spelled out literally.
            let id_collection = |v: &serde_json::Value| -> Option<String> {
                v.as_str()
                    .and_then(|s| s.split_once('/'))
                    .map(|(c, _)| c.to_string())
            };
            match args {
                [Expression::Literal(serde_json::Value::String(c)), _] => self.source(c),
                [Expression::Literal(v @ serde_json::Value::String(_))] => match id_collection(v) {
                    Some(c) => self.source(&c),
                    None => self.unknown = true,
                },
                [Expression::Literal(serde_json::Value::Array(ids))] => {
                    for id in ids {
                        match id_collection(id) {
                            Some(c) => self.source(&c),
                            None => self.unknown = true,
                        }
                    }
                }
                [Expression::Array(items)] => {
                    for item in items {
                        match item {
                            Expression::Literal(v) => match id_collection(v) {
                                Some(c) => self.source(&c),
                                None => self.unknown = true,
                            },
                            _ => self.unknown = true,
                        }
                    }
                }
                _ => self.unknown = true,
            }
        }
    }
}

/// The collections a parsed query reads, from the AST — every FOR/JOIN
/// source, subqueries, CTEs and set-operation operands, and the literal
/// collection arguments of `DOCUMENT()` and the search functions.
///
/// `None` when the set cannot be determined statically (a collection named by
/// a variable or bind variable, a graph traversal, a model call, ...): the
/// caller must then not cache (audit P2). This replaces a scan for the
/// literal `" IN "`, which missed newlines, tabs, JOIN targets, `DOCUMENT()`
/// and backticked names.
pub fn cacheable_collections(query: &crate::sdbql::Query) -> Option<CollectionRefs> {
    let mut walk = CollectionWalk::default();
    walk.query(query);
    if walk.unknown {
        return None;
    }
    let mut refs = CollectionRefs::default();
    for name in walk.sources {
        if walk.bound.contains(&name) {
            refs.maybe.push(name);
        } else {
            refs.required.push(name);
        }
    }
    Some(refs)
}

/// The tag each collection a query reads at (`FOR … OPTIONS {tag}`, card
/// #981), for the collections read at one. A collection is read at one tag
/// in a query, or as it is: a query that reads it both ways, or at two tags,
/// is refused.
pub fn columnar_tags(
    query: &crate::sdbql::Query,
) -> crate::error::DbResult<HashMap<String, String>> {
    let mut walk = CollectionWalk::default();
    walk.query(query);
    let mut seen: HashMap<String, Option<String>> = HashMap::new();
    for (name, tag) in walk.tags {
        match seen.get(&name) {
            Some(before) if *before != tag => {
                return Err(crate::error::DbError::BadRequest(format!(
                    "A query reads '{name}' at one tag, or as it is, not both"
                )))
            }
            _ => {
                seen.insert(name, tag);
            }
        }
    }
    Ok(seen
        .into_iter()
        .filter_map(|(name, tag)| tag.map(|tag| (name, tag)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::query_cache::{extract_collections_from_key, LOOKUPS};
    use serde_json::json;
    use std::sync::atomic::Ordering;

    #[test]
    fn test_put_and_get() {
        let cache = QueryCache::new(10, 60);
        cache.put("db/coll:abc".to_string(), vec![json!({"a": 1})]);
        let got = cache.get("db/coll:abc");
        assert!(got.is_some());
        assert_eq!(got.unwrap().len(), 1);
    }

    #[test]
    fn test_get_missing() {
        let cache = QueryCache::new(10, 60);
        assert!(cache.get("db/coll:missing").is_none());
    }

    fn thread_lookups() -> (u64, u64) {
        LOOKUPS.with(|counts| {
            (
                counts.hits.load(Ordering::Relaxed),
                counts.misses.load(Ordering::Relaxed),
            )
        })
    }

    #[test]
    fn test_hit_and_miss_counters() {
        let cache = QueryCache::new(10, 60);
        let (hits, misses) = thread_lookups();
        assert!(cache.get("db/users:1").is_none());
        cache.put("db/users:1".to_string(), vec![json!(1)]);
        assert!(cache.get("db/users:1").is_some());
        assert!(cache.get("db/users:1").is_some());
        let (hits_after, misses_after) = thread_lookups();
        assert_eq!(misses_after - misses, 1);
        assert_eq!(hits_after - hits, 2);
        assert_eq!(cache.stats().entries, 1);
    }

    #[test]
    fn test_expired_entry_counts_as_a_miss() {
        // A zero TTL is already expired on the next lookup.
        let cache = QueryCache::new(10, 0);
        let (hits, misses) = thread_lookups();
        cache.put("db/users:1".to_string(), vec![json!(1)]);
        assert!(cache.get("db/users:1").is_none());
        let (hits_after, misses_after) = thread_lookups();
        assert_eq!(hits_after, hits);
        assert_eq!(misses_after - misses, 1);
    }

    #[test]
    fn test_invalidate_collection() {
        let cache = QueryCache::new(10, 60);
        cache.put("db/users:1".to_string(), vec![json!({"a": 1})]);
        cache.put("db/orders:2".to_string(), vec![json!({"b": 2})]);
        cache.put("db/users,orders:3".to_string(), vec![json!({"c": 3})]);

        cache.invalidate_collection("users");
        // Key referencing only users: gone
        assert!(cache.get("db/users:1").is_none());
        // Key referencing only orders: still there
        assert!(cache.get("db/orders:2").is_some());
        // Key referencing both: also gone (it referenced users)
        assert!(cache.get("db/users,orders:3").is_none());
    }

    #[test]
    fn test_invalidate_all() {
        let cache = QueryCache::new(10, 60);
        cache.put("db/users:1".to_string(), vec![json!({"a": 1})]);
        cache.put("db/orders:2".to_string(), vec![json!({"b": 2})]);
        cache.invalidate_all();
        assert!(cache.get("db/users:1").is_none());
        assert!(cache.get("db/orders:2").is_none());
    }

    #[test]
    fn test_invalidate_database() {
        let cache = QueryCache::new(10, 60);
        cache.put("app/layouts:1".to_string(), vec![json!("ghost1")]);
        cache.put("app/:2".to_string(), vec![json!(1)]);
        cache.put("app2/layouts:3".to_string(), vec![json!("kept")]);
        cache.put("other/users:4".to_string(), vec![json!("kept")]);

        cache.invalidate_database("app");
        assert!(cache.get("app/layouts:1").is_none());
        assert!(cache.get("app/:2").is_none());
        // `app2` only shares a prefix with `app`.
        assert!(cache.get("app2/layouts:3").is_some());
        assert!(cache.get("other/users:4").is_some());
        // The dropped entry is gone from the collection index too.
        cache.invalidate_collection("layouts");
        assert!(cache.get("app2/layouts:3").is_none());
        assert_eq!(cache.index_len(), 1);
    }

    #[test]
    fn test_extract_collections() {
        let mut got = extract_collections_from_key("db/users,orders:abc");
        got.sort();
        assert_eq!(got, vec!["orders".to_string(), "users".to_string()]);
        assert_eq!(
            extract_collections_from_key("db/:abc"),
            Vec::<String>::new()
        );
        assert_eq!(
            extract_collections_from_key("no_slash"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn test_eviction() {
        let cache = QueryCache::new(2, 60);
        cache.put("db/a:1".to_string(), vec![json!({"a": 1})]);
        cache.put("db/b:2".to_string(), vec![json!({"b": 2})]);
        // This triggers eviction of half the entries.
        cache.put("db/c:3".to_string(), vec![json!({"c": 3})]);
        // We don't assert which key was evicted, only that the cache still works.
        let stats = cache.stats();
        assert!(stats.entries <= 2);
        // The invalidation index never holds more collections than live
        // entries reference (evicted entries are pruned, empty sets dropped).
        assert!(cache.index_len() <= stats.entries);
    }

    #[test]
    fn test_invalidate_prunes_index() {
        let cache = QueryCache::new(10, 60);
        cache.put("db/users:1".to_string(), vec![json!({"a": 1})]);
        cache.put("db/users,orders:2".to_string(), vec![json!({"b": 2})]);
        assert_eq!(cache.index_len(), 2); // users + orders

        cache.invalidate_collection("users");
        // Both entries referenced users, so the orders set emptied out and
        // its index entry must be gone too (no leak of empty sets).
        assert_eq!(cache.index_len(), 0);
        assert_eq!(cache.stats().entries, 0);
    }

    fn refs(q: &str) -> Option<CollectionRefs> {
        cacheable_collections(&crate::sdbql::parse(q).unwrap())
    }

    fn required(q: &str) -> Vec<String> {
        refs(q).expect("cacheable").required
    }

    #[test]
    fn qualify_is_walked_and_sample_is_never_cached() {
        let mut found = required("FOR d IN ca QUALIFY d.x IN (FOR y IN cb RETURN y.x) RETURN d");
        found.sort();
        assert_eq!(found, vec!["ca".to_string(), "cb".to_string()]);
        assert!(refs("FOR d IN ca SAMPLE 2 RETURN d").is_none());
        assert!(refs("RETURN (FOR d IN ca SAMPLE 2 RETURN d)").is_none());
    }

    #[test]
    fn test_hash_query_format() {
        let p = crate::sdbql::QueryPrincipal::from_roles("alice", vec!["viewer".into()]);
        let key = hash_query(
            "mydb",
            "FOR doc IN users RETURN doc",
            &std::collections::HashMap::new(),
            &p,
            &["users".to_string()],
        );
        assert!(key.starts_with("mydb/users:"));
        assert_eq!(
            extract_collections_from_key(&key),
            vec!["users".to_string()]
        );
    }

    #[test]
    fn test_key_differs_per_principal() {
        let q = "FOR o IN orders RETURN o";
        let vars = std::collections::HashMap::new();
        let colls = ["orders".to_string()];
        let admin = crate::sdbql::QueryPrincipal::from_roles("root", vec!["admin".into()]);
        let viewer = crate::sdbql::QueryPrincipal::from_roles("bob", vec!["viewer".into()]);
        let viewer2 = crate::sdbql::QueryPrincipal::from_roles("carol", vec!["viewer".into()]);
        let k_admin = hash_query("db", q, &vars, &admin, &colls);
        let k_viewer = hash_query("db", q, &vars, &viewer, &colls);
        let k_viewer2 = hash_query("db", q, &vars, &viewer2, &colls);
        assert_ne!(k_admin, k_viewer);
        // Same roles, different user: CURRENT_USER-based row policies differ.
        assert_ne!(k_viewer, k_viewer2);
        // Role order does not matter.
        let a = crate::sdbql::QueryPrincipal::from_roles("u", vec!["a".into(), "b".into()]);
        let b = crate::sdbql::QueryPrincipal::from_roles("u", vec!["b".into(), "a".into()]);
        assert_eq!(
            hash_query("db", q, &vars, &a, &colls),
            hash_query("db", q, &vars, &b, &colls)
        );
    }

    #[test]
    fn test_collections_from_ast() {
        assert_eq!(required("FOR doc IN users RETURN doc"), vec!["users"]);
        // Newlines / tabs around IN, which the old " IN " scan missed.
        assert_eq!(required("FOR doc\nIN\tusers\nRETURN doc"), vec!["users"]);
        // Subquery and JOIN-like nesting.
        let mut got = required(
            "FOR u IN users LET os = (FOR o IN orders FILTER o.u == u._key RETURN o) RETURN os",
        );
        got.sort();
        assert_eq!(got, vec!["orders", "users"]);
        // DOCUMENT with a literal id.
        let mut got = required("FOR u IN users RETURN DOCUMENT(\"teams/t1\")");
        got.sort();
        assert_eq!(got, vec!["teams", "users"]);
        assert_eq!(
            required(r#"FOR p IN NEAR("places", {lat: 1, lon: 2}, 100, "loc") RETURN p._key"#),
            vec!["places"]
        );
    }

    #[test]
    fn test_uncacheable_queries() {
        // Principal-dependent functions.
        assert!(refs("RETURN CURRENT_USER()").is_none());
        assert!(refs("FOR d IN docs FILTER CAN(\"read\", d) RETURN d").is_none());
        assert!(refs("RETURN CURRENT_ROLES()").is_none());
        // Collection chosen at run time.
        assert!(refs("FOR d IN docs RETURN DOCUMENT(d.ref)").is_none());
        assert!(refs("RETURN COLLECTION_COUNT(@c)").is_none());
        assert!(refs(r#"RETURN NEAR(@c, {lat: 1, lon: 2}, 100, "loc")"#).is_none());
        // Graph traversal reads vertex collections by _id.
        assert!(refs("FOR v IN 1..2 OUTBOUND \"users/a\" follows RETURN v").is_none());
        // A cron function without its date reads the clock; with one it
        // is a function of its arguments.
        assert!(refs(r#"RETURN CRON_NEXT("0 9 * * *")"#).is_none());
        assert!(refs(r#"FOR j IN jobs FILTER CRON_MATCHES(j.cron) RETURN j"#).is_none());
        assert!(refs(r#"RETURN CRON_NEXT("0 9 * * *", "2026-12-05")"#).is_some());
        assert!(
            refs(r#"FOR j IN jobs RETURN CRON_MATCHES(j.cron, j.at, "Europe/Paris")"#).is_some()
        );
    }

    #[test]
    fn test_let_variable_is_not_required_collection() {
        let r = refs("LET xs = [1, 2] FOR x IN xs RETURN x").expect("cacheable");
        assert!(r.required.is_empty());
        assert_eq!(r.maybe, vec!["xs".to_string()]);
    }

    #[test]
    fn test_put_if_current_skips_after_invalidation() {
        let cache = QueryCache::new(10, 60);
        let gen = current_generation();
        // Any invalidation (on any cache instance) bumps the generation.
        cache.invalidate_collection("users");
        cache.put_if_current("db/users:1".to_string(), vec![json!(1)], gen);
        assert!(cache.get("db/users:1").is_none());
        let gen = current_generation();
        cache.put_if_current("db/users:1".to_string(), vec![json!(1)], gen);
        // Another test may bump the global generation concurrently; only
        // assert the negative case strictly.
        let _ = cache.get("db/users:1");
    }

    #[test]
    fn test_index_name_normalises() {
        assert_eq!(index_name("mydb:users"), "users");
        assert_eq!(index_name("users"), "users");
        assert_eq!(index_name("`users`"), "users");
    }
}
