use crate::error::{DbError, DbResult};
use crate::queue::{Job, JobStatus};
use crate::storage::collection::ChangeEvent;
use crate::storage::{Document, StorageEngine};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

/// Trigger event types
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum TriggerEvent {
    Insert,
    Update,
    Delete,
}

impl TriggerEvent {
    pub fn as_str(&self) -> &'static str {
        match self {
            TriggerEvent::Insert => "insert",
            TriggerEvent::Update => "update",
            TriggerEvent::Delete => "delete",
        }
    }
}

/// A trigger that fires when documents are modified
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Trigger {
    #[serde(rename = "_key")]
    pub id: String,
    #[serde(rename = "_rev", skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Human-readable name
    pub name: String,
    /// Collection to watch
    pub collection: String,
    /// Events that trigger execution (insert, update, delete)
    pub events: Vec<TriggerEvent>,
    /// Path to the Lua script in _scripts collection. Empty when the trigger
    /// dispatches via `webhook_url` instead.
    #[serde(default)]
    pub script_path: String,
    /// Outbound HTTP webhook URL. When set, the worker POSTs the trigger
    /// payload to this URL instead of running a Lua script.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_url: Option<String>,
    /// Per-trigger webhook secret; overrides the `SOLI_WEBHOOK_SECRET` env var.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_secret: Option<String>,
    /// Extra HTTP headers to attach to the outbound webhook request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_headers: Option<HashMap<String, String>>,
    /// Queue name for job execution
    #[serde(default = "default_queue")]
    pub queue: String,
    /// Job priority (higher = more important)
    #[serde(default)]
    pub priority: i32,
    /// Maximum retry attempts
    #[serde(default = "default_max_retries")]
    pub max_retries: i32,
    /// Whether the trigger is active
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Optional SDBQL expression over `doc` (the new document, or the deleted
    /// one), `old` (the previous version, else null) and `event`. The trigger
    /// fires only when it is truthy; an error counts as false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// Creation timestamp
    pub created_at: u64,
    /// Last update timestamp
    pub updated_at: u64,
}

fn default_queue() -> String {
    "default".to_string()
}

fn default_max_retries() -> i32 {
    5
}

fn default_enabled() -> bool {
    true
}

impl Trigger {
    /// Create a new trigger
    pub fn new(
        name: String,
        collection: String,
        events: Vec<TriggerEvent>,
        script_path: String,
    ) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        Self {
            id: uuid::Uuid::new_v4().to_string(),
            revision: None,
            name,
            collection,
            events,
            script_path,
            webhook_url: None,
            webhook_secret: None,
            webhook_headers: None,
            queue: default_queue(),
            priority: 0,
            max_retries: default_max_retries(),
            enabled: default_enabled(),
            filter: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Check if this trigger should fire for a given event
    pub fn matches_event(&self, event: &TriggerEvent) -> bool {
        self.enabled && self.events.contains(event)
    }

    /// Parse a filter expression, rejecting anything that is not a single
    /// expression (`RETURN` is prepended, so a clause cannot be smuggled in).
    pub fn parse_filter(filter: &str) -> DbResult<crate::sdbql::Expression> {
        let query = crate::sdbql::parse(&format!("RETURN ({})", filter))?;
        let is_bare = query.let_clauses.is_empty()
            && query.for_clauses.is_empty()
            && query.join_clauses.is_empty()
            && query.filter_clauses.is_empty()
            && query.body_clauses.is_empty();
        let expr = match query.return_clause {
            Some(r) if is_bare => r.expression,
            _ => {
                return Err(DbError::BadRequest(
                    "trigger filter must be a single SDBQL expression".to_string(),
                ))
            }
        };
        // A filter runs on every matching write, outside any request, so it
        // must not write: a subquery such as `(FOR i IN 1..1 INSERT … INTO
        // _admins RETURN 1)` would otherwise run on each document change.
        if crate::sdbql::ast::expression_mutates(&expr) {
            return Err(DbError::BadRequest(
                "trigger filter must not write (no INSERT/UPDATE/REMOVE/UPSERT or \
                 state-changing function)"
                    .to_string(),
            ));
        }
        Ok(expr)
    }

    /// Whether the filter (if any) lets this change through.
    pub fn filter_passes(
        &self,
        storage: &StorageEngine,
        db_name: &str,
        event: &TriggerEvent,
        doc: &Document,
        old_doc: Option<&JsonValue>,
    ) -> bool {
        let Some(filter) = self.filter.as_deref().filter(|f| !f.trim().is_empty()) else {
            return true;
        };
        let result = Self::parse_filter(filter).and_then(|expr| {
            let executor = crate::sdbql::QueryExecutor::with_database_and_bind_vars(
                storage,
                db_name.to_string(),
                HashMap::new(),
            )
            // Read-only, never the server: a filter that slipped past
            // `parse_filter` still could not write or create indexes.
            .with_principal(crate::sdbql::QueryPrincipal {
                user: format!("trigger:{}", self.name),
                roles: Vec::new(),
                can_read: true,
                can_write: false,
                can_admin: false,
                admin_of_database: false,
            })
            .with_timeout(Duration::from_secs(1));
            let mut ctx = crate::sdbql::executor::types::Context::default();
            ctx.insert("doc".to_string(), doc.to_value());
            ctx.insert(
                "old".to_string(),
                old_doc.cloned().unwrap_or(JsonValue::Null),
            );
            ctx.insert(
                "event".to_string(),
                JsonValue::String(event.as_str().to_string()),
            );
            executor.evaluate_filter_with_context(&expr, &ctx)
        });
        match result {
            Ok(pass) => pass,
            Err(e) => {
                tracing::warn!("Trigger '{}' filter failed, not firing: {}", self.name, e);
                false
            }
        }
    }
}

/// Parameters passed to the trigger script
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TriggerJobParams {
    /// Name of the trigger that fired
    pub trigger_name: String,
    /// Event type (insert, update, delete)
    pub event: String,
    /// Collection name
    pub collection: String,
    /// Document key
    pub key: String,
    /// New document data (for insert/update)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<JsonValue>,
    /// Previous document data (for update/delete)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_data: Option<JsonValue>,
    /// How many triggers led to this job: 1 for a write made by a client,
    /// one more for a write made by a trigger's script (card #1215).
    #[serde(default)]
    pub depth: u32,
}

/// A trigger whose script writes a collection with a trigger fires again:
/// past this many in a chain, the write fires none (card #1215).
pub const MAX_TRIGGER_DEPTH: u32 = 8;

thread_local! {
    static DEPTH_ON_THREAD: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

tokio::task_local! {
    static DEPTH_IN_TASK: u32;
}

/// The trigger depth of the write being made here: that of the trigger job
/// whose script runs on this thread or task, 0 for a client's write.
pub fn current_depth() -> u32 {
    DEPTH_ON_THREAD
        .with(|d| d.get())
        .or_else(|| DEPTH_IN_TASK.try_with(|d| *d).ok())
        .unwrap_or(0)
}

/// Run `f` on this thread at trigger depth `depth` (a script on a blocking
/// thread of the Lua pool).
pub fn at_depth_on_thread<T>(depth: u32, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<u32>);
    impl Drop for Restore {
        fn drop(&mut self) {
            DEPTH_ON_THREAD.with(|d| d.set(self.0));
        }
    }
    let _restore = Restore(DEPTH_ON_THREAD.with(|d| d.replace(Some(depth))));
    f()
}

/// Run `f` at trigger depth `depth` in this task (a trigger job's script).
pub async fn at_depth<F: std::future::Future>(depth: u32, f: F) -> F::Output {
    DEPTH_IN_TASK.scope(depth, f).await
}

/// Upper bound on how long a cached trigger set is trusted, for writers of
/// `_triggers` that bypass the collection's change broadcast.
const TRIGGER_CACHE_MAX_AGE: Duration = Duration::from_secs(30);

/// One database's enabled triggers, grouped by watched collection.
///
/// Audit P6: every document write used to scan and deserialise the whole
/// `_triggers` collection. The entry stays valid while its subscription to
/// `_triggers`' change broadcast is empty — any insert, update, delete or
/// truncate there, through whichever code path, marks it stale — and while it
/// still refers to the same `_triggers` handle, so a dropped and recreated
/// collection (or another `StorageEngine` in the same process) never matches.
struct TriggerCacheEntry {
    source: Arc<broadcast::Sender<ChangeEvent>>,
    changes: broadcast::Receiver<ChangeEvent>,
    loaded_at: Instant,
    by_collection: HashMap<String, Vec<Trigger>>,
}

impl TriggerCacheEntry {
    fn is_fresh(&mut self, source: &Arc<broadcast::Sender<ChangeEvent>>) -> bool {
        Arc::ptr_eq(&self.source, source)
            && self.loaded_at.elapsed() < TRIGGER_CACHE_MAX_AGE
            && matches!(
                self.changes.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            )
    }
}

fn trigger_cache() -> &'static dashmap::DashMap<String, TriggerCacheEntry> {
    static CACHE: OnceLock<dashmap::DashMap<String, TriggerCacheEntry>> = OnceLock::new();
    CACHE.get_or_init(dashmap::DashMap::new)
}

/// Drop the cached triggers of `db_name`. The trigger CRUD endpoints call
/// this after every write; any other writer of `_triggers` is caught by the
/// change subscription or, failing that, by the maximum age.
pub fn invalidate_trigger_cache(db_name: &str) {
    trigger_cache().remove(db_name);
}

/// Manager for trigger operations
pub struct TriggerManager {
    storage: Arc<StorageEngine>,
    notifier: Option<broadcast::Sender<()>>,
}

impl TriggerManager {
    pub fn new(storage: Arc<StorageEngine>) -> Self {
        Self {
            storage,
            notifier: None,
        }
    }

    /// Set queue notifier for immediate job processing
    pub fn with_notifier(mut self, notifier: broadcast::Sender<()>) -> Self {
        self.notifier = Some(notifier);
        self
    }

    /// Get all triggers for a collection
    pub fn get_triggers_for_collection(
        &self,
        db_name: &str,
        collection_name: &str,
    ) -> DbResult<Vec<Trigger>> {
        let db = self.storage.get_database(db_name)?;

        // Ensure _triggers collection exists
        let triggers_coll = match db.get_collection("_triggers") {
            Ok(coll) => coll,
            Err(_) => return Ok(Vec::new()), // No triggers collection = no triggers
        };

        let source = triggers_coll.change_sender.clone();
        let cache = trigger_cache();
        if let Some(mut entry) = cache.get_mut(db_name) {
            if entry.is_fresh(&source) {
                return Ok(entry
                    .by_collection
                    .get(collection_name)
                    .cloned()
                    .unwrap_or_default());
            }
        }

        // Subscribe before scanning: a write that lands mid-scan then shows
        // up as a pending change and forces a reload next time, instead of
        // being lost.
        let changes = source.subscribe();
        let mut by_collection: HashMap<String, Vec<Trigger>> = HashMap::new();
        for doc in triggers_coll.scan(None) {
            if let Ok(trigger) = serde_json::from_value::<Trigger>(doc.to_value()) {
                if trigger.enabled {
                    by_collection
                        .entry(trigger.collection.clone())
                        .or_default()
                        .push(trigger);
                }
            }
        }
        let triggers = by_collection
            .get(collection_name)
            .cloned()
            .unwrap_or_default();
        cache.insert(
            db_name.to_string(),
            TriggerCacheEntry {
                source,
                changes,
                loaded_at: Instant::now(),
                by_collection,
            },
        );

        Ok(triggers)
    }

    /// Fire triggers for a document operation
    pub fn fire_triggers(
        &self,
        db_name: &str,
        collection_name: &str,
        event: TriggerEvent,
        doc: &Document,
        old_doc: Option<&JsonValue>,
    ) -> DbResult<Vec<String>> {
        // Skip triggers for system collections
        if collection_name.starts_with('_') {
            return Ok(Vec::new());
        }
        // A chain of triggers writing each other's collections, or its own,
        // stops here instead of running for ever (card #1215).
        if current_depth() >= MAX_TRIGGER_DEPTH {
            tracing::warn!(
                "Triggers of {}/{} not fired: {} triggers led to this write (the most is {})",
                db_name,
                collection_name,
                current_depth(),
                MAX_TRIGGER_DEPTH
            );
            return Ok(Vec::new());
        }

        let triggers = self.get_triggers_for_collection(db_name, collection_name)?;
        let mut job_ids = Vec::new();

        for trigger in triggers {
            if !trigger.matches_event(&event) {
                continue;
            }
            if !trigger.filter_passes(&self.storage, db_name, &event, doc, old_doc) {
                continue;
            }

            // Create job for this trigger
            match self.create_trigger_job(db_name, &trigger, &event, doc, old_doc) {
                Ok(job_id) => {
                    tracing::info!(
                        "Trigger '{}' fired for {} on {}/{}: created job {}",
                        trigger.name,
                        event.as_str(),
                        collection_name,
                        &doc.key,
                        job_id
                    );
                    job_ids.push(job_id);
                }
                Err(e) => {
                    tracing::error!("Failed to create job for trigger '{}': {}", trigger.name, e);
                }
            }
        }

        // Notify queue workers if we created any jobs
        if !job_ids.is_empty() {
            if let Some(ref notifier) = self.notifier {
                let _ = notifier.send(());
            }
        }

        Ok(job_ids)
    }

    /// Create a job for a trigger
    fn create_trigger_job(
        &self,
        db_name: &str,
        trigger: &Trigger,
        event: &TriggerEvent,
        doc: &Document,
        old_doc: Option<&JsonValue>,
    ) -> DbResult<String> {
        let db = self.storage.get_database(db_name)?;

        // Ensure _jobs collection exists
        if db.get_collection("_jobs").is_err() {
            db.create_collection("_jobs".to_string(), None)?;
        }

        let jobs_coll = db.get_collection("_jobs")?;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // Build job params
        let depth = current_depth() + 1;
        let params = TriggerJobParams {
            trigger_name: trigger.name.clone(),
            event: event.as_str().to_string(),
            collection: trigger.collection.clone(),
            key: doc.key.clone(),
            data: match event {
                TriggerEvent::Delete => None,
                _ => Some(doc.to_value()),
            },
            old_data: old_doc.cloned(),
            depth,
        };

        let job = Job {
            id: uuid::Uuid::new_v4().to_string(),
            revision: None,
            queue: trigger.queue.clone(),
            priority: trigger.priority,
            script_path: trigger.script_path.clone(),
            webhook_url: trigger.webhook_url.clone(),
            webhook_secret: trigger.webhook_secret.clone(),
            webhook_headers: trigger.webhook_headers.clone(),
            params: serde_json::to_value(&params).unwrap_or(JsonValue::Null),
            status: JobStatus::Pending,
            retry_count: 0,
            max_retries: trigger.max_retries,
            last_error: None,
            cron_job_id: None,
            run_at: now,
            created_at: now,
            started_at: None,
            completed_at: None,
        };

        let job_id = job.id.clone();
        let job_val = serde_json::to_value(&job)
            .map_err(|e| DbError::InternalError(format!("Failed to serialize job: {}", e)))?;

        jobs_coll.insert(job_val)?;

        Ok(job_id)
    }
}

/// Fires the triggers of every write a collection commits, whatever the path
/// of the write: the document API, SDBQL, the driver, Lua, an import, a
/// transaction's commit (card #1215; the document handlers alone fired them
/// before). Set on the engine by the server (`create_router`); writes
/// applied from another node are not told (`storage::change_hook`).
pub struct TriggerHook {
    storage: std::sync::Weak<StorageEngine>,
    notifier: Option<broadcast::Sender<()>>,
}

impl TriggerHook {
    pub fn new(storage: &Arc<StorageEngine>, notifier: Option<broadcast::Sender<()>>) -> Self {
        Self {
            storage: Arc::downgrade(storage),
            notifier,
        }
    }

    fn manager(&self) -> Option<TriggerManager> {
        let storage = self.storage.upgrade()?;
        let manager = TriggerManager::new(storage);
        Some(match &self.notifier {
            Some(n) => manager.with_notifier(n.clone()),
            None => manager,
        })
    }
}

impl crate::storage::change_hook::ChangeHook for TriggerHook {
    fn wants(&self, collection: &str) -> bool {
        let Some((db, coll)) = collection.split_once(':') else {
            return false;
        };
        if coll.starts_with('_') {
            return false;
        }
        self.manager().is_some_and(|m| {
            m.get_triggers_for_collection(db, coll)
                .is_ok_and(|t| !t.is_empty())
        })
    }

    fn changed(&self, collection: &str, event: &ChangeEvent) {
        use crate::storage::collection::ChangeType;
        let Some((db, coll)) = collection.split_once(':') else {
            return;
        };
        let kind = match event.type_ {
            ChangeType::Insert => TriggerEvent::Insert,
            ChangeType::Update => TriggerEvent::Update,
            ChangeType::Delete => TriggerEvent::Delete,
            ChangeType::Truncate => return,
        };
        let Some(manager) = self.manager() else {
            return;
        };
        let doc = event
            .data
            .clone()
            .or_else(|| event.old_data.clone())
            .and_then(|v| serde_json::from_value::<Document>(v).ok())
            .unwrap_or_else(|| Document::with_key(coll, event.key.clone(), serde_json::json!({})));
        if let Err(e) = manager.fire_triggers(db, coll, kind, &doc, event.old_data.as_ref()) {
            tracing::error!("Triggers of {}/{} on {}: {}", db, coll, event.key, e);
        }
    }
}

/// Standalone function to fire triggers (for use from collection operations)
pub fn fire_collection_triggers(
    storage: &Arc<StorageEngine>,
    notifier: Option<&broadcast::Sender<()>>,
    db_name: &str,
    collection_name: &str,
    event: TriggerEvent,
    doc: &Document,
    old_doc: Option<&JsonValue>,
) -> DbResult<Vec<String>> {
    let mut manager = TriggerManager::new(storage.clone());
    if let Some(n) = notifier {
        manager = manager.with_notifier(n.clone());
    }
    manager.fire_triggers(db_name, collection_name, event, doc, old_doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_trigger_event_serialization() {
        let event = TriggerEvent::Insert;
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(json, "\"insert\"");

        let parsed: TriggerEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, TriggerEvent::Insert);
    }

    #[test]
    fn test_trigger_creation() {
        let trigger = Trigger::new(
            "test_trigger".to_string(),
            "users".to_string(),
            vec![TriggerEvent::Insert, TriggerEvent::Update],
            "triggers/welcome.lua".to_string(),
        );

        assert_eq!(trigger.name, "test_trigger");
        assert_eq!(trigger.collection, "users");
        assert_eq!(trigger.events.len(), 2);
        assert!(trigger.enabled);
        assert_eq!(trigger.queue, "default");
        assert_eq!(trigger.max_retries, 5);
    }

    #[test]
    fn test_trigger_matches_event() {
        let trigger = Trigger::new(
            "test".to_string(),
            "users".to_string(),
            vec![TriggerEvent::Insert],
            "test.lua".to_string(),
        );

        assert!(trigger.matches_event(&TriggerEvent::Insert));
        assert!(!trigger.matches_event(&TriggerEvent::Update));
        assert!(!trigger.matches_event(&TriggerEvent::Delete));
    }

    #[test]
    fn test_trigger_filter() {
        let tmp = tempfile::TempDir::new().unwrap();
        let storage = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
        storage.create_database("d".to_string()).unwrap();
        let mut t = Trigger::new(
            "t".to_string(),
            "users".to_string(),
            vec![TriggerEvent::Update],
            "s.lua".to_string(),
        );
        let doc =
            |age: i64| Document::with_key("users", "k".into(), serde_json::json!({"age": age}));
        let old = serde_json::json!({"age": 1});
        let passes = |t: &Trigger, d: &Document| {
            t.filter_passes(&storage, "d", &TriggerEvent::Update, d, Some(&old))
        };

        assert!(passes(&t, &doc(1)), "no filter always passes");
        t.filter = Some("doc.age > old.age".to_string());
        assert!(passes(&t, &doc(5)));
        assert!(!passes(&t, &doc(1)));
        t.filter = Some("doc.age >".to_string());
        assert!(!passes(&t, &doc(5)), "a broken filter fails closed");

        assert!(Trigger::parse_filter("doc.x == 1").is_ok());
        // Writing is refused, however deep the subquery sits.
        for writing in [
            "LENGTH((FOR i IN 1..1 INSERT {a: 1} INTO _admins RETURN 1)) > 0",
            "doc.x == 1 AND LENGTH((FOR u IN users REMOVE u IN users RETURN 1)) > 0",
            "(FOR i IN 1..1 UPSERT {_key: 'k'} INSERT {} UPDATE {} IN c RETURN 1)[0] == 1",
        ] {
            assert!(
                Trigger::parse_filter(writing).is_err(),
                "accepted: {}",
                writing
            );
        }
        // A stored filter that writes (saved before this check) does not fire
        // and writes nothing.
        t.filter =
            Some("LENGTH((FOR i IN 1..1 INSERT {_key: 'x'} INTO c RETURN 1)) > 0".to_string());
        assert!(!passes(&t, &doc(5)));
        assert!(Trigger::parse_filter("1) FOR x IN y RETURN (x").is_err());
    }

    #[test]
    fn test_trigger_disabled() {
        let mut trigger = Trigger::new(
            "test".to_string(),
            "users".to_string(),
            vec![TriggerEvent::Insert],
            "test.lua".to_string(),
        );
        trigger.enabled = false;

        assert!(!trigger.matches_event(&TriggerEvent::Insert));
    }

    /// Audit P6: the cached trigger set follows writes to `_triggers` made
    /// directly on the collection, not only through the CRUD endpoints.
    #[test]
    fn trigger_cache_sees_direct_writes() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(StorageEngine::new(dir.path()).unwrap());
        storage.create_database("tdb".to_string()).unwrap();
        let db = storage.get_database("tdb").unwrap();
        db.create_collection("_triggers".to_string(), None).unwrap();
        let coll = db.get_collection("_triggers").unwrap();
        let manager = TriggerManager::new(storage.clone());

        assert!(manager
            .get_triggers_for_collection("tdb", "users")
            .unwrap()
            .is_empty());

        let t = Trigger::new(
            "t1".to_string(),
            "users".to_string(),
            vec![TriggerEvent::Insert],
            "a.lua".to_string(),
        );
        let id = t.id.clone();
        coll.insert(serde_json::to_value(&t).unwrap()).unwrap();
        assert_eq!(
            manager
                .get_triggers_for_collection("tdb", "users")
                .unwrap()
                .len(),
            1
        );
        // Served from cache while nothing changes.
        assert_eq!(
            manager
                .get_triggers_for_collection("tdb", "users")
                .unwrap()
                .len(),
            1
        );
        assert!(manager
            .get_triggers_for_collection("tdb", "orders")
            .unwrap()
            .is_empty());

        coll.delete(&id).unwrap();
        assert!(manager
            .get_triggers_for_collection("tdb", "users")
            .unwrap()
            .is_empty());
    }
}
