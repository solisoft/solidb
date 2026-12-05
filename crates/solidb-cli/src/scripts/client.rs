//! HTTP client for interacting with the SoliDB script API
//!
//! Provides methods to list, create, update, and delete scripts.

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};

/// Script summary returned by the list endpoint
#[derive(Debug, Clone, Deserialize)]
pub struct ScriptSummary {
    pub id: String,
    pub name: String,
    pub path: String,
    pub methods: Vec<String>,
    pub description: Option<String>,
    pub database: String,
    pub collection: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Full script data including code
#[derive(Debug, Clone, Deserialize)]
pub struct Script {
    #[serde(rename = "_key")]
    pub key: String,
    pub name: String,
    pub path: String,
    pub methods: Vec<String>,
    pub code: String,
    pub description: Option<String>,
    pub database: String,
    pub collection: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Request body for creating a script
#[derive(Debug, Serialize)]
pub struct CreateScriptRequest {
    pub name: String,
    pub path: String,
    pub methods: Vec<String>,
    pub code: String,
    pub description: Option<String>,
    pub collection: Option<String>,
    /// The project's service (`solidb-scripts.toml`). Without it the server
    /// filed every pushed script under `default`, while `scripts test`
    /// called the configured service and found nothing.
    pub service: String,
}

/// Response from list scripts endpoint
#[derive(Debug, Deserialize)]
pub struct ListScriptsResponse {
    pub scripts: Vec<ScriptSummary>,
}

/// Response from create script endpoint
#[derive(Debug, Deserialize)]
pub struct CreateScriptResponse {
    pub id: String,
    pub name: String,
    pub path: String,
    pub methods: Vec<String>,
    pub created_at: String,
}

/// HTTP client for the SoliDB script API
pub struct ScriptClient {
    client: Client,
    base_url: String,
    auth_token: Option<String>,
}

impl ScriptClient {
    /// Create a new script client
    pub fn new(base_url: &str, auth_token: Option<String>) -> Self {
        Self {
            client: Client::new(),
            base_url: base_url.trim_end_matches('/').to_string(),
            auth_token,
        }
    }

    /// Add auth header if token is set
    fn auth_header(
        &self,
        request: reqwest::blocking::RequestBuilder,
    ) -> reqwest::blocking::RequestBuilder {
        if let Some(token) = &self.auth_token {
            if !token.is_empty() {
                return request.bearer_auth(token);
            }
        }
        request
    }

    /// List all scripts for a database
    pub fn list_scripts(&self, database: &str) -> anyhow::Result<Vec<ScriptSummary>> {
        let url = format!("{}/_api/database/{}/scripts", self.base_url, database);
        let request = self.client.get(&url);
        let response = self.auth_header(request).send()?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            anyhow::bail!("Failed to list scripts: {} - {}", status, body);
        }

        let result: ListScriptsResponse = response.json()?;
        Ok(result.scripts)
    }

    /// Create the service `key` in `database` unless it is there. A script
    /// answers only through an existing, enabled service: pushed into one
    /// that did not exist (`default`, what `init` sets), it stayed
    /// unreachable, `404 Service 'default' not found` (card #1233).
    /// Returns whether it was created.
    pub fn ensure_service(&self, database: &str, key: &str) -> anyhow::Result<bool> {
        let url = format!(
            "{}/_api/database/{}/services/{}",
            self.base_url, database, key
        );
        let response = self.auth_header(self.client.get(&url)).send()?;
        if response.status().is_success() {
            return Ok(false);
        }
        if response.status() != reqwest::StatusCode::NOT_FOUND {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            anyhow::bail!("Failed to look up service '{}': {} - {}", key, status, body);
        }
        let url = format!("{}/_api/database/{}/services", self.base_url, database);
        let request = self
            .client
            .post(&url)
            .json(&serde_json::json!({"key": key, "name": key}));
        let response = self.auth_header(request).send()?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            anyhow::bail!("Failed to create service '{}': {} - {}", key, status, body);
        }
        Ok(true)
    }

    /// Get a single script by ID
    pub fn get_script(&self, database: &str, script_id: &str) -> anyhow::Result<Script> {
        let url = format!(
            "{}/_api/database/{}/scripts/{}",
            self.base_url, database, script_id
        );
        let request = self.client.get(&url);
        let response = self.auth_header(request).send()?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            anyhow::bail!("Failed to get script: {} - {}", status, body);
        }

        let script: Script = response.json()?;
        Ok(script)
    }

    /// Find a script by its API path
    pub fn find_script_by_path(
        &self,
        database: &str,
        api_path: &str,
    ) -> anyhow::Result<Option<Script>> {
        let scripts = self.list_scripts(database)?;

        // Normalize path for comparison (remove leading slash if present)
        let normalized_path = api_path.trim_start_matches('/');

        for summary in scripts {
            let script_path = summary.path.trim_start_matches('/');
            if script_path == normalized_path {
                // Found it, now get the full script with code
                return Ok(Some(self.get_script(database, &summary.id)?));
            }
        }

        Ok(None)
    }

    /// Create a new script
    #[allow(clippy::too_many_arguments)]
    pub fn create_script(
        &self,
        database: &str,
        path: &str,
        methods: &[String],
        code: &str,
        description: Option<&str>,
        collection: Option<&str>,
        service: &str,
    ) -> anyhow::Result<CreateScriptResponse> {
        let url = format!("{}/_api/database/{}/scripts", self.base_url, database);

        // Generate name from path
        let name = super::mapper::ScriptMeta::name_from_path(path);

        let request_body = CreateScriptRequest {
            name,
            path: path.trim_start_matches('/').to_string(),
            methods: methods.to_vec(),
            code: code.to_string(),
            description: description.map(|s| s.to_string()),
            collection: collection.map(|s| s.to_string()),
            service: service.to_string(),
        };

        let request = self.client.post(&url).json(&request_body);
        let response = self.auth_header(request).send()?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            anyhow::bail!("Failed to create script: {} - {}", status, body);
        }

        let result: CreateScriptResponse = response.json()?;
        Ok(result)
    }

    /// Update an existing script
    #[allow(clippy::too_many_arguments)]
    pub fn update_script(
        &self,
        database: &str,
        script_id: &str,
        path: &str,
        methods: &[String],
        code: &str,
        description: Option<&str>,
        collection: Option<&str>,
        service: &str,
    ) -> anyhow::Result<Script> {
        let url = format!(
            "{}/_api/database/{}/scripts/{}",
            self.base_url, database, script_id
        );

        // Generate name from path
        let name = super::mapper::ScriptMeta::name_from_path(path);

        let request_body = CreateScriptRequest {
            name,
            path: path.trim_start_matches('/').to_string(),
            methods: methods.to_vec(),
            code: code.to_string(),
            description: description.map(|s| s.to_string()),
            collection: collection.map(|s| s.to_string()),
            service: service.to_string(),
        };

        let request = self.client.put(&url).json(&request_body);
        let response = self.auth_header(request).send()?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            anyhow::bail!("Failed to update script: {} - {}", status, body);
        }

        let result: Script = response.json()?;
        Ok(result)
    }

    /// Delete a script
    pub fn delete_script(&self, database: &str, script_id: &str) -> anyhow::Result<()> {
        let url = format!(
            "{}/_api/database/{}/scripts/{}",
            self.base_url, database, script_id
        );

        let request = self.client.delete(&url);
        let response = self.auth_header(request).send()?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            anyhow::bail!("Failed to delete script: {} - {}", status, body);
        }

        Ok(())
    }

    /// Delete a script by its API path
    pub fn delete_script_by_path(&self, database: &str, api_path: &str) -> anyhow::Result<bool> {
        if let Some(script) = self.find_script_by_path(database, api_path)? {
            self.delete_script(database, &script.key)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Test connection to the server
    pub fn test_connection(&self) -> anyhow::Result<()> {
        let url = format!("{}/_api/health", self.base_url);
        let response = self.client.get(&url).send()?;

        if !response.status().is_success() {
            anyhow::bail!(
                "Failed to connect to server: {} {}",
                response.status(),
                response.text().unwrap_or_default()
            );
        }

        Ok(())
    }

    /// Login to the server and get an authentication token
    pub fn login(&self, username: &str, password: &str) -> anyhow::Result<String> {
        let url = format!("{}/auth/login", self.base_url);

        #[derive(Serialize)]
        struct LoginRequest {
            username: String,
            password: String,
        }

        #[derive(Deserialize)]
        struct LoginResponse {
            token: String,
        }

        let request_body = LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
        };

        let response = self.client.post(&url).json(&request_body).send()?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            if status.as_u16() == 400 {
                anyhow::bail!("Invalid credentials");
            }
            anyhow::bail!("Login failed: {} - {}", status, body);
        }

        let result: LoginResponse = response.json()?;
        Ok(result.token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_http::{dead_url, Mock, Req};
    use crate::scripts::watcher::tests::script_api;
    use serde_json::json;

    fn api(req: &Req) -> (u16, String) {
        let p = req.path.as_str();
        match (req.method.as_str(), p) {
            ("GET", "/_api/database/shop/services/exists") => (200, "{}".into()),
            ("GET", "/_api/database/shop/services/broken") => (500, "lookup broke".into()),
            ("GET", p) if p.starts_with("/_api/database/shop/services/") => (404, String::new()),
            ("POST", "/_api/database/shop/services") => {
                if req.json()["key"] == "norights" {
                    (403, "forbidden".into())
                } else {
                    (201, "{}".into())
                }
            }
            ("POST", "/auth/login") => match req.json()["password"].as_str() {
                Some("right") => (200, json!({"token": "T"}).to_string()),
                Some("locked") => (403, "account locked".into()),
                _ => (400, "bad".into()),
            },
            _ => script_api(req),
        }
    }

    #[test]
    fn a_service_is_created_only_when_missing() {
        let mock = Mock::start(api);
        let c = ScriptClient::new(&mock.url, Some("tok".into()));
        assert!(!c.ensure_service("shop", "exists").unwrap());
        assert!(c.ensure_service("shop", "fresh").unwrap());
        let post = mock
            .requests()
            .into_iter()
            .find(|r| r.method == "POST")
            .unwrap();
        assert_eq!(post.json(), json!({"key": "fresh", "name": "fresh"}));
        assert_eq!(post.headers["authorization"], "Bearer tok");

        let err = c.ensure_service("shop", "broken").unwrap_err().to_string();
        assert!(
            err.contains("Failed to look up service 'broken'") && err.contains("lookup broke"),
            "{err}"
        );
        let err = c
            .ensure_service("shop", "norights")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Failed to create service 'norights'") && err.contains("forbidden"),
            "{err}"
        );
    }

    #[test]
    fn script_calls_say_what_the_server_refused() {
        let mock = Mock::start(api);
        // An empty token sends no Authorization header.
        let c = ScriptClient::new(&format!("{}/", mock.url), Some(String::new()));
        let err = c.list_scripts("bad").unwrap_err().to_string();
        assert!(
            err.starts_with("Failed to list scripts: 500") && err.ends_with("boom"),
            "{err}"
        );
        let err = c.get_script("shop", "zzz").unwrap_err().to_string();
        assert!(err.starts_with("Failed to get script: 404"), "{err}");
        let m = ["GET".to_string()];
        let err = c
            .create_script("half", "/a", &m, "x", None, None, "default")
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Failed to create script: 500") && err.contains("refused"),
            "{err}"
        );
        let err = c
            .update_script("half", "s1", "/a", &m, "x", Some("d"), Some("c"), "svc")
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("Failed to update script: 500"), "{err}");
        let err = c.delete_script("half", "s1").unwrap_err().to_string();
        assert!(err.starts_with("Failed to delete script: 500"), "{err}");
        assert!(mock
            .requests()
            .iter()
            .all(|r| !r.headers.contains_key("authorization")));

        // The update sends what it was given, its path without the slash.
        let put = mock
            .requests()
            .into_iter()
            .find(|r| r.method == "PUT")
            .unwrap();
        assert_eq!(
            put.json(),
            json!({"name": "a", "path": "a", "methods": ["GET"], "code": "x",
                   "description": "d", "collection": "c", "service": "svc"})
        );
    }

    #[test]
    fn scripts_are_deleted_by_path_when_they_exist() {
        let mock = Mock::start(api);
        let c = ScriptClient::new(&mock.url, None);
        assert!(c.delete_script_by_path("shop", "/users/:id").unwrap());
        assert!(!c.delete_script_by_path("shop", "nothing/here").unwrap());
        assert_eq!(mock.hits("DELETE", "/_api/database/shop/scripts/s1"), 1);
        assert!(c.delete_script_by_path("bad", "users/:id").is_err());
    }

    #[test]
    fn connection_and_login() {
        let mock = Mock::start(api);
        let c = ScriptClient::new(&mock.url, None);
        c.test_connection().unwrap();
        assert_eq!(c.login("admin", "right").unwrap(), "T");
        assert_eq!(
            c.login("admin", "wrong").unwrap_err().to_string(),
            "Invalid credentials"
        );
        let err = c.login("admin", "locked").unwrap_err().to_string();
        assert!(
            err.starts_with("Login failed: 403") && err.ends_with("account locked"),
            "{err}"
        );
        let login = mock
            .requests()
            .into_iter()
            .find(|r| r.path == "/auth/login")
            .unwrap();
        assert_eq!(
            login.json(),
            json!({"username": "admin", "password": "right"})
        );

        let down = Mock::start(|_| (503, "maintenance".into()));
        let err = ScriptClient::new(&down.url, None)
            .test_connection()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Failed to connect to server: 503") && err.contains("maintenance"),
            "{err}"
        );
        assert!(ScriptClient::new(&dead_url(), None)
            .test_connection()
            .is_err());
    }
}
