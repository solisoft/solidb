//! Sync Manager
//!
//! Coordinates offline-first synchronization between local storage and server.
//! Handles conflict resolution, network status, and background sync.

use crate::client::HttpClient;
use crate::sync::store::LocalStore;
use chrono::Utc;
use serde_json::Value;

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio::time::interval;
use tracing::{debug, error, info, warn};

/// Configuration for sync manager
#[derive(Clone, Debug)]
pub struct SyncConfig {
    /// Sync interval when online
    pub sync_interval_secs: u64,
    /// Maximum number of changes per batch
    pub batch_size: usize,
    /// Maximum retry attempts for failed changes
    pub max_retries: u32,
    /// Enable automatic background sync
    pub auto_sync: bool,
    /// Collections to sync (empty = all)
    pub collections: Vec<String>,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            sync_interval_secs: 30,
            batch_size: 100,
            max_retries: 5,
            auto_sync: true,
            collections: vec![],
        }
    }
}

/// Sync manager for offline-first synchronization
pub struct SyncManager {
    /// Local SQLite storage
    local_store: Arc<Mutex<LocalStore>>,
    /// HTTP client for server communication
    client: Arc<HttpClient>,
    /// Sync configuration
    config: SyncConfig,
    /// Current sync state
    state: Arc<RwLock<SyncState>>,
    /// Channel for sync commands
    command_tx: RwLock<Option<mpsc::Sender<SyncCommand>>>,
    /// Is currently syncing?
    is_syncing: Arc<RwLock<bool>>,
    /// Is online?
    is_online: Arc<RwLock<bool>>,
}

/// Current sync state
#[derive(Clone, Debug)]
struct SyncState {
    /// Last successful sync timestamp
    last_sync_at: Option<i64>,
    /// Number of pending changes
    pending_count: usize,
    /// Current sync session ID
    #[allow(dead_code)]
    session_id: Option<String>,
    /// Collections being synced
    active_collections: Vec<String>,
}

/// Commands that can be sent to the sync manager
#[derive(Debug)]
pub enum SyncCommand {
    /// Trigger a sync now
    SyncNow,
    /// Subscribe to a collection
    Subscribe {
        collection: String,
        filter: Option<String>,
    },
    /// Unsubscribe from a collection
    Unsubscribe { collection: String },
    /// Set online/offline status
    SetOnline(bool),
    /// Stop the sync manager
    Stop,
}

/// Result of a sync operation
#[derive(Debug, Clone)]
pub struct SyncResult {
    pub success: bool,
    pub pulled: usize,
    pub pushed: usize,
    pub conflicts: usize,
    pub errors: Vec<String>,
}

impl SyncManager {
    /// Create a new sync manager
    pub fn new(local_store: LocalStore, client: HttpClient, config: SyncConfig) -> Self {
        let state = SyncState {
            last_sync_at: None,
            pending_count: local_store.get_pending_changes().map_or(0, |p| p.len()),
            session_id: None,
            active_collections: config.collections.clone(),
        };

        Self {
            local_store: Arc::new(Mutex::new(local_store)),
            client: Arc::new(client),
            config,
            state: Arc::new(RwLock::new(state)),
            command_tx: RwLock::new(None),
            is_syncing: Arc::new(RwLock::new(false)),
            is_online: Arc::new(RwLock::new(true)),
        }
    }

    /// Start the sync manager with background task
    pub async fn start(&self) -> mpsc::Sender<SyncCommand> {
        let mut current = self.command_tx.write().await;
        if let Some(tx) = current.as_ref().filter(|tx| !tx.is_closed()) {
            return tx.clone();
        }
        let (tx, mut rx) = mpsc::channel(100);
        *current = Some(tx.clone());

        let local_store = self.local_store.clone();
        let client = self.client.clone();
        let config = self.config.clone();
        let state = self.state.clone();
        let is_syncing = self.is_syncing.clone();
        let is_online = self.is_online.clone();

        // Spawn background sync task
        tokio::spawn(async move {
            let mut sync_interval = interval(Duration::from_secs(config.sync_interval_secs.max(1)));

            loop {
                tokio::select! {
                    // Periodic sync
                    _ = sync_interval.tick(), if config.auto_sync => {
                        let online = *is_online.read().await;
                        if online {
                            let mut syncing = is_syncing.write().await;
                            if !*syncing {
                                *syncing = true;
                                drop(syncing);

                                    debug!("Starting periodic sync");
                                let mut store = local_store.lock().await;
                                let result = Self::do_sync(&mut store, &client, &config).await;
                                drop(store);

                                if let Ok(result) = result {
                                    let mut s = state.write().await;
                                    if result.success {
                                        s.last_sync_at = Some(Utc::now().timestamp_millis());
                                    }

                                }

                                *is_syncing.write().await = false;
                            }
                        }
                    }

                    // Handle commands
                    Some(cmd) = rx.recv() => {
                        match cmd {
                            SyncCommand::SyncNow => {
                                let mut syncing = is_syncing.write().await;
                                if !*syncing {
                                    *syncing = true;
                                    drop(syncing);

                                    info!("Manual sync triggered");
                                    let mut store = local_store.lock().await;
                                    let result = Self::do_sync(&mut store, &client, &config).await;
                                drop(store);

                                    if let Ok(result) = result {
                                        let mut s = state.write().await;
                                        if result.success {
                                            s.last_sync_at = Some(Utc::now().timestamp_millis());
                                        }
                                    }

                                    *is_syncing.write().await = false;
                                }
                            }
                            SyncCommand::Subscribe { collection, filter } => {
                                let mut store = local_store.lock().await;
                                if let Err(e) = store.subscribe_collection(&collection, filter.as_deref()) {
                                    error!("Failed to subscribe: {}", e);
                                } else {
                                    let mut s = state.write().await;
                                    if !s.active_collections.contains(&collection) {
                                        s.active_collections.push(collection.clone());
                                    }
                                    info!("Subscribed to collection: {}", collection);
                                }
                            }
                            SyncCommand::Unsubscribe { collection } => {
                                let mut store = local_store.lock().await;
                                if let Err(e) = store.unsubscribe_collection(&collection) {
                                    error!("Failed to unsubscribe: {}", e);
                                } else {
                                    let mut s = state.write().await;
                                    s.active_collections.retain(|c| c != &collection);
                                    info!("Unsubscribed from collection: {}", collection);
                                }
                            }
                            SyncCommand::SetOnline(online) => {
                                let mut is_online_guard = is_online.write().await;
                                *is_online_guard = online;
                                if online {
                                    info!("Going online - will sync");
                                } else {
                                    warn!("Going offline - queueing changes");
                                }
                            }
                            SyncCommand::Stop => {
                                info!("Sync manager stopping");
                                break;
                            }
                        }
                    }
                }
            }
        });

        tx
    }

    /// Perform a sync operation
    async fn do_sync(
        _store: &mut LocalStore,
        _client: &HttpClient,
        _config: &SyncConfig,
    ) -> Result<SyncResult, Box<dyn std::error::Error + Send + Sync>> {
        // A pending change may only be removed after a durable server ACK.
        // No transport currently implements this protocol.
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Offline synchronization is unavailable. Pending changes retained.",
        )
        .into())
    }

    pub async fn sync_now(&self) -> Result<SyncResult, Box<dyn std::error::Error + Send + Sync>> {
        let mut store = self.local_store.lock().await;
        Self::do_sync(&mut store, &self.client, &self.config).await
    }

    pub async fn pending_changes(
        &self,
    ) -> Result<Vec<super::store::PendingChange>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.local_store.lock().await.get_pending_changes()?)
    }

    pub async fn online(&self) -> bool {
        *self.is_online.read().await
    }

    #[cfg(feature = "mobile")]
    pub(crate) async fn local_subscriptions(&self) -> rusqlite::Result<Vec<String>> {
        Ok(self
            .local_store
            .lock()
            .await
            .get_subscriptions()?
            .into_iter()
            .map(|(name, _)| name)
            .collect())
    }

    #[cfg(feature = "mobile")]
    pub(crate) async fn set_local_subscription(
        &self,
        collection: &str,
        enabled: bool,
    ) -> rusqlite::Result<()> {
        let mut store = self.local_store.lock().await;
        if enabled {
            store.subscribe_collection(collection, None)
        } else {
            store.unsubscribe_collection(collection)
        }
    }

    /// Subscribe to a collection
    pub async fn subscribe(&self, collection: &str, filter: Option<&str>) {
        if let Some(tx) = self.command_tx.read().await.clone() {
            let _ = tx
                .send(SyncCommand::Subscribe {
                    collection: collection.to_string(),
                    filter: filter.map(|s| s.to_string()),
                })
                .await;
        }
    }

    /// Unsubscribe from a collection
    pub async fn unsubscribe(&self, collection: &str) {
        if let Some(tx) = self.command_tx.read().await.clone() {
            let _ = tx
                .send(SyncCommand::Unsubscribe {
                    collection: collection.to_string(),
                })
                .await;
        }
    }

    /// Set online/offline status
    pub async fn set_online(&self, online: bool) {
        *self.is_online.write().await = online;
    }

    /// Get current sync state
    pub async fn get_state(&self) -> (Option<i64>, usize) {
        let state = self.state.read().await;
        (state.last_sync_at, state.pending_count)
    }

    /// Stop the sync manager
    pub async fn stop(&self) {
        if let Some(tx) = self.command_tx.write().await.take() {
            let _ = tx.send(SyncCommand::Stop).await;
        }
    }

    /// Save a document locally (will be synced when online)
    pub async fn save_document(
        &self,
        collection: &str,
        key: &str,
        data: &Value,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut store = self.local_store.lock().await;

        // Generate version vector
        let device_id = store.device_id().to_string();
        let vector = format!("{{\"{}\": {}}}", device_id, Utc::now().timestamp_millis());

        // Save locally
        store.put_document(collection, key, data, &vector)?;

        // Add to pending changes
        store.add_pending_change(
            collection,
            key,
            if data.get("_key").is_some() {
                "UPDATE"
            } else {
                "INSERT"
            },
            Some(data),
            &vector,
        )?;

        // Update pending count in state
        let pending = store.get_pending_changes()?;
        drop(store);

        let mut state = self.state.write().await;
        state.pending_count = pending.len();

        debug!("Document saved locally: {} in {}", key, collection);
        Ok(())
    }

    /// Get a document from local storage
    pub async fn get_document(
        &self,
        collection: &str,
        key: &str,
    ) -> Result<Option<Value>, Box<dyn std::error::Error + Send + Sync>> {
        let store = self.local_store.lock().await;
        match store.get_document(collection, key)? {
            Some((data, _)) => Ok(Some(data)),
            None => Ok(None),
        }
    }

    /// Delete a document locally
    pub async fn delete_document(
        &self,
        collection: &str,
        key: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut store = self.local_store.lock().await;

        let device_id = store.device_id().to_string();
        let vector = format!("{{\"{}\": {}}}", device_id, Utc::now().timestamp_millis());

        // Mark as deleted locally
        store.delete_document(collection, key, &vector)?;

        // Add to pending changes
        store.add_pending_change(collection, key, "DELETE", None, &vector)?;

        let pending = store.get_pending_changes()?;
        drop(store);

        let mut state = self.state.write().await;
        state.pending_count = pending.len();

        debug!("Document marked for deletion: {} in {}", key, collection);
        Ok(())
    }

    /// Query local documents (simple implementation)
    pub async fn query_documents(
        &self,
        collection: &str,
    ) -> Result<Vec<(String, Value)>, Box<dyn std::error::Error + Send + Sync>> {
        let store = self.local_store.lock().await;
        let docs = store.list_documents(collection)?;

        let result = docs.into_iter().map(|(key, data, _)| (key, data)).collect();

        Ok(result)
    }

    /// Execute an SDBQL query against the local store.
    ///
    /// This allows full query language support for offline queries,
    /// including filtering, sorting, joining, and aggregations.
    ///
    /// # Arguments
    /// * `query` - SDBQL query string
    /// * `bind_vars` - Optional bind variables for parameterized queries
    ///
    /// # Example
    /// ```rust,ignore
    /// let results = sync_manager.query(
    ///     "FOR u IN users FILTER u.age > @min_age SORT u.name RETURN u",
    ///     Some(HashMap::from([("min_age".to_string(), json!(18))])),
    /// ).await?;
    /// ```
    pub async fn query(
        &self,
        query: &str,
        bind_vars: Option<std::collections::HashMap<String, Value>>,
    ) -> Result<Vec<Value>, Box<dyn std::error::Error + Send + Sync>> {
        use super::local_data_source::SqliteDataSource;
        use sdbql_core::LocalExecutor;

        let store = self.local_store.lock().await;
        let data_source = SqliteDataSource::new(&store);
        let executor = LocalExecutor::new(data_source);

        let results = executor.execute(query, bind_vars)?;
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::store::LocalStore;
    use serde_json::json;

    /// A manager over a store in its own temporary directory. The HTTP
    /// client points nowhere: nothing here reaches a server.
    fn manager(config: SyncConfig) -> (tempfile::TempDir, SyncManager) {
        let dir = tempfile::TempDir::new().unwrap();
        let store = LocalStore::open(dir.path().join("sync.db"), "dev-1".to_string()).unwrap();
        let client = HttpClient::new("http://127.0.0.1:1");
        (dir, SyncManager::new(store, client, config))
    }

    #[cfg(feature = "mobile")]
    #[tokio::test]
    async fn mobile_subscriptions_are_visible_without_a_background_task() {
        let (_dir, m) = manager(manual());
        m.set_local_subscription("articles", true).await.unwrap();
        assert!(m
            .local_subscriptions()
            .await
            .unwrap()
            .iter()
            .any(|s| s == "articles"));
        m.set_local_subscription("articles", false).await.unwrap();
        assert!(!m
            .local_subscriptions()
            .await
            .unwrap()
            .iter()
            .any(|s| s == "articles"));
    }

    fn manual() -> SyncConfig {
        SyncConfig {
            auto_sync: false,
            collections: vec!["seeded".to_string()],
            ..SyncConfig::default()
        }
    }

    /// Wait (at most 5 s) until `check` holds on the manager's store.
    async fn until_store(m: &SyncManager, check: impl Fn(&LocalStore) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if check(&*m.local_store.lock().await) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "condition not reached in 5 s"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn the_default_config_syncs_everything_every_30_seconds() {
        let c = SyncConfig::default();
        assert_eq!(c.sync_interval_secs, 30);
        assert_eq!(c.batch_size, 100);
        assert_eq!(c.max_retries, 5);
        assert!(c.auto_sync);
        assert!(c.collections.is_empty());
    }

    #[tokio::test]
    async fn saved_documents_are_read_back_and_queued_as_changes() {
        let (_dir, m) = manager(manual());
        assert_eq!(m.get_state().await, (None, 0));

        m.save_document("users", "u1", &json!({"name": "Ann", "age": 31}))
            .await
            .unwrap();
        // A document carrying its key is an update.
        m.save_document(
            "users",
            "u2",
            &json!({"_key": "u2", "name": "Bob", "age": 17}),
        )
        .await
        .unwrap();
        assert_eq!(m.get_state().await, (None, 2));

        assert_eq!(
            m.get_document("users", "u1").await.unwrap(),
            Some(json!({"name": "Ann", "age": 31}))
        );
        assert_eq!(m.get_document("users", "nobody").await.unwrap(), None);

        let docs = m.query_documents("users").await.unwrap();
        let keys: Vec<&str> = docs.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["u1", "u2"]);

        let store = m.local_store.lock().await;
        let ops: Vec<(String, String)> = store
            .get_pending_changes()
            .unwrap()
            .into_iter()
            .map(|c| (c.document_key, c.operation))
            .collect();
        assert_eq!(
            ops,
            [
                ("u1".to_string(), "INSERT".to_string()),
                ("u2".to_string(), "UPDATE".to_string())
            ]
        );
        // The version vector names this device.
        let (_, vector) = store.get_document("users", "u1").unwrap().unwrap();
        assert!(vector.starts_with("{\"dev-1\": "), "{vector}");
    }

    #[tokio::test]
    async fn a_deleted_document_is_gone_locally_and_queued_as_a_delete() {
        let (_dir, m) = manager(manual());
        m.save_document("users", "u1", &json!({"name": "Ann"}))
            .await
            .unwrap();
        m.delete_document("users", "u1").await.unwrap();
        assert_eq!(m.get_document("users", "u1").await.unwrap(), None);
        assert!(m.query_documents("users").await.unwrap().is_empty());
        assert_eq!(m.get_state().await.1, 2);
        let store = m.local_store.lock().await;
        let last = store.get_pending_changes().unwrap().pop().unwrap();
        assert_eq!(last.operation, "DELETE");
        assert!(last.data.is_none());
    }

    #[tokio::test]
    async fn sdbql_runs_against_the_local_documents() {
        let (_dir, m) = manager(manual());
        for (key, age) in [("a", 40), ("b", 12), ("c", 25)] {
            m.save_document("people", key, &json!({"name": key, "age": age}))
                .await
                .unwrap();
        }
        let rows = m
            .query(
                "FOR p IN people FILTER p.age >= @min SORT p.age RETURN p.name",
                Some(std::collections::HashMap::from([(
                    "min".to_string(),
                    json!(20),
                )])),
            )
            .await
            .unwrap();
        assert_eq!(rows, vec![json!("c"), json!("a")]);
        assert!(m.query("FOR p IN", None).await.is_err());
    }

    #[tokio::test]
    async fn commands_before_start_are_dropped_quietly() {
        let (_dir, m) = manager(manual());
        // No background task yet: each is a no-op, not a hang or a panic.
        assert!(m.sync_now().await.is_err());
        m.subscribe("users", None).await;
        m.unsubscribe("users").await;
        m.set_online(false).await;
        m.stop().await;
        assert!(m
            .local_store
            .lock()
            .await
            .get_subscriptions()
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn the_background_task_subscribes_syncs_and_stops() {
        let (_dir, m) = manager(manual());
        let tx = m.start().await;

        m.subscribe("users", Some("doc.age > 18")).await;
        m.subscribe("orders", None).await;
        until_store(&m, |s| s.get_subscriptions().unwrap().len() == 2).await;
        assert_eq!(
            m.local_store.lock().await.get_subscriptions().unwrap(),
            vec![
                ("orders".to_string(), None),
                ("users".to_string(), Some("doc.age > 18".to_string()))
            ]
        );
        assert_eq!(
            m.state.read().await.active_collections,
            ["seeded", "users", "orders"]
        );
        m.unsubscribe("orders").await;
        until_store(&m, |s| s.get_subscriptions().unwrap().len() == 1).await;
        assert_eq!(m.state.read().await.active_collections, ["seeded", "users"]);

        // No transport means no acknowledgement, even for manual sync.
        m.save_document("users", "u1", &json!({"n": 1}))
            .await
            .unwrap();
        m.save_document("users", "u2", &json!({"n": 2}))
            .await
            .unwrap();
        assert!(m.sync_now().await.is_err());
        assert_eq!(m.pending_changes().await.unwrap().len(), 2);
        assert_eq!(m.get_state().await, (None, 2));
        // The documents themselves stay.
        assert_eq!(m.query_documents("users").await.unwrap().len(), 2);

        m.set_online(false).await;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while *m.is_online.read().await {
            assert!(std::time::Instant::now() < deadline, "still online");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        m.set_online(true).await;
        m.stop().await;
        // Once stopped, the task has dropped its receiver.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !tx.is_closed() {
            assert!(std::time::Instant::now() < deadline, "task still running");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn the_periodic_sync_retains_unacknowledged_changes() {
        let config = SyncConfig {
            sync_interval_secs: 1,
            auto_sync: true,
            ..SyncConfig::default()
        };
        let (_dir, m) = manager(config);
        m.save_document("users", "u1", &json!({"n": 1}))
            .await
            .unwrap();
        assert_eq!(m.get_state().await.1, 1);
        m.start().await;
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(m.get_state().await, (None, 1));
        assert_eq!(m.pending_changes().await.unwrap().len(), 1);
        m.stop().await;
    }

    #[tokio::test]
    async fn the_periodic_sync_waits_while_offline() {
        let config = SyncConfig {
            sync_interval_secs: 1,
            auto_sync: true,
            ..SyncConfig::default()
        };
        let (_dir, m) = manager(config);
        *m.is_online.write().await = false;

        m.save_document("users", "u1", &json!({"n": 1}))
            .await
            .unwrap();
        m.start().await;
        // Two ticks pass (the immediate one and one a second later) and the
        // change is still queued.
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert_eq!(
            m.local_store
                .lock()
                .await
                .get_pending_changes()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(m.get_state().await, (None, 1));
        m.stop().await;
    }
}
