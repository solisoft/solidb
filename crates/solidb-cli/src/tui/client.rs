//! HTTP client wrapper for TUI API calls

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;

/// The first `max` chars of `text`, to quote an answer in an error. Cut by
/// chars: a byte slice panicked when the cut fell inside a multi-byte char.
fn excerpt(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

/// TUI HTTP client for SoliDB API
pub struct TuiClient {
    client: Client,
    base_url: String,
    api_key: Option<String>,
}

/// Database info from API
#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseInfo {
    pub name: String,
}

/// Collection info from API
#[derive(Debug, Clone, Deserialize)]
pub struct CollectionInfo {
    pub name: String,
    #[serde(default)]
    pub count: u64,
    #[serde(rename = "type", default)]
    pub collection_type: String,
}

/// Document from API
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Document {
    #[serde(rename = "_key")]
    pub key: String,
    #[serde(flatten)]
    pub data: serde_json::Value,
}

/// Index info from API
#[derive(Debug, Clone, Deserialize)]
pub struct IndexInfo {
    pub name: String,
    pub index_type: String,
    #[serde(default)]
    pub fields: Vec<String>,
    #[serde(default)]
    pub unique: bool,
    #[serde(default)]
    pub sparse: bool,
}

/// Queue stats from API
#[derive(Debug, Clone, Deserialize)]
pub struct QueueStats {
    pub name: String,
    pub pending: usize,
    pub running: usize,
    pub completed: usize,
    pub failed: usize,
    pub total: usize,
}

/// Job info from API
#[derive(Debug, Clone, Deserialize)]
pub struct JobInfo {
    #[serde(rename = "_key")]
    pub id: String,
    pub queue: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub script_path: String,
    pub status: serde_json::Value,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default)]
    pub max_retries: i32,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub started_at: Option<u64>,
    #[serde(default)]
    pub completed_at: Option<u64>,
}

/// Cluster node info
#[derive(Debug, Clone, Deserialize)]
pub struct ClusterNode {
    pub id: String,
    pub address: String,
    #[serde(default)]
    pub api_address: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub last_heartbeat: Option<u64>,
}

/// Cluster status response
#[derive(Debug, Clone, Deserialize)]
pub struct ClusterStatus {
    pub node_id: String,
    #[serde(default)]
    pub nodes: Vec<ClusterNode>,
    #[serde(default)]
    pub is_cluster_mode: bool,
}

/// Query result
#[derive(Debug, Clone, Deserialize)]
pub struct QueryResult {
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub result: Vec<serde_json::Value>,
    #[serde(default)]
    pub count: Option<u64>,
    #[serde(default)]
    pub error: bool,
    #[serde(default, alias = "errorMessage")]
    pub error_message: Option<String>,
}

/// Document list response
#[derive(Debug, Clone)]
pub struct DocumentListResponse {
    pub documents: Vec<serde_json::Value>,
    pub total: u64,
    pub offset: u64,
    pub limit: u64,
}

impl TuiClient {
    /// Create a new TUI client
    pub fn new(base_url: &str, api_key: Option<String>) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("Failed to create HTTP client");

        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
        }
    }

    /// Build request with auth headers
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::blocking::RequestBuilder {
        let url = format!("{}{}", self.base_url, path);
        let mut req = self.client.request(method, &url);

        if let Some(ref key) = self.api_key {
            // API keys start with "sk_", JWT tokens don't
            if key.starts_with("sk_") {
                req = req.header("X-API-Key", key);
            } else {
                req = req.header("Authorization", format!("Bearer {}", key));
            }
        }

        req
    }

    /// Test connection to server
    pub fn test_connection(&self) -> Result<bool, String> {
        match self.request(reqwest::Method::GET, "/_api/databases").send() {
            Ok(resp) => {
                if resp.status().is_success() {
                    Ok(true)
                } else if resp.status().as_u16() == 401 {
                    // A credential given and refused: said now, rather than
                    // by every view of a TUI that opened empty (card #1187).
                    // Without one, the server is reachable and the views say
                    // what they lack.
                    match self.api_key {
                        Some(_) => Err("The server refused the credential (HTTP 401)".to_string()),
                        None => Ok(true),
                    }
                } else {
                    Err(format!("Server returned status: {}", resp.status()))
                }
            }
            Err(e) => Err(format!("Connection failed: {}", e)),
        }
    }

    /// List all databases
    pub fn list_databases(&self) -> Result<Vec<DatabaseInfo>, String> {
        let resp = self
            .request(reqwest::Method::GET, "/_api/databases")
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!("Server returned status: {}", resp.status()));
        }

        #[derive(Deserialize)]
        struct Response {
            databases: Vec<String>,
        }

        let text = resp.text().map_err(|e| format!("Read failed: {}", e))?;
        let data: Response = serde_json::from_str(&text).map_err(|e| {
            format!(
                "JSON parse failed: {} (response: {})",
                e,
                excerpt(&text, 200)
            )
        })?;

        Ok(data
            .databases
            .into_iter()
            .map(|name| DatabaseInfo { name })
            .collect())
    }

    /// List collections in a database
    pub fn list_collections(&self, database: &str) -> Result<Vec<CollectionInfo>, String> {
        let path = format!("/_api/database/{}/collection", database);
        let resp = self
            .request(reqwest::Method::GET, &path)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!("Server returned status: {}", resp.status()));
        }

        #[derive(Deserialize)]
        struct Response {
            collections: Vec<CollectionInfo>,
        }

        let data: Response = resp
            .json()
            .map_err(|e| format!("JSON parse failed: {}", e))?;
        Ok(data.collections)
    }

    /// Get collection count
    pub fn get_collection_count(&self, database: &str, collection: &str) -> Result<u64, String> {
        let path = format!(
            "/_api/database/{}/collection/{}/count",
            database, collection
        );
        let resp = self
            .request(reqwest::Method::GET, &path)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!("Server returned status: {}", resp.status()));
        }

        #[derive(Deserialize)]
        struct Response {
            count: u64,
        }

        let data: Response = resp
            .json()
            .map_err(|e| format!("JSON parse failed: {}", e))?;
        Ok(data.count)
    }

    /// List documents in a collection with pagination (uses query)
    pub fn list_documents(
        &self,
        database: &str,
        collection: &str,
        offset: u64,
        limit: u64,
    ) -> Result<DocumentListResponse, String> {
        // First get total count
        let total = self.get_collection_count(database, collection).unwrap_or(0);

        // Use SDBQL query to get documents with pagination
        let query = format!(
            "FOR doc IN {} LIMIT {}, {} RETURN doc",
            collection, offset, limit
        );

        let result = self.execute_query(database, &query)?;

        Ok(DocumentListResponse {
            documents: result.result,
            total,
            offset,
            limit,
        })
    }

    /// Get a single document
    pub fn get_document(
        &self,
        database: &str,
        collection: &str,
        key: &str,
    ) -> Result<serde_json::Value, String> {
        let path = format!(
            "/_api/database/{}/document/{}/{}",
            database, collection, key
        );
        let resp = self
            .request(reqwest::Method::GET, &path)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!("Server returned status: {}", resp.status()));
        }

        let data: serde_json::Value = resp
            .json()
            .map_err(|e| format!("JSON parse failed: {}", e))?;
        Ok(data)
    }

    /// Execute an SDBQL query
    pub fn execute_query(&self, database: &str, query: &str) -> Result<QueryResult, String> {
        let path = format!("/_api/database/{}/cursor", database);

        let mut body = HashMap::new();
        body.insert("query", query);

        let resp = self
            .request(reqwest::Method::POST, &path)
            .json(&body)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().unwrap_or_default();
            return Err(format!("Query failed ({}): {}", status, text));
        }

        let mut data: QueryResult = resp
            .json()
            .map_err(|e| format!("JSON parse failed: {}", e))?;

        if data.error {
            return Err(data
                .error_message
                .unwrap_or_else(|| "Unknown error".to_string()));
        }

        while data.has_more {
            let id = data
                .id
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or("Missing cursor id")?;
            let path = format!("/_api/cursor/{id}");
            let page = self
                .request(reqwest::Method::PUT, &path)
                .send()
                .and_then(|r| r.error_for_status())
                .and_then(|r| r.json::<QueryResult>());
            match page {
                Ok(page) if !page.error && (!page.has_more || !page.result.is_empty()) => {
                    data.result.extend(page.result);
                    data.has_more = page.has_more;
                    data.id = page.id;
                }
                failed => {
                    let _ = self.request(reqwest::Method::DELETE, &path).send();
                    return Err(match failed {
                        Err(e) => e.to_string(),
                        Ok(page) => page
                            .error_message
                            .unwrap_or_else(|| "Cursor made no progress".into()),
                    });
                }
            }
        }
        Ok(data)
    }

    /// List indexes for a collection
    pub fn list_indexes(&self, database: &str, collection: &str) -> Result<Vec<IndexInfo>, String> {
        let path = format!("/_api/database/{}/index/{}", database, collection);
        let resp = self
            .request(reqwest::Method::GET, &path)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!("Server returned status: {}", resp.status()));
        }

        #[derive(Deserialize)]
        struct Response {
            indexes: Vec<IndexInfo>,
        }

        let text = resp.text().map_err(|e| format!("Read failed: {}", e))?;
        let data: Response = serde_json::from_str(&text).map_err(|e| {
            format!(
                "JSON parse failed: {} (response: {})",
                e,
                excerpt(&text, 300)
            )
        })?;
        Ok(data.indexes)
    }

    /// Get cluster status
    pub fn get_cluster_status(&self) -> Result<ClusterStatus, String> {
        let resp = self
            .request(reqwest::Method::GET, "/_api/cluster/status")
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!("Server returned status: {}", resp.status()));
        }

        let data: ClusterStatus = resp
            .json()
            .map_err(|e| format!("JSON parse failed: {}", e))?;
        Ok(data)
    }

    /// Get cluster info
    pub fn get_cluster_info(&self) -> Result<serde_json::Value, String> {
        let resp = self
            .request(reqwest::Method::GET, "/_api/cluster/info")
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!("Server returned status: {}", resp.status()));
        }

        let data: serde_json::Value = resp
            .json()
            .map_err(|e| format!("JSON parse failed: {}", e))?;
        Ok(data)
    }

    /// Create a new document
    pub fn create_document(
        &self,
        database: &str,
        collection: &str,
        document: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let path = format!("/_api/database/{}/document/{}", database, collection);
        let resp = self
            .request(reqwest::Method::POST, &path)
            .json(document)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().unwrap_or_default();
            return Err(format!("Create failed ({}): {}", status, text));
        }

        let data: serde_json::Value = resp
            .json()
            .map_err(|e| format!("JSON parse failed: {}", e))?;
        Ok(data)
    }

    /// Update a document
    pub fn update_document(
        &self,
        database: &str,
        collection: &str,
        key: &str,
        document: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let path = format!(
            "/_api/database/{}/document/{}/{}",
            database, collection, key
        );
        let resp = self
            .request(reqwest::Method::PATCH, &path)
            .json(document)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().unwrap_or_default();
            return Err(format!("Update failed ({}): {}", status, text));
        }

        let data: serde_json::Value = resp
            .json()
            .map_err(|e| format!("JSON parse failed: {}", e))?;
        Ok(data)
    }

    /// Delete a document
    pub fn delete_document(
        &self,
        database: &str,
        collection: &str,
        key: &str,
    ) -> Result<(), String> {
        let path = format!(
            "/_api/database/{}/document/{}/{}",
            database, collection, key
        );
        let resp = self
            .request(reqwest::Method::DELETE, &path)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().unwrap_or_default();
            return Err(format!("Delete failed ({}): {}", status, text));
        }

        Ok(())
    }

    /// Create a new collection
    pub fn create_collection(&self, database: &str, name: &str) -> Result<(), String> {
        let path = format!("/_api/database/{}/collection", database);

        let mut body = HashMap::new();
        body.insert("name", name);

        let resp = self
            .request(reqwest::Method::POST, &path)
            .json(&body)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().unwrap_or_default();
            return Err(format!("Create collection failed ({}): {}", status, text));
        }

        Ok(())
    }

    /// Delete a collection
    pub fn delete_collection(&self, database: &str, name: &str) -> Result<(), String> {
        let path = format!("/_api/database/{}/collection/{}", database, name);
        let resp = self
            .request(reqwest::Method::DELETE, &path)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().unwrap_or_default();
            return Err(format!("Delete collection failed ({}): {}", status, text));
        }

        Ok(())
    }

    /// Truncate a collection
    pub fn truncate_collection(&self, database: &str, name: &str) -> Result<(), String> {
        let path = format!("/_api/database/{}/collection/{}/truncate", database, name);
        let resp = self
            .request(reqwest::Method::PUT, &path)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().unwrap_or_default();
            return Err(format!("Truncate collection failed ({}): {}", status, text));
        }

        Ok(())
    }

    /// Create a new database
    pub fn create_database(&self, name: &str) -> Result<(), String> {
        let path = "/_api/database";

        let mut body = HashMap::new();
        body.insert("name", name);

        let resp = self
            .request(reqwest::Method::POST, path)
            .json(&body)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().unwrap_or_default();
            return Err(format!("Create database failed ({}): {}", status, text));
        }

        Ok(())
    }

    /// Delete a database
    pub fn delete_database(&self, name: &str) -> Result<(), String> {
        let path = format!("/_api/database/{}", name);
        let resp = self
            .request(reqwest::Method::DELETE, &path)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().unwrap_or_default();
            return Err(format!("Delete database failed ({}): {}", status, text));
        }

        Ok(())
    }

    /// List queues with stats
    pub fn list_queues(&self, database: &str) -> Result<Vec<QueueStats>, String> {
        let path = format!("/_api/database/{}/queues", database);
        let resp = self
            .request(reqwest::Method::GET, &path)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!("Server returned status: {}", resp.status()));
        }

        let text = resp.text().map_err(|e| format!("Read failed: {}", e))?;
        let data: Vec<QueueStats> = serde_json::from_str(&text).map_err(|e| {
            format!(
                "JSON parse failed: {} (response: {})",
                e,
                excerpt(&text, 200)
            )
        })?;
        Ok(data)
    }

    /// List jobs in a queue
    pub fn list_jobs(
        &self,
        database: &str,
        queue: &str,
        limit: usize,
    ) -> Result<Vec<JobInfo>, String> {
        let path = format!(
            "/_api/database/{}/queues/{}/jobs?limit={}",
            database, queue, limit
        );
        let resp = self
            .request(reqwest::Method::GET, &path)
            .send()
            .map_err(|e| format!("Request failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!("Server returned status: {}", resp.status()));
        }

        #[derive(Deserialize)]
        struct Response {
            jobs: Vec<JobInfo>,
        }

        let text = resp.text().map_err(|e| format!("Read failed: {}", e))?;
        let data: Response = serde_json::from_str(&text).map_err(|e| {
            format!(
                "JSON parse failed: {} (response: {})",
                e,
                excerpt(&text, 300)
            )
        })?;
        Ok(data.jobs)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mock_http::{dead_url, Mock, Req};
    use serde_json::json;

    /// A server answering as SoliDB would for the database `shop`; the
    /// database `bad` fails with 500 and `junk` answers 200 with no JSON.
    pub(crate) fn solidb_like(req: &Req) -> (u16, String) {
        let p = req.path.as_str();
        if p.contains("/bad") || req.body.contains("\"bad\"") {
            return (500, "boom".into());
        }
        if p.contains("/junk") || req.body.contains("\"junk\"") {
            return (200, "not json".into());
        }
        let ok = |v: serde_json::Value| (200, v.to_string());
        match (req.method.as_str(), p) {
            ("GET", "/_api/databases") => ok(json!({"databases": ["_system", "shop"]})),
            ("GET", "/_api/database/shop/collection") => ok(json!({"collections": [
                {"name": "users", "count": 3, "type": "document"},
                {"name": "logs"}
            ]})),
            ("GET", "/_api/database/shop/collection/users/count") => ok(json!({"count": 120})),
            ("POST", "/_api/database/shop/cursor") => {
                let q = req.json()["query"].as_str().unwrap_or_default().to_string();
                if q.contains("FAIL") {
                    ok(json!({"error": true, "errorMessage": "bad query"}))
                } else if q.contains("SILENT") {
                    ok(json!({"error": true}))
                } else if q.contains("REJECT") {
                    (400, "parse error at 1:1".into())
                } else if let Some(rest) = q.strip_prefix("FOR doc IN users LIMIT ") {
                    // "o, l RETURN doc": fifty documents a page out of 120.
                    let mut nums = rest
                        .split(|c: char| !c.is_ascii_digit())
                        .filter(|s| !s.is_empty());
                    let o: u64 = nums.next().unwrap().parse().unwrap();
                    let l: u64 = nums.next().unwrap().parse().unwrap();
                    let docs: Vec<_> = (o..(o + l).min(120))
                        .map(|i| json!({"_key": format!("u{i}"), "_rev": "1", "name": format!("user {i}"), "age": i}))
                        .collect();
                    ok(json!({"result": docs, "count": docs.len()}))
                } else {
                    ok(json!({"result": [1, {"a": "b"}], "count": 2}))
                }
            }
            ("GET", p) if p.starts_with("/_api/database/shop/document/users/") => {
                let key = p.rsplit('/').next().unwrap();
                ok(
                    json!({"_key": key, "name": "Ann", "tags": ["x", "y"], "n": -1.5e3, "on": true, "off": false, "nil": null}),
                )
            }
            ("GET", "/_api/database/shop/index/users") => ok(json!({"indexes": [
                {"name": "idx_email", "index_type": "persistent", "fields": ["email"], "unique": true, "sparse": false},
                {"name": "by_age", "index_type": "hash", "fields": ["age", "name"], "sparse": true}
            ]})),
            ("GET", "/_api/cluster/status") => ok(json!({
                "node_id": "node-abcdef-123456",
                "is_cluster_mode": true,
                "nodes": [
                    {"id": "node-abcdef-123456-long", "address": "10.0.0.1:6746", "api_address": "10.0.0.1:6745", "status": "healthy", "last_heartbeat": 2},
                    {"id": "n2", "address": "10.0.0.2:6746", "status": "offline"},
                    {"id": "n3", "address": "10.0.0.3:6746", "status": "suspect"},
                    {"id": "n4", "address": "10.0.0.4:6746", "status": "unknown"},
                    {"id": "n5", "address": "10.0.0.5:6746", "status": "joining"}
                ]
            })),
            ("GET", "/_api/cluster/info") => ok(json!({"version": "3.4.0", "nodes": 5})),
            ("POST", "/_api/database/shop/document/users") => {
                let mut doc = req.json();
                doc["_key"] = json!("new1");
                ok(doc)
            }
            ("PATCH", "/_api/database/shop/document/users/u1") => {
                ok(json!({"_key": "u1", "patched": req.json()}))
            }
            ("DELETE", "/_api/database/shop/document/users/u1")
            | ("POST", "/_api/database/shop/collection")
            | ("DELETE", "/_api/database/shop/collection/users")
            | ("PUT", "/_api/database/shop/collection/users/truncate")
            | ("POST", "/_api/database")
            | ("DELETE", "/_api/database/shop") => ok(json!({})),
            ("GET", "/_api/database/shop/queues") => ok(json!([
                {"name": "default", "pending": 1, "running": 0, "completed": 5, "failed": 1, "total": 7}
            ])),
            ("GET", "/_api/database/shop/queues/default/jobs?limit=10") => ok(json!({"jobs": [
                {"_key": "j1", "queue": "default", "status": "pending", "created_at": 5, "last_error": "e"}
            ]})),
            _ => (404, "nope".into()),
        }
    }

    fn fixed(status: u16, body: &'static str) -> Mock {
        Mock::start(move |_| (status, body.to_string()))
    }

    #[test]
    fn connection_is_judged_by_status_and_credential() {
        let ok = fixed(200, r#"{"databases":[]}"#);
        assert_eq!(TuiClient::new(&ok.url, None).test_connection(), Ok(true));

        let refused = fixed(401, "");
        // Without a credential the server is reachable; with one, refused.
        assert_eq!(
            TuiClient::new(&refused.url, None).test_connection(),
            Ok(true)
        );
        let err = TuiClient::new(&refused.url, Some("jwt".into()))
            .test_connection()
            .unwrap_err();
        assert!(err.contains("refused the credential"), "{err}");

        let down = fixed(503, "");
        let err = TuiClient::new(&down.url, None)
            .test_connection()
            .unwrap_err();
        assert!(err.contains("503"), "{err}");

        let err = TuiClient::new(&dead_url(), None)
            .test_connection()
            .unwrap_err();
        assert!(err.starts_with("Connection failed"), "{err}");
    }

    #[test]
    fn credentials_go_in_the_header_their_kind_needs() {
        let mock = fixed(200, r#"{"databases":["a"]}"#);
        TuiClient::new(&format!("{}/", mock.url), Some("sk_abc".into()))
            .list_databases()
            .unwrap();
        TuiClient::new(&mock.url, Some("eyJ.token".into()))
            .list_databases()
            .unwrap();
        TuiClient::new(&mock.url, None).list_databases().unwrap();
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 3);
        // The trailing slash of the base URL is not doubled.
        assert!(reqs.iter().all(|r| r.path == "/_api/databases"));
        assert_eq!(
            reqs[0].headers.get("x-api-key").map(String::as_str),
            Some("sk_abc")
        );
        assert!(!reqs[0].headers.contains_key("authorization"));
        assert_eq!(
            reqs[1].headers.get("authorization").map(String::as_str),
            Some("Bearer eyJ.token")
        );
        assert!(!reqs[2].headers.contains_key("authorization"));
        assert!(!reqs[2].headers.contains_key("x-api-key"));
    }

    #[test]
    fn every_call_reads_what_the_server_answers() {
        let mock = Mock::start(solidb_like);
        let c = TuiClient::new(&mock.url, Some("sk_k".into()));

        let dbs: Vec<_> = c
            .list_databases()
            .unwrap()
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(dbs, ["_system", "shop"]);

        let colls = c.list_collections("shop").unwrap();
        assert_eq!(colls.len(), 2);
        assert_eq!(
            (
                colls[0].name.as_str(),
                colls[0].count,
                colls[0].collection_type.as_str()
            ),
            ("users", 3, "document")
        );
        assert_eq!((colls[1].count, colls[1].collection_type.as_str()), (0, ""));

        assert_eq!(c.get_collection_count("shop", "users").unwrap(), 120);

        let page = c.list_documents("shop", "users", 100, 50).unwrap();
        assert_eq!((page.total, page.offset, page.limit), (120, 100, 50));
        assert_eq!(page.documents.len(), 20);
        assert_eq!(page.documents[0]["_key"], "u100");

        let doc = c.get_document("shop", "users", "u7").unwrap();
        assert_eq!(doc["_key"], "u7");
        assert_eq!(doc["name"], "Ann");

        let q = c.execute_query("shop", "RETURN 1").unwrap();
        assert_eq!(q.result, vec![json!(1), json!({"a": "b"})]);
        assert_eq!(q.count, Some(2));
        assert_eq!(c.execute_query("shop", "FAIL").unwrap_err(), "bad query");
        assert_eq!(
            c.execute_query("shop", "SILENT").unwrap_err(),
            "Unknown error"
        );
        let err = c.execute_query("shop", "REJECT").unwrap_err();
        assert!(
            err.starts_with("Query failed (400") && err.contains("parse error at 1:1"),
            "{err}"
        );

        let idx = c.list_indexes("shop", "users").unwrap();
        assert_eq!(idx.len(), 2);
        assert!(idx[0].unique && !idx[0].sparse);
        assert_eq!(idx[1].fields, ["age", "name"]);
        assert!(!idx[1].unique && idx[1].sparse);

        let status = c.get_cluster_status().unwrap();
        assert_eq!(status.node_id, "node-abcdef-123456");
        assert!(status.is_cluster_mode);
        assert_eq!(status.nodes.len(), 5);
        assert_eq!(status.nodes[0].last_heartbeat, Some(2));
        assert_eq!(status.nodes[1].api_address, "");

        assert_eq!(c.get_cluster_info().unwrap()["nodes"], 5);

        let created = c
            .create_document("shop", "users", &json!({"name": "Bob"}))
            .unwrap();
        assert_eq!(created, json!({"name": "Bob", "_key": "new1"}));
        let updated = c
            .update_document("shop", "users", "u1", &json!({"age": 3}))
            .unwrap();
        assert_eq!(updated["patched"], json!({"age": 3}));
        c.delete_document("shop", "users", "u1").unwrap();
        c.create_collection("shop", "orders").unwrap();
        c.delete_collection("shop", "users").unwrap();
        c.truncate_collection("shop", "users").unwrap();
        c.create_database("other").unwrap();
        c.delete_database("shop").unwrap();

        let queues = c.list_queues("shop").unwrap();
        assert_eq!(queues.len(), 1);
        let q0 = &queues[0];
        assert_eq!(
            (
                q0.name.as_str(),
                q0.pending,
                q0.completed,
                q0.failed,
                q0.total
            ),
            ("default", 1, 5, 1, 7)
        );
        let jobs = c.list_jobs("shop", "default", 10).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "j1");
        assert_eq!(jobs[0].status, json!("pending"));
        assert_eq!(jobs[0].last_error.as_deref(), Some("e"));
        assert_eq!(jobs[0].started_at, None);

        // What was sent: the bodies the server reads, the verbs it routes.
        let reqs = mock.requests();
        let find = |m: &str, p: &str| {
            reqs.iter()
                .find(|r| r.method == m && r.path == p)
                .unwrap()
                .clone()
        };
        assert_eq!(
            find("POST", "/_api/database/shop/collection").json(),
            json!({"name": "orders"})
        );
        assert_eq!(
            find("POST", "/_api/database").json(),
            json!({"name": "other"})
        );
        assert_eq!(
            find("POST", "/_api/database/shop/cursor").json()["query"],
            "FOR doc IN users LIMIT 100, 50 RETURN doc"
        );
        assert_eq!(
            mock.hits("PUT", "/_api/database/shop/collection/users/truncate"),
            1
        );
        assert_eq!(mock.hits("DELETE", "/_api/database/shop"), 1);
        assert!(reqs
            .iter()
            .all(|r| r.headers.get("x-api-key").map(String::as_str) == Some("sk_k")));
    }

    type Call = fn(&TuiClient, &str) -> Result<(), String>;

    /// Every call, against database `db` (or named `db`).
    fn calls() -> Vec<(&'static str, Call)> {
        vec![
            ("list_collections", |c, db| c.list_collections(db).map(drop)),
            ("get_collection_count", |c, db| {
                c.get_collection_count(db, "users").map(drop)
            }),
            ("get_document", |c, db| {
                c.get_document(db, "users", "k").map(drop)
            }),
            ("execute_query", |c, db| {
                c.execute_query(db, "RETURN 1").map(drop)
            }),
            ("list_indexes", |c, db| {
                c.list_indexes(db, "users").map(drop)
            }),
            ("create_document", |c, db| {
                c.create_document(db, "users", &json!({})).map(drop)
            }),
            ("update_document", |c, db| {
                c.update_document(db, "users", "k", &json!({})).map(drop)
            }),
            ("delete_document", |c, db| {
                c.delete_document(db, "users", "k")
            }),
            ("create_collection", |c, db| c.create_collection(db, "x")),
            ("delete_collection", |c, db| c.delete_collection(db, "x")),
            ("truncate_collection", |c, db| {
                c.truncate_collection(db, "x")
            }),
            ("create_database", |c, db| c.create_database(db)),
            ("delete_database", |c, db| c.delete_database(db)),
            ("list_queues", |c, db| c.list_queues(db).map(drop)),
            ("list_jobs", |c, db| c.list_jobs(db, "q", 5).map(drop)),
        ]
    }

    #[test]
    fn a_failing_server_is_an_error_naming_its_status() {
        let mock = Mock::start(solidb_like);
        let c = TuiClient::new(&mock.url, None);
        for (name, call) in calls() {
            let err = call(&c, "bad").unwrap_err();
            assert!(err.contains("500"), "{name}: {err}");
        }
        // Calls that say what the server said, say it.
        for (name, call) in calls() {
            if name.starts_with("create_")
                || name.starts_with("delete_")
                || name.starts_with("truncate")
                || name == "update_document"
                || name == "execute_query"
            {
                assert!(call(&c, "bad").unwrap_err().contains("boom"), "{name}");
            }
        }
    }

    #[test]
    fn an_unreachable_server_is_a_request_error() {
        let c = TuiClient::new(&dead_url(), None);
        for (name, call) in calls() {
            let err = call(&c, "shop").unwrap_err();
            assert!(err.starts_with("Request failed"), "{name}: {err}");
        }
        for err in [
            c.list_databases().map(drop).unwrap_err(),
            c.get_cluster_status().map(drop).unwrap_err(),
            c.get_cluster_info().map(drop).unwrap_err(),
        ] {
            assert!(err.starts_with("Request failed"), "{err}");
        }
        // The count failing is tolerated, the query failing is not.
        assert!(c.list_documents("shop", "users", 0, 10).is_err());
    }

    #[test]
    fn an_answer_that_is_not_json_is_a_parse_error() {
        let mock = Mock::start(solidb_like);
        let c = TuiClient::new(&mock.url, None);
        for (name, call) in calls() {
            if let Err(err) = call(&c, "junk") {
                assert!(err.starts_with("JSON parse failed"), "{name}: {err}");
                // The calls that read text first quote what came back.
                if ["list_indexes", "list_queues", "list_jobs"].contains(&name) {
                    assert!(err.contains("(response: not json)"), "{name}: {err}");
                }
            } else {
                // Only the calls that read no body succeed.
                assert!(
                    name.starts_with("delete_")
                        || name.starts_with("truncate")
                        || name == "create_collection"
                        || name == "create_database",
                    "{name} accepted a body that is not JSON"
                );
            }
        }
        let junk = fixed(200, "not json");
        let c = TuiClient::new(&junk.url, None);
        let err = c.list_databases().unwrap_err();
        assert!(err.contains("(response: not json)"), "{err}");
        assert!(c
            .get_cluster_status()
            .unwrap_err()
            .starts_with("JSON parse failed"));
        assert!(c
            .get_cluster_info()
            .unwrap_err()
            .starts_with("JSON parse failed"));
        let down = fixed(502, "");
        let c = TuiClient::new(&down.url, None);
        assert!(c.list_databases().unwrap_err().contains("502"));
        assert!(c.get_cluster_status().unwrap_err().contains("502"));
        assert!(c.get_cluster_info().unwrap_err().contains("502"));
    }

    #[test]
    fn a_long_answer_is_quoted_only_in_part() {
        let long: &'static str =
            Box::leak(format!("{{\"x\": \"{}\"", "a".repeat(1000)).into_boxed_str());
        let mock = fixed(200, long);
        let err = TuiClient::new(&mock.url, None)
            .list_databases()
            .unwrap_err();
        let quoted = err.split("(response: ").nth(1).unwrap();
        assert_eq!(quoted.trim_end_matches(')').len(), 200);
    }

    /// An answer quoted in an error is cut by chars: cut by bytes at 200,
    /// a multi-byte char across that byte panicked the TUI.
    #[test]
    fn a_non_ascii_answer_is_quoted_without_panicking() {
        let body: &'static str = Box::leak(format!("x{}", "é".repeat(300)).into_boxed_str());
        let mock = fixed(200, body);
        let c = TuiClient::new(&mock.url, None);
        for err in [
            c.list_databases().map(drop).unwrap_err(),
            c.list_indexes("shop", "users").map(drop).unwrap_err(),
            c.list_queues("shop").map(drop).unwrap_err(),
            c.list_jobs("shop", "q", 1).map(drop).unwrap_err(),
        ] {
            let quoted = err
                .split("(response: ")
                .nth(1)
                .unwrap()
                .trim_end_matches(')');
            assert!(quoted.starts_with("xé"), "{err}");
            assert!([200, 300].contains(&quoted.chars().count()), "{err}");
        }
        assert_eq!(excerpt("abc", 10), "abc");
        assert_eq!(excerpt("名前です", 2), "名前");
    }

    #[test]
    fn query_collects_every_cursor_page() {
        let mock = Mock::start(|req| match req.path.as_str() {
            "/_api/database/shop/cursor" => {
                (200, r#"{"result":[1],"has_more":true,"id":"abc"}"#.into())
            }
            "/_api/cursor/abc" => (200, r#"{"result":[2],"has_more":false}"#.into()),
            _ => (404, String::new()),
        });
        let result = TuiClient::new(&mock.url, None)
            .execute_query("shop", "FOR d IN c RETURN d")
            .unwrap();
        assert_eq!(
            result.result,
            vec![serde_json::json!(1), serde_json::json!(2)]
        );
    }

    #[test]
    fn documents_list_with_a_zero_total_when_the_count_fails() {
        // The count is refused, the query answers: the page is listed.
        let mock = Mock::start(|req| {
            if req.path.ends_with("/count") {
                (500, String::new())
            } else {
                (200, r#"{"result":[{"_key":"a"}]}"#.to_string())
            }
        });
        let page = TuiClient::new(&mock.url, None)
            .list_documents("shop", "users", 0, 10)
            .unwrap();
        assert_eq!(page.total, 0);
        assert_eq!(page.documents.len(), 1);
    }
}
