use super::DriverError;
use reqwest;
use serde_json::Value;
use std::time::Duration;

/// A client of the server's HTTP API.
///
/// Every path here is one `server::routes` serves (they are exercised
/// against a real router in `tests/driver_http_client_tests.rs`). Several
/// used to name routes that do not exist (`/_api/query`,
/// `/_api/transaction/begin`, `/health`, ...), so those calls could only
/// fail.
pub struct HttpClient {
    base_url: String,
    database: Option<String>,
    token: Option<String>,
    api_key: Option<String>,
    client: reqwest::Client,
}

impl HttpClient {
    pub fn new(base_url: &str) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(16)
            .build()
            .unwrap();

        Self {
            base_url: base_url.to_string().trim_end_matches('/').to_string(),
            database: None,
            token: None,
            api_key: None,
            client,
        }
    }

    pub fn with_database(mut self, database: &str) -> Self {
        self.database = Some(database.to_string());
        self
    }

    pub fn set_database(&mut self, database: &str) {
        self.database = Some(database.to_string());
    }

    pub async fn login(
        &mut self,
        database: &str,
        username: &str,
        password: &str,
    ) -> Result<(), DriverError> {
        let response = self
            .client
            .post(format!("{}/auth/login", self.base_url))
            .json(&serde_json::json!({
                "database": database,
                "username": username,
                "password": password
            }))
            .send()
            .await
            .map_err(|e| DriverError::ConnectionError(format!("HTTP request failed: {}", e)))?;

        if response.status() == 401 {
            return Err(DriverError::AuthError("Invalid credentials".to_string()));
        }

        let data: Value = response.json().await.map_err(|e| {
            DriverError::ProtocolError(format!("Failed to parse login response: {}", e))
        })?;

        if let Some(token) = data.get("token").and_then(|t| t.as_str()) {
            self.token = Some(token.to_string());
            self.database = Some(database.to_string());
            Ok(())
        } else {
            Err(DriverError::AuthError("No token in response".to_string()))
        }
    }

    /// Authenticate with a JWT (`Authorization: Bearer`).
    pub fn set_token(&mut self, token: &str) {
        self.token = Some(token.to_string());
    }

    /// Authenticate with an API key (`X-API-Key`). An API key is not a
    /// JWT: sent as a bearer token it was refused.
    pub fn set_api_key(&mut self, api_key: &str) {
        self.api_key = Some(api_key.to_string());
    }

    fn get_headers(&self) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        if let Some(token) = &self.token {
            headers.insert(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", token).parse().unwrap(),
            );
        }
        if let Some(key) = self.api_key.as_deref().and_then(|k| k.parse().ok()) {
            headers.insert("X-API-Key", key);
        }
        headers
    }

    fn database(&self) -> Result<&str, DriverError> {
        self.database
            .as_deref()
            .ok_or_else(|| DriverError::ProtocolError("No database specified".to_string()))
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<reqwest::Response, DriverError> {
        let url = format!("{}{}", self.base_url, path);
        let mut request = self.client.request(method.parse().unwrap(), &url);
        request = request.headers(self.get_headers());

        if let Some(b) = body {
            request = request.json(b);
        }

        request
            .send()
            .await
            .map_err(|e| DriverError::ConnectionError(format!("HTTP request failed: {}", e)))
    }

    async fn request<T>(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<T, DriverError>
    where
        T: serde::de::DeserializeOwned,
    {
        let response = self.send(method, path, body).await?;
        Self::read(method, path, response).await
    }

    async fn read<T>(
        method: &str,
        path: &str,
        response: reqwest::Response,
    ) -> Result<T, DriverError>
    where
        T: serde::de::DeserializeOwned,
    {
        let status = response.status();

        if !status.is_success() {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(DriverError::ServerError(format!(
                "HTTP {} {}: {}",
                status, path, error_text
            )));
        }

        let text = response
            .text()
            .await
            .map_err(|e| DriverError::ProtocolError(format!("Failed to read response: {}", e)))?;

        if text.is_empty() {
            return Err(DriverError::ServerError(format!(
                "Empty response for HTTP {} {}",
                method, path
            )));
        }

        serde_json::from_str(&text).map_err(|e| {
            DriverError::ProtocolError(format!("Failed to parse response: {} - Text: {}", e, text))
        })
    }

    pub async fn list_databases(&self) -> Result<Vec<String>, DriverError> {
        let response: Value = self.request("GET", "/_api/databases", None).await?;
        Ok(response
            .get("databases")
            .and_then(|d| d.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|s| s.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default())
    }

    pub async fn create_database(&self, name: &str) -> Result<(), DriverError> {
        self.request::<Value>(
            "POST",
            "/_api/database",
            Some(&serde_json::json!({"name": name})),
        )
        .await?;
        Ok(())
    }

    pub async fn list_collections(
        &self,
        database: Option<&str>,
    ) -> Result<Vec<Value>, DriverError> {
        let db = match database {
            Some(db) => db,
            None => self.database()?,
        };
        let response: Value = self
            .request("GET", &format!("/_api/database/{}/collection", db), None)
            .await?;
        Ok(response
            .get("collections")
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn create_collection(&self, name: &str) -> Result<(), DriverError> {
        let db = self.database()?;
        self.request::<Value>(
            "POST",
            &format!("/_api/database/{}/collection", db),
            Some(&serde_json::json!({"name": name})),
        )
        .await?;
        Ok(())
    }

    /// Insert a document; the stored document is returned. A refusal (a
    /// duplicate key, a schema) is an error, not the error's body.
    pub async fn insert(
        &self,
        collection: &str,
        document: Value,
        key: Option<&str>,
    ) -> Result<Value, DriverError> {
        let db = self.database()?;
        let mut doc = document;
        if let Some(k) = key {
            if let Some(obj) = doc.as_object_mut() {
                obj.insert("_key".to_string(), serde_json::json!(k));
            }
        }
        let path = format!("/_api/database/{}/document/{}", db, collection);
        self.request("POST", &path, Some(&doc)).await
    }

    /// The document under `key`, or `None` when there is none.
    pub async fn get(&self, collection: &str, key: &str) -> Result<Option<Value>, DriverError> {
        let db = self.database()?;
        let path = format!("/_api/database/{}/document/{}/{}", db, collection, key);
        let response = self.send("GET", &path, None).await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Self::read("GET", &path, response).await.map(Some)
    }

    /// Update the document under `key`: its fields merged into the stored
    /// ones, or (`merge: false`) the whole document replaced.
    pub async fn update(
        &self,
        collection: &str,
        key: &str,
        document: Value,
        merge: bool,
    ) -> Result<(), DriverError> {
        let db = self.database()?;
        let mut path = format!("/_api/database/{}/document/{}/{}", db, collection, key);
        if !merge {
            path.push_str("?replace=true");
        }
        self.request::<Value>("PUT", &path, Some(&document)).await?;
        Ok(())
    }

    pub async fn delete(&self, collection: &str, key: &str) -> Result<(), DriverError> {
        let db = self.database()?;
        let path = format!("/_api/database/{}/document/{}/{}", db, collection, key);
        let response = self.send("DELETE", &path, None).await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let text = response.text().await.unwrap_or_default();
        Err(DriverError::ServerError(format!(
            "HTTP {} {}: {}",
            status, path, text
        )))
    }

    /// A page of a collection's documents, in key order.
    pub async fn list(
        &self,
        collection: &str,
        limit: i32,
        offset: i32,
    ) -> Result<Vec<Value>, DriverError> {
        // SDBQL has no collection bind parameter: the name goes in the
        // query, so only a plain collection name is taken.
        let plain = !collection.is_empty()
            && collection
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !plain {
            return Err(DriverError::ProtocolError(format!(
                "Invalid collection name: {collection:?}"
            )));
        }
        self.query(
            &format!("FOR d IN {collection} SORT d._key LIMIT @offset, @limit RETURN d"),
            Some(serde_json::json!({
                "offset": offset.max(0),
                "limit": limit.max(0),
            })),
        )
        .await
    }

    pub async fn query(
        &self,
        sdbql: &str,
        bind_vars: Option<Value>,
    ) -> Result<Vec<Value>, DriverError> {
        let db = self.database()?;
        let mut payload = serde_json::json!({ "query": sdbql });
        if let Some(bv) = bind_vars {
            payload["bindVars"] = bv;
        }
        let response: Value = self
            .request(
                "POST",
                &format!("/_api/database/{}/cursor", db),
                Some(&payload),
            )
            .await?;
        Ok(response
            .get("result")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn begin_transaction(
        &self,
        isolation_level: Option<&str>,
    ) -> Result<String, DriverError> {
        let db = self.database()?;
        let mut payload = serde_json::json!({});
        if let Some(il) = isolation_level {
            payload["isolationLevel"] = serde_json::json!(il);
        }
        let response: Value = self
            .request(
                "POST",
                &format!("/_api/database/{}/transaction/begin", db),
                Some(&payload),
            )
            .await?;
        response
            .get("id")
            .and_then(|t| t.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| DriverError::ProtocolError("No transaction id in response".to_string()))
    }

    pub async fn commit_transaction(&self, tx_id: &str) -> Result<(), DriverError> {
        let db = self.database()?;
        self.request::<Value>(
            "POST",
            &format!("/_api/database/{}/transaction/{}/commit", db, tx_id),
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn rollback_transaction(&self, tx_id: &str) -> Result<(), DriverError> {
        let db = self.database()?;
        self.request::<Value>(
            "POST",
            &format!("/_api/database/{}/transaction/{}/rollback", db, tx_id),
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn cluster_status(&self) -> Result<Value, DriverError> {
        self.request("GET", "/_api/cluster/status", None).await
    }

    pub async fn cluster_info(&self) -> Result<Value, DriverError> {
        self.request("GET", "/_api/cluster/info", None).await
    }

    /// Whether the server answers its health check.
    pub async fn ping(&self) -> Result<bool, DriverError> {
        let response = self.request::<Value>("GET", "/_api/health", None).await;
        Ok(response.is_ok())
    }
}
