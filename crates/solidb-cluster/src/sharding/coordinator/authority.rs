//! Who decides where shards live (cards #1092, #1093, #1094).
//!
//! Every node kept its own shard table and changed it on its own: a node
//! that saw a primary fail promoted a replica in its cache only, a
//! rebalance recomputed the table on the node it was called on, and
//! healing changed tables in memory. The nodes disagreed on where a shard
//! lived, and wrote and read accordingly (`faults shards`).
//!
//! Now one node decides placement: the elected writer
//! (`cluster::election`), or a node on its own. Every table carries a
//! version; the authority bumps it at each change and sends the table to
//! every node (`POST /_api/cluster/shard-tables`), again at every tick so
//! that a node back from a restart catches up; a node takes a table only if
//! it is newer than its own.
//!
//! A node that gains a shard is first added as **syncing**: it receives
//! every write from then on, is never read from nor promoted, and is filled
//! from the primary (`POST /_api/cluster/shard-copy`). Only then does the
//! table make it a replica or primary, and drop the nodes the shard leaves,
//! whose copies the cleanup removes once that table is theirs.

use super::*;
use crate::cluster::election::Writer;

/// How long a node may take to answer a table.
const TABLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

impl ShardCoordinator {
    /// Whether this node decides placement: the elected writer, or a node
    /// on its own.
    pub fn is_placement_authority(&self) -> bool {
        match &self.cluster_manager {
            None => true,
            Some(m) => match m.writer() {
                Writer::Alone => true,
                Writer::Node(n) => n == m.local_node_id(),
                Writer::Unknown => false,
            },
        }
    }

    /// The placement authority's API address, when it is another node.
    pub fn placement_authority_address(&self) -> Option<String> {
        let m = self.cluster_manager.as_ref()?;
        match m.writer() {
            Writer::Node(n) if n != m.local_node_id() => m.get_node_api_address(&n),
            _ => None,
        }
    }

    /// Take `table` if it is newer than the one here; create this node's
    /// copies of the shards it now holds. Whether it was taken.
    pub fn adopt_table(&self, table: ShardTable) -> bool {
        let current = self
            .get_shard_table(&table.database, &table.collection)
            .map(|t| t.version);
        if current.is_some_and(|v| v >= table.version) {
            return false;
        }
        tracing::info!(
            "PLACEMENT: {}.{} version {} (had {:?})",
            table.database,
            table.collection,
            table.version,
            current
        );
        // A shard this node is made to receive anew starts empty: whatever
        // copy it has is older than the primary's (it was dropped from the
        // placement, or it never held it), and the fill only adds the
        // documents it lacks. The writes truncated here, if any, are on the
        // primary, and the fill starts once every node has this table.
        let me = self.my_node_id();
        let before = self.get_shard_table(&table.database, &table.collection);
        if let Ok(db) = self.storage.get_database(&table.database) {
            for (shard, nodes) in &table.syncing {
                let held = before.as_ref().is_some_and(|b| {
                    b.holders(*shard).contains(&me)
                        && !b.syncing.get(shard).is_some_and(|s| s.contains(&me))
                });
                if nodes.contains(&me) && !held {
                    let physical = format!("{}_s{}", table.collection, shard);
                    if let Ok(coll) = db.get_collection(&physical) {
                        let _ = coll.truncate();
                    }
                }
            }
        }
        if let Some(b) = before.as_ref() {
            // Only a published table's shard count is a real change: one
            // worked out here alone (version 0) is a guess.
            if b.version > 0 && b.num_shards != table.num_shards {
                self.reset_local_shards(
                    &table.database,
                    &table.collection,
                    b.num_shards.max(table.num_shards),
                );
            }
        }
        // The sync protocol does not carry a collection's zones: they come
        // with its table (card #1130).
        if let Some(zones) = table.zones.as_ref() {
            if let Ok(coll) = self
                .storage
                .get_database(&table.database)
                .and_then(|db| db.get_collection(&table.collection))
            {
                if let Some(mut config) = coll.get_shard_config() {
                    if config.zones.as_ref() != Some(zones) {
                        config.zones = Some(zones.clone());
                        let _ = coll.set_shard_config(&config);
                    }
                }
            }
        }
        self.ensure_local_shards(&table);
        self.update_shard_table_cache(table);
        true
    }

    /// Drop this node's copies of the shards `0..up_to` of `collection`: the
    /// shard count changed, every document is placed again (card #1095).
    fn reset_local_shards(&self, database: &str, collection: &str, up_to: u16) {
        let Ok(db) = self.storage.get_database(database) else {
            return;
        };
        for shard in 0..up_to {
            let physical = format!("{}_s{}", collection, shard);
            if db.get_collection(&physical).is_ok() {
                let _ = db.delete_collection(&physical);
            }
        }
    }

    /// Every document of `physical` on `node`, all batches.
    async fn shard_rows(
        &self,
        database: &str,
        physical: &str,
        node: &str,
    ) -> Result<Vec<serde_json::Value>, String> {
        if node == self.my_node_id() {
            let db = self
                .storage
                .get_database(database)
                .map_err(|e| e.to_string())?;
            return Ok(db
                .get_collection(physical)
                .map(|c| c.scan_values(None))
                .unwrap_or_default());
        }
        let address = self
            .cluster_manager
            .as_ref()
            .and_then(|m| m.get_node_api_address(node))
            .ok_or_else(|| format!("{node} has no known address"))?;
        let secret = self.cluster_secret();
        let client = get_http_client();
        let mut body: serde_json::Value = client
            .post(crate::cluster::http::peer_url(
                &address,
                &format!("/_api/database/{}/cursor", database),
            ))
            .header("X-Scatter-Gather", "true")
            .header("X-Cluster-Secret", &secret)
            .timeout(crate::cluster::http::request_timeout())
            .json(&serde_json::json!({
                "query": format!("FOR d IN `{}` RETURN d", physical),
                "batchSize": 5_000,
            }))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        loop {
            rows.extend(
                body.get("result")
                    .and_then(|r| r.as_array())
                    .cloned()
                    .ok_or_else(|| format!("no rows: {body}"))?,
            );
            let more = body.get("has_more").and_then(|v| v.as_bool()) == Some(true);
            let Some(id) = body.get("id").and_then(|v| v.as_str()).filter(|_| more) else {
                return Ok(rows);
            };
            body = client
                .put(crate::cluster::http::peer_url(
                    &address,
                    &format!("/_api/cursor/{id}"),
                ))
                .header("X-Scatter-Gather", "true")
                .header("X-Cluster-Secret", &secret)
                .timeout(crate::cluster::http::request_timeout())
                .send()
                .await
                .map_err(|e| e.to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;
        }
    }

    /// Store `docs` in `node`'s copy of `physical`, as a primary's writes.
    async fn put_rows(
        &self,
        database: &str,
        physical: &str,
        node: &str,
        version: u64,
        docs: &[(String, serde_json::Value)],
    ) -> Result<(), String> {
        if docs.is_empty() {
            return Ok(());
        }
        if node == self.my_node_id() {
            let db = self
                .storage
                .get_database(database)
                .map_err(|e| e.to_string())?;
            if db.get_collection(physical).is_err() {
                db.create_collection(physical.to_string(), None)
                    .map_err(|e| e.to_string())?;
            }
            let coll = db.get_collection(physical).map_err(|e| e.to_string())?;
            let docs = docs.to_vec();
            return tokio::task::spawn_blocking(move || {
                crate::storage::foreign_keys::unchecked(|| coll.upsert_replicated(docs))
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| e.to_string())?;
        }
        let address = self
            .cluster_manager
            .as_ref()
            .and_then(|m| m.get_node_api_address(node))
            .ok_or_else(|| format!("{node} has no known address"))?;
        for chunk in docs.chunks(1_000) {
            let body: Vec<serde_json::Value> = chunk
                .iter()
                .map(|(k, d)| serde_json::json!({"key": k, "doc": d}))
                .collect();
            let r = get_http_client()
                .post(crate::cluster::http::peer_url(
                    &address,
                    &format!(
                        "/_api/database/{}/document/{}/_replicate",
                        database, physical
                    ),
                ))
                .header("X-Shard-Direct", "true")
                .header("X-Cluster-Secret", self.cluster_secret())
                .header("X-Shard-Table-Version", version.to_string())
                .timeout(crate::cluster::http::request_timeout())
                .json(&body)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !r.status().is_success() {
                return Err(format!("{node}: HTTP {}", r.status()));
            }
        }
        Ok(())
    }

    /// Give `table`'s collection `new_shards` shards (card #1095): writes
    /// refused (`frozen`) on every node, every document read from its
    /// shard's primary, the new placement published (each node then drops
    /// its copies), every document stored on its new shard's holders, and
    /// writes allowed again. Moving documents between shards while they
    /// were written put keys in shards they do not route to and lost others.
    async fn reshard_as_authority(&self, table: ShardTable, new_shards: u16) -> Result<(), String> {
        if let Ok(db) = self.storage.get_database(&table.database) {
            if let Ok(coll) = db.get_collection(&table.collection) {
                if coll.get_type() == "blob" {
                    return Err(format!(
                        "resharding blob collection {}.{} is not supported yet (chunk copy missing)",
                        table.database, table.collection
                    ));
                }
            }
        }
        tracing::warn!(
            "PLACEMENT: {}.{} goes from {} to {} shards; writes refused meanwhile",
            table.database,
            table.collection,
            table.num_shards,
            new_shards
        );
        let mut frozen = table.clone();
        frozen.frozen = true;
        let frozen = self.publish_table(frozen).await;
        let config = self
            .get_shard_config(&table.database, &table.collection)
            .ok_or("no shard configuration")?;
        // Every document, from each shard's primary (all copies are equal).
        let mut docs: HashMap<String, serde_json::Value> = HashMap::new();
        for shard in 0..frozen.num_shards {
            let Some(a) = frozen.assignments.get(&shard) else {
                continue;
            };
            let physical = format!("{}_s{}", frozen.collection, shard);
            let mut got = None;
            for node in std::iter::once(&a.primary_node).chain(a.replica_nodes.iter()) {
                match self.shard_rows(&frozen.database, &physical, node).await {
                    Ok(rows) => {
                        got = Some(rows);
                        break;
                    }
                    Err(e) => tracing::warn!("PLACEMENT: reading {physical} from {node}: {e}"),
                }
            }
            let rows = got.ok_or_else(|| format!("no copy of {physical} could be read"))?;
            for d in rows {
                if let Some(k) = d.get("_key").and_then(|k| k.as_str()) {
                    docs.insert(k.to_string(), d);
                }
            }
        }
        // The new placement, still frozen: every node drops its copies.
        let nodes = self.placeable_nodes();
        let rf = config.replication_factor.min(nodes.len() as u16).max(1);
        let mut next = frozen.clone();
        next.num_shards = new_shards;
        next.assignments = crate::sharding::distribution::compute_zoned(
            &nodes,
            &self.node_zones(),
            new_shards,
            rf,
            config.zones.as_ref(),
            None,
        )?;
        next.zones = config.zones.clone();
        next.syncing.clear();
        let old_shards = frozen.num_shards;
        self.reset_local_shards(&next.database, &next.collection, old_shards.max(new_shards));
        let next = self.publish_table(next).await;
        // Every document on its new shard's holders.
        let mut by_shard: HashMap<u16, Vec<(String, serde_json::Value)>> = HashMap::new();
        for (key, doc) in docs {
            let routed = if config.shard_key == "_key" {
                key.clone()
            } else {
                doc.get(&config.shard_key)
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| key.clone())
            };
            let shard = crate::sharding::router::ShardRouter::route_zoned(
                &routed,
                new_shards,
                config.zones.as_ref(),
            );
            by_shard.entry(shard).or_default().push((key, doc));
        }
        for (shard, rows) in &by_shard {
            let physical = format!("{}_s{}", next.collection, shard);
            for node in next.holders(*shard) {
                self.put_rows(&next.database, &physical, &node, next.version, rows)
                    .await
                    .map_err(|e| format!("storing {physical} on {node}: {e}"))?;
            }
        }
        let mut open = next;
        open.frozen = false;
        self.publish_table(open).await;
        tracing::info!(
            "PLACEMENT: {}.{} now has {} shards",
            table.database,
            table.collection,
            new_shards
        );
        Ok(())
    }

    /// Create this node's copy of every shard `table` gives it.
    fn ensure_local_shards(&self, table: &ShardTable) {
        let me = self.my_node_id();
        let Ok(db) = self.storage.get_database(&table.database) else {
            return;
        };
        let coll_type = db
            .get_collection(&table.collection)
            .ok()
            .map(|c| c.get_type());
        for shard in 0..table.num_shards {
            if !table.holders(shard).contains(&me) {
                continue;
            }
            let physical = format!("{}_s{}", table.collection, shard);
            if db.get_collection(&physical).is_err() {
                let _ = db.create_collection(physical, coll_type.clone());
            }
        }
    }

    /// Every sharded collection's table here.
    pub fn all_tables(&self) -> Vec<ShardTable> {
        let mut tables = Vec::new();
        for db_name in self.storage.list_databases() {
            let Ok(db) = self.storage.get_database(&db_name) else {
                continue;
            };
            for coll_name in db.list_collections() {
                if coll_name.starts_with('_') {
                    continue;
                }
                let Ok(coll) = db.get_collection(&coll_name) else {
                    continue;
                };
                if coll.get_shard_config().is_some_and(|c| c.num_shards > 0) {
                    if let Some(t) = self.get_shard_table(&db_name, &coll_name) {
                        tables.push(t);
                    }
                }
            }
        }
        tables
    }

    /// A new placement: a version above the current one, kept here, sent
    /// to every node; waits for the ones that answer.
    pub async fn publish_table(&self, mut table: ShardTable) -> ShardTable {
        let current = self
            .get_shard_table(&table.database, &table.collection)
            .map(|t| t.version)
            .unwrap_or(0);
        table.version = current.max(table.version) + 1;
        self.ensure_local_shards(&table);
        self.update_shard_table_cache(table.clone());
        let acks = self.broadcast_tables(std::slice::from_ref(&table)).await;
        tracing::info!(
            "PLACEMENT: published {}.{} version {} ({} node(s) took it)",
            table.database,
            table.collection,
            table.version,
            acks
        );
        table
    }

    /// Send `tables` to every other node it knows; how many answered.
    pub async fn broadcast_tables(&self, tables: &[ShardTable]) -> usize {
        let Some(m) = &self.cluster_manager else {
            return 0;
        };
        let secret = self.cluster_secret();
        let client = get_http_client();
        let sends = m
            .known_nodes()
            .into_iter()
            .filter(|(_, a)| !a.is_empty())
            .map(|(_, address)| {
                let client = client.clone();
                let secret = secret.clone();
                async move {
                    client
                        .post(crate::cluster::http::peer_url(
                            &address,
                            "/_api/cluster/shard-tables",
                        ))
                        .header("X-Shard-Direct", "true")
                        .header("X-Cluster-Secret", secret)
                        .timeout(TABLE_TIMEOUT)
                        .json(tables)
                        .send()
                        .await
                        .is_ok_and(|r| r.status().is_success())
                }
            });
        futures::future::join_all(sends)
            .await
            .into_iter()
            .filter(|ok| *ok)
            .count()
    }

    /// Take from every other node the tables newer than this node's.
    pub async fn pull_tables(&self) {
        let Some(m) = &self.cluster_manager else {
            return;
        };
        let secret = self.cluster_secret();
        let client = get_http_client();
        let asks = m
            .known_nodes()
            .into_iter()
            .filter(|(_, a)| !a.is_empty())
            .map(|(_, address)| {
                let client = client.clone();
                let secret = secret.clone();
                async move {
                    client
                        .get(crate::cluster::http::peer_url(
                            &address,
                            "/_api/cluster/shard-tables",
                        ))
                        .header("X-Shard-Direct", "true")
                        .header("X-Cluster-Secret", secret)
                        .timeout(TABLE_TIMEOUT)
                        .send()
                        .await
                        .ok()?
                        .json::<Vec<ShardTable>>()
                        .await
                        .ok()
                }
            });
        for tables in futures::future::join_all(asks).await.into_iter().flatten() {
            for t in tables {
                self.adopt_table(t);
            }
        }
    }

    /// Fill this node's copy of `shard` from `source`'s: every document,
    /// kept where it is newer than this copy's (`upsert_replicated`), and
    /// the documents this copy held that the source no longer has deleted
    /// (card #1240). What arrived meanwhile through replication is newer
    /// and stays. How many documents were written.
    pub async fn copy_shard_in(
        &self,
        database: &str,
        collection: &str,
        shard: u16,
        source: &str,
    ) -> Result<usize, crate::error::DbError> {
        let address = self
            .cluster_manager
            .as_ref()
            .and_then(|m| m.get_node_api_address(source))
            .ok_or_else(|| {
                crate::error::DbError::Unavailable(format!("{source} has no known address"))
            })?;
        let physical = format!("{}_s{}", collection, shard);
        let db = self.storage.get_database(database)?;
        let logical_type = db.get_collection(collection).ok().map(|c| c.get_type());
        if db.get_collection(&physical).is_err() {
            db.create_collection(physical.clone(), logical_type)?;
        }
        let local = db.get_collection(&physical)?;
        // What this copy held before: a document the source no longer has
        // was deleted there while this copy missed it (card #1240).
        let held: HashMap<String, String> = {
            let coll = local.clone();
            tokio::task::spawn_blocking(move || {
                let mut held = HashMap::new();
                let fields = ["_key".to_string(), "_rev".to_string()];
                coll.for_each_value(Some(&fields), |d| {
                    if let Some(key) = d.get("_key").and_then(|k| k.as_str()) {
                        let rev = d.get("_rev").and_then(|r| r.as_str()).unwrap_or("");
                        held.insert(key.to_string(), rev.to_string());
                    }
                    Ok(())
                })
                .map(|_| held)
            })
            .await
            .map_err(|e| crate::error::DbError::InternalError(e.to_string()))??
        };
        let is_blob = local.get_type() == "blob";
        if is_blob {
            // Blob shards must copy binary chunks as well as metadata; a
            // cursor query only returns metadata documents.
            let url = crate::cluster::http::peer_url(
                &address,
                &format!("/_api/database/{}/collection/{}/export", database, physical),
            );
            let resp = get_http_client()
                .get(&url)
                .header("X-Cluster-Secret", self.cluster_secret())
                .header("X-Shard-Direct", "true")
                .timeout(crate::cluster::http::stream_timeout())
                .send()
                .await
                .map_err(|e| {
                    crate::error::DbError::Unavailable(format!(
                        "blob export of {physical} from {source}: {e}"
                    ))
                })?;
            if !resp.status().is_success() {
                return Err(crate::error::DbError::Unavailable(format!(
                    "blob export of {physical} from {source}: HTTP {}",
                    resp.status()
                )));
            }
            let copied =
                crate::sharding::export_stream::import_export_response(resp, &local).await?;
            crate::storage::query_cache::get_query_cache().invalidate_collection(&physical);
            return Ok(copied);
        }
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let secret = self.cluster_secret();
        let client = get_http_client();
        let cursor = crate::cluster::http::peer_url(
            &address,
            &format!("/_api/database/{}/cursor", database),
        );
        let fail = |e: String| {
            crate::error::DbError::Unavailable(format!("copy of {physical} from {source}: {e}"))
        };
        let mut body: serde_json::Value = client
            .post(&cursor)
            .header("X-Scatter-Gather", "true")
            .header("X-Cluster-Secret", &secret)
            .timeout(crate::cluster::http::request_timeout())
            .json(&serde_json::json!({
                "query": format!("FOR d IN `{}` RETURN d", physical),
                "batchSize": 5_000,
            }))
            .send()
            .await
            .map_err(|e| fail(e.to_string()))?
            .json()
            .await
            .map_err(|e| fail(e.to_string()))?;
        let mut copied = 0usize;
        loop {
            let page = body
                .get("result")
                .and_then(|r| r.as_array())
                .cloned()
                .ok_or_else(|| fail(format!("no rows: {body}")))?;
            let coll = local.clone();
            let rows: Vec<(String, serde_json::Value)> = page
                .into_iter()
                .filter_map(|d| Some((d.get("_key")?.as_str()?.to_string(), d)))
                .collect();
            seen.extend(rows.iter().map(|(k, _)| k.clone()));
            // Every document, not only those missing: one updated while this
            // copy missed it replaces the older one here (`upsert_replicated`
            // keeps the newer of the two, card #1240).
            copied += tokio::task::spawn_blocking(move || {
                crate::storage::foreign_keys::unchecked(|| coll.upsert_replicated(rows))
            })
            .await
            .map_err(|e| fail(e.to_string()))??;
            let more = body.get("has_more").and_then(|v| v.as_bool()) == Some(true);
            let Some(id) = body.get("id").and_then(|v| v.as_str()).filter(|_| more) else {
                break;
            };
            body = client
                .put(crate::cluster::http::peer_url(
                    &address,
                    &format!("/_api/cursor/{id}"),
                ))
                .header("X-Scatter-Gather", "true")
                .header("X-Cluster-Secret", &secret)
                .timeout(crate::cluster::http::request_timeout())
                .send()
                .await
                .map_err(|e| fail(e.to_string()))?
                .json()
                .await
                .map_err(|e| fail(e.to_string()))?;
        }
        // Held here, not at the source: deleted there. Not one written here
        // since the copy began (its revision changed): a write passed on
        // during the copy, after the source was read.
        // Never wipe a populated replica from a completely empty source
        // (e.g. a primary that lost its disk and restarted empty before
        // catching up), and never delete blob docs here since this cursor
        // copy does not carry binary chunks.
        let is_blob = local.get_type() == "blob";
        let skip_prune = (seen.is_empty() && !held.is_empty())
            || is_blob
            || self
                .cluster_manager
                .as_ref()
                .is_some_and(|m| m.started_empty());
        let gone: Vec<(String, String)> = if skip_prune {
            if seen.is_empty() && !held.is_empty() {
                tracing::warn!(
                    "SHARD: {database}.{collection} s{shard}: refusing to delete {} local document(s) because source {source} is empty",
                    held.len()
                );
            }
            Vec::new()
        } else {
            held.into_iter()
                .filter(|(k, _)| !seen.contains(k))
                .collect()
        };
        if !gone.is_empty() {
            let coll = local.clone();
            tokio::task::spawn_blocking(move || {
                crate::storage::foreign_keys::unchecked(|| -> Result<(), crate::error::DbError> {
                    for (key, rev) in gone {
                        let now = coll.get(&key).ok().map(|d| d.rev.clone());
                        if now.as_deref() == Some(rev.as_str()) {
                            match coll.delete(&key) {
                                Ok(()) | Err(crate::error::DbError::DocumentNotFound(_)) => {}
                                Err(e) => return Err(e),
                            }
                        }
                    }
                    Ok(())
                })
            })
            .await
            .map_err(|e| fail(e.to_string()))??;
        }
        crate::storage::query_cache::get_query_cache().invalidate_collection(&physical);
        Ok(copied)
    }

    /// On a primary: refill the copies its writes did not reach, once they
    /// answer (card #1240). Without it a replica that restarted within the
    /// placement's 10 s stayed a holder and kept, for good, the documents
    /// and versions it had before, while answering reads and ready to be
    /// promoted. Each tick, on every node.
    pub async fn catch_up_missed(&self) {
        self.refill_own_replicas().await;
        if self
            .cluster_manager
            .as_ref()
            .is_some_and(|m| m.started_empty())
        {
            return;
        }
        let pending: Vec<(String, String, u16, String)> = self
            .missed
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        let local = self.my_node_id();
        for entry in pending {
            let (database, collection, shard, node) = &entry;
            let table = self.get_shard_table(database, collection);
            let still = table.as_ref().is_some_and(|t| {
                t.assignments
                    .get(shard)
                    .is_some_and(|a| a.primary_node == local)
                    && t.holders(*shard).contains(node)
            });
            let done = match table.filter(|_| still) {
                // No longer this node's to refill: the placement moved the
                // shard, and the new holders were filled as such.
                None => true,
                Some(table) => match self.copy_to(&table, *shard, node, &local).await {
                    Ok(()) => {
                        tracing::info!(
                            "SHARD: {database}.{collection} s{shard}: {node} refilled with the writes it missed"
                        );
                        true
                    }
                    Err(e) => {
                        tracing::debug!(
                            "SHARD: {database}.{collection} s{shard}: {node} not refilled yet: {e}"
                        );
                        false
                    }
                },
            };
            if done {
                self.missed
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&entry);
            }
        }
    }

    /// Once per start, each replica copy this node holds is refilled from
    /// its primary, and each replica of a shard it is primary of from it,
    /// as soon as the shard's table is known here (card #1240). The
    /// primary may not know what this copy missed while the node was down:
    /// it restarted meanwhile, or it runs a release that answered a write
    /// its replicas did not all take (3.3.0, `faults shards`
    /// shard-rolling-upgrade). The refill only takes newer versions and
    /// drops what the primary deleted, so a copy already up to date is
    /// read and left as it is.
    async fn refill_own_replicas(&self) {
        let local = self.my_node_id();
        for table in self.all_tables() {
            for (shard, a) in &table.assignments {
                let id = (table.database.clone(), table.collection.clone(), *shard);
                if self
                    .refilled
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&id)
                {
                    continue;
                }
                if a.primary_node == local {
                    let started_empty = self
                        .cluster_manager
                        .as_ref()
                        .is_some_and(|m| m.started_empty());
                    if started_empty {
                        // This node started from an empty data directory and
                        // remained primary (fast restart under the placement
                        // eviction timeout): NEVER tell replicas to refill
                        // from us. Refill ourselves from a surviving replica.
                        let mut refilled_from = None;
                        for replica in a.replica_nodes.iter().filter(|r| *r != &local) {
                            match self
                                .copy_shard_in(&table.database, &table.collection, *shard, replica)
                                .await
                            {
                                Ok(n) => {
                                    tracing::info!(
                                        "SHARD: {}.{} s{}: empty restarted primary refilled from replica {replica} ({n} document(s) applied)",
                                        table.database,
                                        table.collection,
                                        shard
                                    );
                                    refilled_from = Some(replica.clone());
                                    break;
                                }
                                Err(e) => tracing::debug!(
                                    "SHARD: {}.{} s{}: empty primary not refilled from replica {replica} yet: {e}",
                                    table.database,
                                    table.collection,
                                    shard
                                ),
                            }
                        }
                        if refilled_from.is_some() || !a.replica_nodes.iter().any(|r| *r != local) {
                            if refilled_from.is_some() {
                                // Also queue our replicas to catch up any
                                // writes that landed on us while starting.
                                let mut missed =
                                    self.missed.write().unwrap_or_else(|e| e.into_inner());
                                for r in &a.replica_nodes {
                                    missed.insert((id.0.clone(), id.1.clone(), *shard, r.clone()));
                                }
                            }
                            self.refilled
                                .write()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(id);
                        }
                        continue;
                    }
                    // A primary that starts does not know what its replicas
                    // missed before (its list was in memory, or its release
                    // kept none): each is refilled from here once.
                    let mut missed = self.missed.write().unwrap_or_else(|e| e.into_inner());
                    for r in &a.replica_nodes {
                        missed.insert((id.0.clone(), id.1.clone(), *shard, r.clone()));
                    }
                    drop(missed);
                    self.refilled
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(id);
                    continue;
                }
                if !a.replica_nodes.contains(&local) {
                    continue;
                }
                match self
                    .copy_shard_in(&table.database, &table.collection, *shard, &a.primary_node)
                    .await
                {
                    Ok(n) => {
                        tracing::info!(
                            "SHARD: {}.{} s{}: copy refilled from {} after the start ({n} document(s) applied)",
                            table.database,
                            table.collection,
                            shard,
                            a.primary_node
                        );
                        self.refilled
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(id);
                    }
                    Err(e) => tracing::debug!(
                        "SHARD: {}.{} s{}: not refilled from {} yet: {e}",
                        table.database,
                        table.collection,
                        shard,
                        a.primary_node
                    ),
                }
            }
        }
        let tables = self.all_tables();
        let joining = self
            .cluster_manager
            .as_ref()
            .is_some_and(|m| m.is_joining());
        let all_sharded_have_tables = self.storage.list_databases().into_iter().all(|db_name| {
            let Ok(db) = self.storage.get_database(&db_name) else {
                return true;
            };
            db.list_collections().into_iter().all(|coll_name| {
                if coll_name.starts_with('_') {
                    return true;
                }
                let Ok(coll) = db.get_collection(&coll_name) else {
                    return true;
                };
                if coll.get_shard_config().is_some_and(|c| c.num_shards > 0) {
                    self.get_shard_table(&db_name, &coll_name)
                        .is_some_and(|t| t.version > 0)
                } else {
                    true
                }
            })
        });
        let all_done = !joining
            && all_sharded_have_tables
            && tables.iter().all(|t| {
                let refilled = self.refilled.read().unwrap_or_else(|e| e.into_inner());
                (0..t.num_shards)
                    .filter(|s| t.holders(*s).contains(&local))
                    .all(|s| refilled.contains(&(t.database.clone(), t.collection.clone(), s)))
            });
        if all_done {
            if let Some(m) = &self.cluster_manager {
                if m.started_empty() {
                    m.clear_started_empty();
                    tracing::info!("SHARD: initial recovery complete; clearing started_empty");
                }
            }
        }
    }

    /// Have `target` fill its copy of `shard` from `source`.
    async fn copy_to(
        &self,
        table: &ShardTable,
        shard: u16,
        target: &str,
        source: &str,
    ) -> Result<(), String> {
        if target == self.my_node_id() {
            return self
                .copy_shard_in(&table.database, &table.collection, shard, source)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string());
        }
        let address = self
            .cluster_manager
            .as_ref()
            .and_then(|m| m.get_node_api_address(target))
            .ok_or_else(|| format!("{target} has no known address"))?;
        let r = get_http_client()
            .post(crate::cluster::http::peer_url(
                &address,
                "/_api/cluster/shard-copy",
            ))
            .header("X-Shard-Direct", "true")
            .header("X-Cluster-Secret", self.cluster_secret())
            .timeout(crate::cluster::http::stream_timeout())
            .json(&serde_json::json!({
                "database": table.database,
                "collection": table.collection,
                "shard": shard,
                "source": source,
            }))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if r.status().is_success() {
            Ok(())
        } else {
            Err(format!(
                "HTTP {}: {}",
                r.status(),
                r.text().await.unwrap_or_default()
            ))
        }
    }

    /// Move `table` to the placement `target`: the nodes it adds are made
    /// syncing (published), filled from the current primary, then the
    /// target is published with them as replicas or primary. A copy that
    /// fails leaves the table as it was before the move.
    async fn move_to(&self, table: ShardTable, target: HashMap<u16, ShardAssignment>) -> bool {
        let mut adding: HashMap<u16, Vec<String>> = HashMap::new();
        for (shard, wanted) in &target {
            let mut now: Vec<String> = table.holders(*shard);
            now.sort();
            let mut new_holders: Vec<String> = std::iter::once(wanted.primary_node.clone())
                .chain(wanted.replica_nodes.iter().cloned())
                .filter(|n| !now.contains(n))
                .collect();
            new_holders.dedup();
            if !new_holders.is_empty() {
                adding.insert(*shard, new_holders);
            }
        }
        let mut current = table;
        if !adding.is_empty() {
            let mut phase = current.clone();
            for (shard, nodes) in &adding {
                let entry = phase.syncing.entry(*shard).or_default();
                for n in nodes {
                    if !entry.contains(n) {
                        entry.push(n.clone());
                    }
                }
            }
            current = self.publish_table(phase).await;
            for (shard, nodes) in &adding {
                let Some(source) = current
                    .assignments
                    .get(shard)
                    .map(|a| a.primary_node.clone())
                else {
                    continue;
                };
                for node in nodes {
                    if let Err(e) = self.copy_to(&current, *shard, node, &source).await {
                        tracing::error!(
                            "PLACEMENT: copy of {}.{} s{} to {} failed: {}; the move waits",
                            current.database,
                            current.collection,
                            shard,
                            node,
                            e
                        );
                        let mut back = current.clone();
                        for (s, ns) in &adding {
                            if let Some(list) = back.syncing.get_mut(s) {
                                list.retain(|n| !ns.contains(n));
                            }
                        }
                        back.syncing.retain(|_, v| !v.is_empty());
                        self.publish_table(back).await;
                        return false;
                    }
                }
            }
        }
        let mut done = current.clone();
        done.assignments = target;
        done.syncing.clear();
        if done.assignments != current.assignments || !current.syncing.is_empty() {
            self.publish_table(done).await;
        }
        true
    }

    /// The nodes placement may use: heard from in the last 10 s and not
    /// leaving or dead, this one included; not removed. Not
    /// `get_healthy_nodes`: a node marks itself `Syncing` for every pull,
    /// and placement would flap with it.
    fn placeable_nodes(&self) -> Vec<String> {
        let mut nodes: Vec<String> = match &self.cluster_manager {
            Some(m) => {
                let now = chrono::Utc::now().timestamp_millis() as u64;
                let me = m.local_node_id();
                let mut ids: Vec<String> = m
                    .state()
                    .get_all_members()
                    .into_iter()
                    .filter(|mm| {
                        mm.node.id == me
                            || (!matches!(
                                mm.status,
                                crate::cluster::state::NodeStatus::Dead
                                    | crate::cluster::state::NodeStatus::Leaving
                            ) && now.saturating_sub(mm.last_heartbeat) <= 10_000)
                    })
                    .map(|mm| mm.node.id)
                    .collect();
                ids.push(me);
                ids
            }
            None => vec!["local".to_string()],
        };
        let removed = self.removed_nodes.read().unwrap().clone();
        nodes.retain(|n| !removed.contains(n));
        nodes.sort();
        nodes.dedup();
        nodes
    }

    /// Spread every sharded collection over the placeable nodes, moving
    /// data before switching (authority only).
    pub(super) async fn rebalance_as_authority(&self) -> Result<(), crate::error::DbError> {
        let nodes = self.placeable_nodes();
        if nodes.is_empty() {
            return Ok(());
        }
        for table in self.all_tables() {
            if let Some(config) = self.get_shard_config(&table.database, &table.collection) {
                if config.num_shards > 0 && config.num_shards != table.num_shards {
                    self.reshard_as_authority(table.clone(), config.num_shards)
                        .await
                        .map_err(crate::error::DbError::InternalError)?;
                    continue;
                }
            }
            let target = crate::sharding::distribution::compute_zoned(
                &nodes,
                &self.node_zones(),
                table.num_shards,
                table.replication_factor,
                table.zones.as_ref(),
                Some(&table.assignments),
            )
            .map_err(crate::error::DbError::InternalError)?;
            if target != table.assignments {
                self.move_to(table, target).await;
            }
        }
        Ok(())
    }

    /// Take `node` (an id or an address) out of placement for good, its
    /// shards moved to the others first (card #1094).
    pub async fn decommission(&self, node: &str) -> Result<String, crate::error::DbError> {
        let id = self
            .cluster_manager
            .as_ref()
            .and_then(|m| {
                m.known_nodes()
                    .into_iter()
                    .find(|(id, address)| id == node || address == node)
                    .map(|(id, _)| id)
                    .or_else(|| {
                        m.state()
                            .get_all_members()
                            .into_iter()
                            .find(|mm| mm.node.address == node || mm.node.api_address == node)
                            .map(|mm| mm.node.id)
                    })
            })
            .unwrap_or_else(|| node.to_string());
        self.removed_nodes.write().unwrap().insert(id.clone());
        self.rebalance_as_authority().await?;
        Ok(id)
    }

    /// One round of placement upkeep, on the authority: drop unhealthy
    /// holders (promoting a replica in place of a primary), add a replica
    /// where a shard has fewer copies than wanted (filled before it counts),
    /// and send every table again.
    pub async fn placement_tick(&self) {
        if !self.is_placement_authority() {
            return;
        }
        if self.is_rebalancing.swap(true, Ordering::SeqCst) {
            return;
        }
        // A newer table may be on another node: this one was down or
        // replaced while another decided. Take it before deciding.
        self.pull_tables().await;
        // A shard count changed in the collection's configuration.
        for table in self.all_tables() {
            if let Some(config) = self.get_shard_config(&table.database, &table.collection) {
                if config.num_shards > 0 && config.num_shards != table.num_shards {
                    if let Err(e) = self
                        .reshard_as_authority(table.clone(), config.num_shards)
                        .await
                    {
                        tracing::error!(
                            "PLACEMENT: resharding {}.{} failed: {e}; writes stay refused until \
                             the next attempt",
                            table.database,
                            table.collection
                        );
                    }
                }
            }
        }
        let nodes = self.placeable_nodes();
        for table in self.all_tables() {
            let mut target = table.assignments.clone();
            let mut changed = false;
            for a in target.values_mut() {
                let before = a.replica_nodes.len();
                a.replica_nodes.retain(|n| nodes.contains(n));
                changed |= a.replica_nodes.len() != before;
                if !nodes.contains(&a.primary_node) && !a.replica_nodes.is_empty() {
                    // Every replica holds every acknowledged write (a
                    // write is answered once all of them have it), so any
                    // one can take over.
                    let promoted = a.replica_nodes.remove(0);
                    tracing::warn!(
                        "PLACEMENT: {}.{} s{}: {} promoted, {} is gone",
                        table.database,
                        table.collection,
                        a.shard_id,
                        promoted,
                        a.primary_node
                    );
                    a.primary_node = promoted;
                    changed = true;
                }
            }
            if changed {
                let mut t = table.clone();
                t.assignments = target.clone();
                for list in t.syncing.values_mut() {
                    list.retain(|n| nodes.contains(n));
                }
                t.syncing.retain(|_, v| !v.is_empty());
                self.publish_table(t).await;
            }
            // Copies missing: one more replica per shard, on the least
            // loaded node that does not hold it.
            let want = table.replication_factor.max(1) as usize;
            // A zoned shard's copies stay in its zone (card #1130).
            let node_zones = self.node_zones();
            let in_zone = |shard: u16, node: &String| match table.zones.as_ref() {
                Some(z) => z
                    .zone_of_shard(shard, table.num_shards)
                    .is_some_and(|zone| node_zones.get(node) == Some(&zone)),
                None => true,
            };
            let mut grown = target.clone();
            let mut load: HashMap<String, usize> = nodes.iter().map(|n| (n.clone(), 0)).collect();
            for a in grown.values() {
                for n in std::iter::once(&a.primary_node).chain(a.replica_nodes.iter()) {
                    *load.entry(n.clone()).or_default() += 1;
                }
            }
            let mut grew = false;
            for a in grown.values_mut() {
                if !nodes.contains(&a.primary_node) {
                    continue;
                }
                let room = nodes.iter().filter(|n| in_zone(a.shard_id, n)).count();
                while 1 + a.replica_nodes.len() < want.min(room) {
                    let Some(pick) = nodes
                        .iter()
                        .filter(|n| {
                            **n != a.primary_node
                                && !a.replica_nodes.contains(n)
                                && in_zone(a.shard_id, n)
                        })
                        .min_by_key(|n| (load.get(*n).copied().unwrap_or(0), (*n).clone()))
                        .cloned()
                    else {
                        break;
                    };
                    *load.entry(pick.clone()).or_default() += 1;
                    a.replica_nodes.push(pick);
                    grew = true;
                }
            }
            if grew {
                let current = self
                    .get_shard_table(&table.database, &table.collection)
                    .unwrap_or(table.clone());
                self.move_to(current, grown).await;
            }
        }
        let tables = self.all_tables();
        if !tables.is_empty() {
            self.broadcast_tables(&tables).await;
        }
        self.is_rebalancing.store(false, Ordering::SeqCst);
    }
}
