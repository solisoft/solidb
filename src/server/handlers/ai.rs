//! Generic LLM content generation endpoint.

use axum::{extract::Path, extract::State, response::Json, Extension};
use serde::Deserialize;

use crate::error::DbError;
use crate::server::auth::Claims;
use crate::server::handlers::AppState;

/// Request for generic content generation
#[derive(Debug, Deserialize)]
pub struct GenerateContentRequest {
    /// The user prompt
    pub prompt: String,
    /// Optional system prompt
    pub system: Option<String>,
    /// LLM provider to use
    pub provider: Option<String>,
}

/// Response for content generation
#[derive(Debug, serde::Serialize)]
pub struct GenerateContentResponse {
    pub content: String,
    pub provider: String,
}

/// POST /_api/database/{db}/ai/generate - Generate content using LLM
///
/// Simple endpoint for generic content generation without any domain-specific prompts.
/// Uses the same _env credentials as NL queries.
pub async fn generate_content_handler(
    State(state): State<AppState>,
    Path(db_name): Path<String>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<GenerateContentRequest>,
) -> Result<Json<GenerateContentResponse>, DbError> {
    use crate::server::llm_client::{LLMClient, Message};

    let client =
        LLMClient::from_storage(&state.storage, &db_name, request.provider.as_deref(), None)?;
    let provider_name = format!("{:?}", client.provider()).to_lowercase();

    // Semantic response cache (opt-in via SEMANTIC_CACHE_ENABLED). Best-effort: any
    // failure in the embed/lookup path just falls through to a normal LLM call.
    let cache = crate::storage::semantic_query_cache::semantic_cache();
    let mut cache_emb: Option<Vec<f32>> = None;
    if cache.enabled() {
        // Key on system + prompt so a different system prompt can't collide.
        let cache_text = match &request.system {
            Some(s) => format!("{}\n{}", s, request.prompt),
            None => request.prompt.clone(),
        };
        // The embedding provider may differ from the chat provider (e.g. Anthropic
        // cannot embed); default to OpenAI, overridable via SEMANTIC_CACHE_PROVIDER.
        let embed_provider = std::env::var("SEMANTIC_CACHE_PROVIDER").ok();
        if let Ok(embed_client) = LLMClient::from_storage(
            &state.storage,
            &db_name,
            embed_provider.as_deref().or(Some("openai")),
            None,
        ) {
            if let Ok(emb) = embed_client.embed(&cache_text).await {
                if let Some(hit) = cache.get(&db_name, &claims.sub, &emb) {
                    if let Some(content) = hit.as_str() {
                        return Ok(Json(GenerateContentResponse {
                            content: content.to_string(),
                            provider: provider_name,
                        }));
                    }
                }
                cache_emb = Some(emb);
            }
        }
    }

    let mut messages = Vec::new();

    // Add system message if provided
    if let Some(system) = &request.system {
        messages.push(Message::system(system));
    }

    // Add user prompt
    messages.push(Message::user(&request.prompt));

    let content = client.chat(messages).await?;

    // Populate the semantic cache for future similar prompts.
    if let Some(emb) = cache_emb {
        cache.put(
            &db_name,
            &claims.sub,
            emb,
            serde_json::Value::String(content.clone()),
        );
    }

    Ok(Json(GenerateContentResponse {
        content,
        provider: provider_name,
    }))
}
