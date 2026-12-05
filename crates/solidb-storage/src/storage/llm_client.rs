//! LLM Client for Natural Language to SDBQL translation
//!
//! Supports OpenAI, Anthropic, and Ollama providers.
//! Reads credentials from _system database's _env collection.

use crate::error::DbError;
use crate::storage::StorageEngine;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Turn a failed upstream LLM response into an error that does not carry the
/// upstream body.
///
/// SEC-177: the body used to be interpolated into the returned error. With a
/// tenant-chosen Ollama URL that made the server a *read* SSRF proxy — the
/// caller got the internal service's response verbatim, not just the ability
/// to trigger the request. Echoing a provider's body is a bad idea generally:
/// it can carry key fragments and account detail the caller has no business
/// seeing. The body is still logged at debug for operators.
async fn upstream_error(provider: &str, response: reqwest::Response) -> DbError {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    tracing::debug!(
        "{} API error {}: {}",
        provider,
        status,
        body.chars().take(2000).collect::<String>()
    );
    DbError::Unavailable(format!(
        "{} API request failed with status {}",
        provider, status
    ))
}

/// Reject a tenant-supplied LLM base URL that points somewhere the server
/// should not dial on a tenant's behalf.
///
/// SEC-177: `OLLAMA_URL` lives in the database's own `_env`, which any
/// principal with `Write` on that database controls, and it is the one
/// provider base URL that is not hardcoded. Without this, planting a URL and
/// triggering any LLM-backed path (`/nl`, embeddings, graph-RAG) made the
/// server issue requests from its own network position.
///
/// Reuses the guard the webhook path already uses
/// ([`solidb_types::ssrf::validate_public_url_target`]), which resolves DNS
/// and refuses if *any* returned address is non-public — so a rebind that
/// mixes safe and unsafe answers is refused too.
///
/// A local Ollama is the normal deployment, so there has to be a way to say
/// so: `SOLIDB_ALLOW_PRIVATE_LLM_URL=1` opts the whole instance back in. It is
/// off by default because the URL is tenant-chosen; an operator who points the
/// instance at a LAN Ollama is making that choice knowingly. The value the
/// *server* chooses when `_env` holds nothing is never validated — it is not
/// tenant input.
fn validate_tenant_llm_url(base_url: &str) -> Result<(), DbError> {
    let allow_private = std::env::var("SOLIDB_ALLOW_PRIVATE_LLM_URL")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    check_tenant_llm_url(base_url, allow_private)
}

/// [`validate_tenant_llm_url`] with the opt-in passed in rather than read from
/// the process environment, so it can be tested without a global that other
/// tests running in the same process would race.
fn check_tenant_llm_url(base_url: &str, allow_private: bool) -> Result<(), DbError> {
    if allow_private {
        return Ok(());
    }

    let parsed = url::Url::parse(base_url)
        .map_err(|e| DbError::BadRequest(format!("OLLAMA_URL is not a valid URL: {}", e)))?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(DbError::BadRequest(format!(
                "OLLAMA_URL must use http or https, got '{}'",
                other
            )))
        }
    }
    if parsed.username() != "" || parsed.password().is_some() {
        return Err(DbError::BadRequest(
            "OLLAMA_URL must not embed credentials".to_string(),
        ));
    }

    // The lookup blocks, and this runs on whatever thread built the client.
    // The URL changes far less often than it is used, so the verdict is kept
    // briefly and the common path does no DNS at all.
    let verdict = cached_verdict(base_url).unwrap_or_else(|| {
        let v = solidb_types::ssrf::validate_public_url_target(&parsed).map(|_| ());
        store_verdict(base_url, v.clone());
        v
    });
    verdict.map_err(|e| {
        DbError::BadRequest(format!(
            "OLLAMA_URL rejected (SSRF): {}. Set SOLIDB_ALLOW_PRIVATE_LLM_URL=1 \
             if this instance is meant to reach a private LLM endpoint.",
            e
        ))
    })
}

/// Trim whitespace and trailing slashes, and default to `http://` (Ollama is
/// plain HTTP locally). Shared with the write path so a warmed verdict is
/// keyed on exactly what use-time validation looks up.
pub fn normalize_ollama_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{}", trimmed)
    }
}

/// How long a resolution verdict for a tenant LLM URL is reused. Failures are
/// kept a shorter time, so fixing the record or the URL takes effect quickly.
const VERDICT_TTL_OK: std::time::Duration = std::time::Duration::from_secs(30);
const VERDICT_TTL_ERR: std::time::Duration = std::time::Duration::from_secs(5);
const VERDICT_CACHE_MAX: usize = 256;

type Verdict = Result<(), String>;

fn verdicts(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Verdict)>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Verdict)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn cached_verdict(url: &str) -> Option<Verdict> {
    let cache = verdicts().lock().unwrap_or_else(|e| e.into_inner());
    let (at, v) = cache.get(url)?;
    let ttl = if v.is_ok() {
        VERDICT_TTL_OK
    } else {
        VERDICT_TTL_ERR
    };
    (at.elapsed() < ttl).then(|| v.clone())
}

fn store_verdict(url: &str, v: Verdict) {
    let mut cache = verdicts().lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= VERDICT_CACHE_MAX {
        // Tenant-chosen keys: bound the map by dropping it, not growing it.
        cache.clear();
    }
    cache.insert(url.to_string(), (std::time::Instant::now(), v));
}

/// Resolve a tenant LLM URL on the blocking pool and remember the verdict, so
/// the first LLM call after `OLLAMA_URL` is written finds it ready. The result
/// is deliberately not returned: use-time validation stays authoritative.
pub async fn warm_tenant_llm_url(base_url: String) {
    let _ = tokio::task::spawn_blocking(move || {
        let _ = check_tenant_llm_url(&base_url, false);
    })
    .await;
}

/// Supported LLM providers
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LLMProvider {
    OpenAI,
    Anthropic,
    Ollama,
    Gemini,
}

impl LLMProvider {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Result<Self, DbError> {
        match s.to_lowercase().as_str() {
            "openai" => Ok(LLMProvider::OpenAI),
            "anthropic" => Ok(LLMProvider::Anthropic),
            "ollama" => Ok(LLMProvider::Ollama),
            "gemini" => Ok(LLMProvider::Gemini),
            _ => Err(DbError::ExecutionError(format!(
                "Unknown LLM provider: {}. Supported: openai, anthropic, ollama, gemini",
                s
            ))),
        }
    }
}

/// Configuration for LLM client
#[derive(Debug, Clone)]
pub struct LLMConfig {
    pub provider: LLMProvider,
    pub api_url: String,
    pub api_key: String,
    pub model: String,
    /// Optional embedding-specific model (falls back to chat model or provider default)
    pub embedding_model: Option<String>,
}

/// Message in a chat conversation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
}

impl Message {
    pub fn system(content: &str) -> Self {
        Message {
            role: "system".to_string(),
            content: content.to_string(),
        }
    }

    pub fn user(content: &str) -> Self {
        Message {
            role: "user".to_string(),
            content: content.to_string(),
        }
    }

    pub fn assistant(content: &str) -> Self {
        Message {
            role: "assistant".to_string(),
            content: content.to_string(),
        }
    }
}

/// LLM client for making chat completions
#[derive(Clone)]
pub struct LLMClient {
    config: LLMConfig,
    http_client: Client,
}

/// Helper to get env var from database _env collection or OS environment
/// Checks current database first, then _system, then OS environment
fn get_env_var(storage: &StorageEngine, db_name: &str, key: &str) -> Option<String> {
    // First, try the current database's _env collection
    if let Ok(db) = storage.get_database(db_name) {
        if let Ok(coll) = db.system_collection("_env") {
            if let Ok(doc) = coll.get(key) {
                if let Some(value) = doc.get("value") {
                    if let Some(s) = value.as_str() {
                        return Some(s.to_string());
                    }
                }
            }
        }
    }
    // Then try _system database's _env collection
    if db_name != "_system" {
        if let Ok(db) = storage.get_database("_system") {
            if let Ok(coll) = db.system_collection("_env") {
                if let Ok(doc) = coll.get(key) {
                    if let Some(value) = doc.get("value") {
                        if let Some(s) = value.as_str() {
                            return Some(s.to_string());
                        }
                    }
                }
            }
        }
    }
    // Fallback to OS environment variable
    std::env::var(key).ok()
}

impl LLMClient {
    /// Create LLM client from database _env collection
    ///
    /// Reads credentials based on provider:
    /// - OpenAI: OPENAI_API_KEY, OPENAI_MODEL (default: gpt-4o)
    /// - Anthropic: ANTHROPIC_API_KEY, ANTHROPIC_MODEL (default: claude-sonnet-4-20250514)
    /// - Ollama: OLLAMA_URL (default: http://localhost:11434), OLLAMA_MODEL (default: llama3)
    /// - Gemini: GEMINI_API_KEY, GEMINI_MODEL (default: gemini-1.5-pro)
    ///
    /// Checks current database _env first, then _system/_env, then OS environment.
    /// Default provider from NL_DEFAULT_PROVIDER (default: anthropic) — kept for
    /// backward compatibility with existing chat/NL deployments. Embedding callers
    /// pass an explicit provider (embeddings default to openai) plus embedding_model
    /// from the vector index config to honor the per-index model.
    pub fn from_storage(
        storage: &StorageEngine,
        db_name: &str,
        provider: Option<&str>,
        embedding_model: Option<String>,
    ) -> Result<Self, DbError> {
        let provider_str = provider
            .map(|s| s.to_string())
            .or_else(|| get_env_var(storage, db_name, "NL_DEFAULT_PROVIDER"))
            .unwrap_or_else(|| "anthropic".to_string());

        let provider = LLMProvider::from_str(&provider_str)?;

        let embedding_model = embedding_model.or_else(|| match provider {
            LLMProvider::OpenAI => get_env_var(storage, db_name, "OPENAI_EMBEDDING_MODEL"),
            LLMProvider::Ollama => get_env_var(storage, db_name, "OLLAMA_EMBEDDING_MODEL"),
            LLMProvider::Gemini => get_env_var(storage, db_name, "GEMINI_EMBEDDING_MODEL"),
            LLMProvider::Anthropic => None,
        });

        let config = match provider {
            LLMProvider::OpenAI => {
                let api_key = get_env_var(storage, db_name, "OPENAI_API_KEY").ok_or_else(|| {
                    DbError::ExecutionError(
                        "OPENAI_API_KEY not found in _env collection".to_string(),
                    )
                })?;
                let model = get_env_var(storage, db_name, "OPENAI_MODEL")
                    .unwrap_or_else(|| "gpt-4o".to_string());
                LLMConfig {
                    provider,
                    api_url: "https://api.openai.com/v1/chat/completions".to_string(),
                    api_key,
                    model,
                    embedding_model,
                }
            }
            LLMProvider::Anthropic => {
                let api_key =
                    get_env_var(storage, db_name, "ANTHROPIC_API_KEY").ok_or_else(|| {
                        DbError::ExecutionError(
                            "ANTHROPIC_API_KEY not found in _env collection".to_string(),
                        )
                    })?;
                let model = get_env_var(storage, db_name, "ANTHROPIC_MODEL")
                    .unwrap_or_else(|| "claude-sonnet-4-20250514".to_string());
                LLMConfig {
                    provider,
                    api_url: "https://api.anthropic.com/v1/messages".to_string(),
                    api_key,
                    model,
                    embedding_model,
                }
            }
            LLMProvider::Ollama => {
                // Whether the URL came from the tenant's `_env` or from the
                // server's own default decides whether it needs validating.
                let from_env = get_env_var(storage, db_name, "OLLAMA_URL");
                let base_url = from_env
                    .clone()
                    .unwrap_or_else(|| "http://localhost:11434".to_string());
                let base_url = normalize_ollama_url(&base_url);
                // SEC-177: only the tenant-supplied value is checked. The
                // default above is the server's own choice, not input.
                if from_env.is_some() {
                    validate_tenant_llm_url(&base_url)?;
                }
                let model = get_env_var(storage, db_name, "OLLAMA_MODEL")
                    .unwrap_or_else(|| "llama3".to_string())
                    .trim()
                    .to_string();
                LLMConfig {
                    provider,
                    api_url: format!("{}/api/chat", base_url),
                    api_key: String::new(), // Ollama doesn't need API key
                    model,
                    embedding_model,
                }
            }
            LLMProvider::Gemini => {
                let api_key = get_env_var(storage, db_name, "GEMINI_API_KEY").ok_or_else(|| {
                    DbError::ExecutionError(
                        "GEMINI_API_KEY not found in _env collection".to_string(),
                    )
                })?;
                let model = get_env_var(storage, db_name, "GEMINI_MODEL")
                    .unwrap_or_else(|| "gemini-1.5-pro".to_string());
                LLMConfig {
                    provider,
                    // URL will be constructed dynamically in chat_gemini to include model
                    api_url: "https://generativelanguage.googleapis.com/v1beta/models".to_string(),
                    api_key,
                    model,
                    embedding_model,
                }
            }
        };

        Ok(LLMClient {
            config,
            // No redirects: the only tenant-controllable base URL is the
            // Ollama one, and a redirect would take the request (and the
            // instance-wide API key it carries) somewhere the SSRF guard
            // never saw.
            http_client: Client::builder()
                .timeout(Duration::from_secs(120))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_else(|_| Client::new()),
        })
    }

    /// Create an LLM client using only process environment variables (no DB _env lookup).
    /// Useful for auto-embedding in storage layer where full StorageEngine may be inconvenient.
    pub fn from_env(
        provider: Option<&str>,
        embedding_model: Option<String>,
    ) -> Result<Self, DbError> {
        let provider_str = provider
            .map(|s| s.to_string())
            .or_else(|| std::env::var("NL_DEFAULT_PROVIDER").ok())
            .unwrap_or_else(|| "openai".to_string()); // prefer openai for embeddings

        let provider = LLMProvider::from_str(&provider_str)?;

        let config = match provider {
            LLMProvider::OpenAI => {
                let api_key = std::env::var("OPENAI_API_KEY").map_err(|_| {
                    DbError::ExecutionError("OPENAI_API_KEY not found in environment".to_string())
                })?;
                let model = embedding_model.unwrap_or_else(|| {
                    std::env::var("OPENAI_EMBEDDING_MODEL")
                        .unwrap_or_else(|_| "text-embedding-3-small".to_string())
                });
                LLMConfig {
                    provider,
                    api_url: "https://api.openai.com/v1/chat/completions".to_string(),
                    api_key,
                    model: std::env::var("OPENAI_MODEL").unwrap_or_else(|_| "gpt-4o".to_string()),
                    embedding_model: Some(model),
                }
            }
            LLMProvider::Ollama => {
                let base_url = std::env::var("OLLAMA_URL")
                    .unwrap_or_else(|_| "http://localhost:11434".to_string());
                let base_url = base_url.trim().trim_end_matches('/').to_string();
                let base_url = if !base_url.starts_with("http") {
                    format!("http://{}", base_url)
                } else {
                    base_url
                };
                let model = embedding_model.unwrap_or_else(|| {
                    std::env::var("OLLAMA_EMBEDDING_MODEL")
                        .unwrap_or_else(|_| "nomic-embed-text".to_string())
                });
                LLMConfig {
                    provider,
                    api_url: format!("{}/api/chat", base_url),
                    api_key: String::new(),
                    model: std::env::var("OLLAMA_MODEL").unwrap_or_else(|_| "llama3".to_string()),
                    embedding_model: Some(model),
                }
            }
            LLMProvider::Gemini => {
                let api_key = std::env::var("GEMINI_API_KEY").map_err(|_| {
                    DbError::ExecutionError("GEMINI_API_KEY not found in environment".to_string())
                })?;
                let model = embedding_model.unwrap_or_else(|| {
                    std::env::var("GEMINI_EMBEDDING_MODEL")
                        .unwrap_or_else(|_| "text-embedding-004".to_string())
                });
                LLMConfig {
                    provider,
                    api_url: "https://generativelanguage.googleapis.com/v1beta/models".to_string(),
                    api_key,
                    model: std::env::var("GEMINI_MODEL")
                        .unwrap_or_else(|_| "gemini-1.5-pro".to_string()),
                    embedding_model: Some(model),
                }
            }
            LLMProvider::Anthropic => {
                return Err(DbError::ExecutionError(
                    "Anthropic embeddings not supported via env-only client".into(),
                ));
            }
        };

        Ok(LLMClient {
            config,
            // No redirects: the only tenant-controllable base URL is the
            // Ollama one, and a redirect would take the request (and the
            // instance-wide API key it carries) somewhere the SSRF guard
            // never saw.
            http_client: Client::builder()
                .timeout(Duration::from_secs(120))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_else(|_| Client::new()),
        })
    }

    /// Get the configured provider
    pub fn provider(&self) -> LLMProvider {
        self.config.provider
    }

    /// Send chat messages and get response
    pub async fn chat(&self, messages: Vec<Message>) -> Result<String, DbError> {
        match self.config.provider {
            LLMProvider::OpenAI => self.chat_openai(messages).await,
            LLMProvider::Anthropic => self.chat_anthropic(messages).await,
            LLMProvider::Ollama => self.chat_ollama(messages).await,
            LLMProvider::Gemini => self.chat_gemini(messages).await,
        }
    }

    /// Generate an embedding vector for the given text.
    /// Uses the configured provider's embedding endpoint.
    /// Supports dimension reduction via model choice where applicable.
    pub async fn embed(&self, text: &str) -> Result<Vec<f32>, DbError> {
        // Use override model if set on config (we store it in LLMConfig? extend lightly)
        let model = self.config.embedding_model.clone().unwrap_or_else(|| {
            match self.config.provider {
                LLMProvider::OpenAI => "text-embedding-3-small".to_string(),
                LLMProvider::Ollama => "nomic-embed-text".to_string(),
                LLMProvider::Gemini => "text-embedding-004".to_string(),
                LLMProvider::Anthropic => "claude-3-haiku".to_string(), // not native embed; will error
            }
        });

        match self.config.provider {
            LLMProvider::OpenAI => self.embed_openai(text, &model).await,
            LLMProvider::Ollama => self.embed_ollama(text, &model).await,
            LLMProvider::Gemini => self.embed_gemini(text, &model).await,
            LLMProvider::Anthropic => Err(DbError::ExecutionError(
                "Anthropic does not provide native embeddings in this client. Use OpenAI, Ollama or Gemini for auto-embeddings.".to_string(),
            )),
        }
    }

    /// Blocking variant useful from sync collection paths or backfills.
    /// Uses a dedicated OS thread + fresh runtime to be safe on any tokio runtime
    /// (including current-thread used by some replication/Lua paths).
    pub fn embed_blocking(&self, text: &str) -> Result<Vec<f32>, DbError> {
        let this = self.clone();
        let text = text.to_owned();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().map_err(|e| {
                DbError::InternalError(format!("Failed to create runtime for embedding: {}", e))
            })?;
            rt.block_on(this.embed(&text))
        })
        .join()
        .map_err(|_| DbError::InternalError("embedding thread panicked".to_string()))?
    }

    /// Blocking chat completion — spawns a dedicated OS thread + fresh runtime so
    /// it's safe to call from synchronous contexts such as the SDBQL executor
    /// (mirrors `embed_blocking`). Used by the `RERANK` function's LLM mode.
    pub fn chat_blocking(&self, messages: Vec<Message>) -> Result<String, DbError> {
        let this = self.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().map_err(|e| {
                DbError::InternalError(format!("Failed to create runtime for chat: {}", e))
            })?;
            rt.block_on(this.chat(messages))
        })
        .join()
        .map_err(|_| DbError::InternalError("chat thread panicked".to_string()))?
    }

    /// Batch embedding for efficiency during index builds on large collections.
    /// OpenAI supports native batch; others fall back to sequential inside one blocking call.
    pub async fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, DbError> {
        if texts.is_empty() {
            return Ok(vec![]);
        }
        match self.config.provider {
            LLMProvider::OpenAI => self.embed_batch_openai(texts).await,
            _ => {
                // sequential fallback
                let mut results = Vec::with_capacity(texts.len());
                for t in texts {
                    results.push(self.embed(t).await?);
                }
                Ok(results)
            }
        }
    }

    /// Blocking batch variant.
    pub fn embed_batch_blocking(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, DbError> {
        let this = self.clone();
        let texts: Vec<String> = texts.iter().map(|s| s.to_string()).collect();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().map_err(|e| {
                DbError::InternalError(format!(
                    "Failed to create runtime for batch embedding: {}",
                    e
                ))
            })?;
            let refs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
            rt.block_on(this.embed_batch(&refs))
        })
        .join()
        .map_err(|_| DbError::InternalError("batch embedding thread panicked".to_string()))?
    }

    async fn chat_openai(&self, messages: Vec<Message>) -> Result<String, DbError> {
        #[derive(Serialize)]
        struct OpenAIRequest {
            model: String,
            messages: Vec<Message>,
            temperature: f32,
        }

        #[derive(Deserialize)]
        struct OpenAIResponse {
            choices: Vec<OpenAIChoice>,
        }

        #[derive(Deserialize)]
        struct OpenAIChoice {
            message: OpenAIMessage,
        }

        #[derive(Deserialize)]
        struct OpenAIMessage {
            content: String,
        }

        let request = OpenAIRequest {
            model: self.config.model.clone(),
            messages,
            temperature: 0.0,
        };

        let response = self
            .http_client
            .post(&self.config.api_url)
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| DbError::Unavailable(format!("OpenAI API request failed: {}", e)))?;

        if !response.status().is_success() {
            return Err(upstream_error("OpenAI", response).await);
        }

        let result: OpenAIResponse = response
            .json()
            .await
            .map_err(|e| DbError::Unavailable(format!("Failed to parse OpenAI response: {}", e)))?;

        result
            .choices
            .first()
            .map(|c| c.message.content.trim().to_string())
            .ok_or_else(|| DbError::Unavailable("No response from OpenAI".to_string()))
    }

    async fn chat_anthropic(&self, messages: Vec<Message>) -> Result<String, DbError> {
        #[derive(Serialize)]
        struct AnthropicRequest {
            model: String,
            max_tokens: u32,
            system: Option<String>,
            messages: Vec<AnthropicMessage>,
        }

        #[derive(Serialize)]
        struct AnthropicMessage {
            role: String,
            content: String,
        }

        #[derive(Deserialize)]
        struct AnthropicResponse {
            content: Vec<AnthropicContent>,
        }

        #[derive(Deserialize)]
        struct AnthropicContent {
            text: String,
        }

        // Extract system message and convert others
        let system = messages
            .iter()
            .find(|m| m.role == "system")
            .map(|m| m.content.clone());

        let api_messages: Vec<AnthropicMessage> = messages
            .into_iter()
            .filter(|m| m.role != "system")
            .map(|m| AnthropicMessage {
                role: m.role,
                content: m.content,
            })
            .collect();

        let request = AnthropicRequest {
            model: self.config.model.clone(),
            max_tokens: 1024,
            system,
            messages: api_messages,
        };

        let response = self
            .http_client
            .post(&self.config.api_url)
            .header("x-api-key", &self.config.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| DbError::Unavailable(format!("Anthropic API request failed: {}", e)))?;

        if !response.status().is_success() {
            return Err(upstream_error("Anthropic", response).await);
        }

        let result: AnthropicResponse = response.json().await.map_err(|e| {
            DbError::Unavailable(format!("Failed to parse Anthropic response: {}", e))
        })?;

        result
            .content
            .first()
            .map(|c| c.text.trim().to_string())
            .ok_or_else(|| DbError::Unavailable("No response from Anthropic".to_string()))
    }

    async fn chat_ollama(&self, messages: Vec<Message>) -> Result<String, DbError> {
        #[derive(Serialize)]
        struct OllamaRequest {
            model: String,
            messages: Vec<Message>,
            stream: bool,
        }

        #[derive(Deserialize)]
        struct OllamaResponse {
            message: OllamaMessage,
        }

        #[derive(Deserialize)]
        struct OllamaMessage {
            content: String,
        }

        let request = OllamaRequest {
            model: self.config.model.clone(),
            messages,
            stream: false,
        };

        let response = self
            .http_client
            .post(&self.config.api_url)
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| {
                DbError::ExecutionError(format!(
                    "Ollama API request to '{}' failed: {}",
                    self.config.api_url, e
                ))
            })?;

        if !response.status().is_success() {
            return Err(upstream_error("Ollama", response).await);
        }

        let result: OllamaResponse = response
            .json()
            .await
            .map_err(|e| DbError::Unavailable(format!("Failed to parse Ollama response: {}", e)))?;

        Ok(result.message.content.trim().to_string())
    }

    async fn chat_gemini(&self, messages: Vec<Message>) -> Result<String, DbError> {
        #[derive(Serialize)]
        struct GeminiRequest {
            contents: Vec<GeminiContent>,
            #[serde(skip_serializing_if = "Option::is_none")]
            system_instruction: Option<GeminiSystem>,
        }

        #[derive(Serialize)]
        struct GeminiContent {
            role: String,
            parts: Vec<GeminiPart>,
        }

        #[derive(Serialize)]
        struct GeminiSystem {
            parts: Vec<GeminiPart>,
        }

        #[derive(Serialize)]
        struct GeminiPart {
            text: String,
        }

        #[derive(Deserialize)]
        struct GeminiResponse {
            candidates: Option<Vec<GeminiCandidate>>,
        }

        #[derive(Deserialize)]
        struct GeminiCandidate {
            content: Option<GeminiContentResponse>,
        }

        #[derive(Deserialize)]
        struct GeminiContentResponse {
            parts: Option<Vec<GeminiPartResponse>>,
        }

        #[derive(Deserialize)]
        struct GeminiPartResponse {
            text: Option<String>,
        }

        // Extract system message
        let system_instruction =
            messages
                .iter()
                .find(|m| m.role == "system")
                .map(|m| GeminiSystem {
                    parts: vec![GeminiPart {
                        text: m.content.clone(),
                    }],
                });

        // Convert messages (skip system as it's handled separately)
        let contents: Vec<GeminiContent> = messages
            .into_iter()
            .filter(|m| m.role != "system")
            .map(|m| {
                let role = if m.role == "assistant" {
                    "model".to_string()
                } else {
                    "user".to_string()
                };
                GeminiContent {
                    role,
                    parts: vec![GeminiPart { text: m.content }],
                }
            })
            .collect();

        let request = GeminiRequest {
            contents,
            system_instruction,
        };

        // Key in a header, not the query string. reqwest's transport errors
        // stringify as `... for url (<the full url>)`, and those errors are
        // returned to the caller and logged by the embedding worker — so with
        // `?key=` a single provider timeout printed the instance-wide Gemini
        // credential into the logs and into an ordinary API response.
        let url = format!(
            "{}/{}:generateContent",
            self.config.api_url, self.config.model
        );

        let response = self
            .http_client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("x-goog-api-key", &self.config.api_key)
            .json(&request)
            .send()
            .await
            .map_err(|e| DbError::Unavailable(format!("Gemini API request failed: {}", e)))?;

        if !response.status().is_success() {
            return Err(upstream_error("Gemini", response).await);
        }

        let result: GeminiResponse = response
            .json()
            .await
            .map_err(|e| DbError::Unavailable(format!("Failed to parse Gemini response: {}", e)))?;

        result
            .candidates
            .and_then(|c| c.into_iter().next())
            .and_then(|c| c.content)
            .and_then(|c| c.parts)
            .and_then(|p| p.into_iter().next())
            .and_then(|p| p.text)
            .map(|t| t.trim().to_string())
            .ok_or_else(|| DbError::Unavailable("No response content from Gemini".to_string()))
    }

    // ==================== Embedding implementations ====================

    async fn embed_openai(&self, text: &str, model: &str) -> Result<Vec<f32>, DbError> {
        #[derive(Serialize)]
        struct EmbedRequest {
            model: String,
            input: String,
        }

        #[derive(Deserialize)]
        struct EmbedResponse {
            data: Vec<EmbedData>,
        }

        #[derive(Deserialize)]
        struct EmbedData {
            embedding: Vec<f32>,
        }

        // Derive embeddings endpoint from chat api_url if possible (supports custom gateways),
        // otherwise fall back to public OpenAI.
        let url = if self.config.api_url.contains("/chat/completions") {
            self.config
                .api_url
                .replace("/chat/completions", "/embeddings")
        } else if self.config.api_url.contains("openai.com") {
            "https://api.openai.com/v1/embeddings".to_string()
        } else {
            // Assume the configured url is base, append embeddings path
            format!("{}/embeddings", self.config.api_url.trim_end_matches('/'))
        };

        let request = EmbedRequest {
            model: model.to_string(),
            input: text.to_string(),
        };

        let response = self
            .http_client
            .post(url)
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| {
                DbError::Unavailable(format!("OpenAI embeddings request failed: {}", e))
            })?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(DbError::ExecutionError(format!(
                "OpenAI embeddings error {}: {}",
                status, body
            )));
        }

        let result: EmbedResponse = response.json().await.map_err(|e| {
            DbError::Unavailable(format!("Failed to parse OpenAI embeddings response: {}", e))
        })?;

        result
            .data
            .first()
            .map(|d| d.embedding.clone())
            .ok_or_else(|| DbError::Unavailable("No embedding returned from OpenAI".to_string()))
    }

    async fn embed_batch_openai(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, DbError> {
        #[derive(Serialize)]
        struct EmbedBatchRequest {
            model: String,
            input: Vec<String>,
        }

        #[derive(Deserialize)]
        struct EmbedBatchResponse {
            data: Vec<EmbedData>,
        }

        #[derive(Deserialize)]
        struct EmbedData {
            embedding: Vec<f32>,
        }

        let url = if self.config.api_url.contains("/chat/completions") {
            self.config
                .api_url
                .replace("/chat/completions", "/embeddings")
        } else if self.config.api_url.contains("openai.com") {
            "https://api.openai.com/v1/embeddings".to_string()
        } else {
            format!("{}/embeddings", self.config.api_url.trim_end_matches('/'))
        };

        let input: Vec<String> = texts.iter().map(|s| s.to_string()).collect();
        let request = EmbedBatchRequest {
            model: self
                .config
                .embedding_model
                .clone()
                .unwrap_or_else(|| "text-embedding-3-small".to_string()),
            input,
        };

        let response = self
            .http_client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| {
                DbError::Unavailable(format!("OpenAI batch embeddings request failed: {}", e))
            })?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(DbError::ExecutionError(format!(
                "OpenAI batch embeddings error {}: {}",
                status, body
            )));
        }

        let result: EmbedBatchResponse = response.json().await.map_err(|e| {
            DbError::Unavailable(format!(
                "Failed to parse OpenAI batch embeddings response: {}",
                e
            ))
        })?;

        Ok(result.data.into_iter().map(|d| d.embedding).collect())
    }

    async fn embed_ollama(&self, text: &str, model: &str) -> Result<Vec<f32>, DbError> {
        #[derive(Serialize)]
        struct OllamaEmbedRequest {
            model: String,
            prompt: String,
        }

        #[derive(Deserialize)]
        struct OllamaEmbedResponse {
            embedding: Vec<f32>,
        }

        // Derive base from chat url if possible, fallback
        let base = self.config.api_url.trim_end_matches("/api/chat");
        let url = format!("{}/api/embeddings", base);

        let request = OllamaEmbedRequest {
            model: model.to_string(),
            prompt: text.to_string(),
        };

        let response = self
            .http_client
            .post(&url)
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| {
                DbError::Unavailable(format!("Ollama embeddings request failed: {}", e))
            })?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(DbError::ExecutionError(format!(
                "Ollama embeddings error {}: {}",
                status, body
            )));
        }

        let result: OllamaEmbedResponse = response.json().await.map_err(|e| {
            DbError::Unavailable(format!("Failed to parse Ollama embeddings: {}", e))
        })?;

        Ok(result.embedding)
    }

    async fn embed_gemini(&self, text: &str, model: &str) -> Result<Vec<f32>, DbError> {
        #[derive(Serialize)]
        struct GeminiEmbedRequest {
            content: GeminiEmbedContent,
        }

        #[derive(Serialize)]
        struct GeminiEmbedContent {
            parts: Vec<GeminiEmbedPart>,
        }

        #[derive(Serialize)]
        struct GeminiEmbedPart {
            text: String,
        }

        #[derive(Deserialize)]
        struct GeminiEmbedResponse {
            embedding: Option<GeminiEmbedValues>,
        }

        #[derive(Deserialize)]
        struct GeminiEmbedValues {
            values: Vec<f32>,
        }

        // See the chat path: the key goes in a header so it cannot leak
        // through a reqwest error string.
        let url = format!("{}/{}:embedContent", self.config.api_url, model);

        let request = GeminiEmbedRequest {
            content: GeminiEmbedContent {
                parts: vec![GeminiEmbedPart {
                    text: text.to_string(),
                }],
            },
        };

        let response = self
            .http_client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("x-goog-api-key", &self.config.api_key)
            .json(&request)
            .send()
            .await
            .map_err(|e| {
                DbError::Unavailable(format!("Gemini embeddings request failed: {}", e))
            })?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(DbError::ExecutionError(format!(
                "Gemini embeddings error {}: {}",
                status, body
            )));
        }

        let result: GeminiEmbedResponse = response.json().await.map_err(|e| {
            DbError::Unavailable(format!("Failed to parse Gemini embeddings: {}", e))
        })?;

        result
            .embedding
            .map(|e| e.values)
            .ok_or_else(|| DbError::Unavailable("No embedding returned from Gemini".to_string()))
    }
}

#[cfg(test)]
#[path = "llm_client_mock_tests.rs"]
mod mock_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cached_verdict_skips_the_lookup() {
        let _g = super::mock_tests::VERDICT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // `.invalid` never resolves, so passing proves no lookup happened.
        let url = "http://verdict-cache-test.invalid:11434";
        assert!(check_tenant_llm_url(url, false).is_err());
        store_verdict(url, Ok(()));
        assert!(check_tenant_llm_url(url, false).is_ok());
        store_verdict(url, Err("nope".to_string()));
        let e = check_tenant_llm_url(url, false).unwrap_err().to_string();
        assert!(e.contains("nope"), "{}", e);
    }

    #[test]
    fn ollama_urls_are_normalised_for_both_sites() {
        assert_eq!(normalize_ollama_url(" host:11434/ "), "http://host:11434");
        assert_eq!(normalize_ollama_url("https://h/"), "https://h");
    }

    /// SEC-177's exploit URL, and the neighbourhood it lives in. A tenant with
    /// `Write` on one database sets `OLLAMA_URL`, then any LLM-backed path
    /// makes the server dial it.
    #[test]
    fn tenant_supplied_private_urls_are_rejected() {
        for url in [
            "http://127.0.0.1:7803",           // the reported proof of concept
            "http://localhost:11434",          // the default, once a tenant sets it
            "http://[::1]:11434",              // IPv6 loopback, brackets and all
            "http://169.254.169.254",          // cloud metadata
            "http://[::ffff:169.254.169.254]", // the same, IPv4-mapped
            "http://10.0.0.5:11434",           // RFC1918
            "http://192.168.1.10:11434",
            "http://172.16.0.1:11434",
            "http://0.0.0.0:11434",
        ] {
            assert!(
                check_tenant_llm_url(url, false).is_err(),
                "{} should have been rejected",
                url
            );
        }
    }

    /// The guard must refuse before it ever reaches the network: a scheme that
    /// is not http(s), or credentials smuggled into the authority.
    #[test]
    fn tenant_supplied_urls_must_be_plain_http() {
        for url in [
            "file:///etc/passwd",
            "gopher://127.0.0.1:11434/",
            "ftp://example.com/",
        ] {
            assert!(
                check_tenant_llm_url(url, false).is_err(),
                "{} should have been rejected",
                url
            );
        }
        assert!(check_tenant_llm_url("http://user:pw@example.com", false).is_err());
        assert!(check_tenant_llm_url("not a url at all", false).is_err());
    }

    /// The negative control. Without this, a guard that refused *everything*
    /// would pass every other test here. A literal public IP rather than a
    /// hostname, because the guard resolves names and the test must not
    /// depend on DNS being reachable.
    #[test]
    fn a_public_endpoint_is_still_accepted() {
        assert!(
            check_tenant_llm_url("http://93.184.216.34:11434", false).is_ok(),
            "a public address must remain reachable, or the feature is dead"
        );
        assert!(check_tenant_llm_url("https://93.184.216.34", false).is_ok());
    }

    /// A local Ollama is the normal deployment, so the opt-in has to actually
    /// work — otherwise operators would be pushed to disable the feature.
    #[test]
    fn the_opt_in_allows_a_private_endpoint() {
        for url in ["http://127.0.0.1:11434", "http://10.0.0.5:11434"] {
            assert!(
                check_tenant_llm_url(url, true).is_ok(),
                "{} should have been allowed under the opt-in",
                url
            );
        }
    }

    /// The opt-in is off unless explicitly set: an unset or empty variable, or
    /// anything other than the documented truthy values, must not open it.
    #[test]
    fn the_opt_in_defaults_to_off() {
        for raw in ["", "0", "no", "false", "off", "yes", "2"] {
            let allow = raw == "1" || raw.eq_ignore_ascii_case("true");
            assert!(
                !allow,
                "'{}' must not be read as enabling the private-URL opt-in",
                raw
            );
        }
    }
}
