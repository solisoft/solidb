use super::system::AppState;
use crate::error::DbError;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::Json,
};
use serde::{Deserialize, Serialize};

fn default_validation_mode() -> String {
    "off".to_string()
}

/// Schema management request
#[derive(Debug, Deserialize)]
pub struct SetSchemaRequest {
    /// JSON Schema document
    pub schema: serde_json::Value,
    /// Validation mode: "off", "strict", or "lenient"
    #[serde(rename = "validationMode", default = "default_validation_mode")]
    pub validation_mode: String,
}

/// Schema response
#[derive(Debug, Serialize)]
pub struct SchemaResponse {
    pub schema: Option<serde_json::Value>,
    #[serde(rename = "validationMode")]
    pub validation_mode: String,
    pub collection: String,
}

// ==================== Schema Handlers ====================

/// Set or update JSON schema for a collection
pub async fn set_collection_schema(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
    Json(req): Json<SetSchemaRequest>,
) -> Result<Json<SchemaResponse>, DbError> {
    let database = state.storage.get_database(&db_name)?;
    let collection = database.get_collection(&coll_name)?;

    let validation_mode = validation_mode(&req.validation_mode)?;

    // Set schema
    let schema_clone = req.schema.clone();
    let schema = crate::storage::schema::CollectionSchema::new(
        "default".to_string(),
        req.schema,
        validation_mode,
    );
    crate::sync::validation::set_schema(
        &collection,
        state.replication_log.as_deref(),
        &db_name,
        &coll_name,
        Some(schema),
    )?;

    Ok(Json(SchemaResponse {
        schema: Some(schema_clone),
        validation_mode: req.validation_mode.clone(),
        collection: coll_name,
    }))
}

/// Get JSON schema for a collection
pub async fn get_collection_schema(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
) -> Result<Json<SchemaResponse>, DbError> {
    let database = state.storage.get_database(&db_name)?;
    let collection = database.get_collection(&coll_name)?;

    let schema = collection.get_json_schema();
    let (schema_value, validation_mode) = if let Some(s) = schema {
        let mode_str = match s.validation_mode {
            crate::storage::schema::SchemaValidationMode::Strict => "strict".to_string(),
            crate::storage::schema::SchemaValidationMode::Lenient => "lenient".to_string(),
            crate::storage::schema::SchemaValidationMode::Off => "off".to_string(),
        };
        (Some(s.schema.clone()), mode_str)
    } else {
        (None, "off".to_string())
    };

    Ok(Json(SchemaResponse {
        schema: schema_value,
        validation_mode,
        collection: coll_name,
    }))
}

// ==================== Field rules ====================

/// The field rules of a collection, or those to declare.
#[derive(Debug, Serialize, Deserialize)]
pub struct FieldRulesBody {
    pub rules: Vec<crate::storage::field_rules::FieldRule>,
}

/// The field rules of a collection.
pub async fn get_field_rules(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
) -> Result<Json<FieldRulesBody>, DbError> {
    let collection = state
        .storage
        .get_database(&db_name)?
        .get_collection(&coll_name)?;
    Ok(Json(FieldRulesBody {
        rules: collection.field_rules().as_ref().clone(),
    }))
}

/// Declare the field rules of a collection, in place of those it had.
pub async fn set_field_rules(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
    Json(body): Json<FieldRulesBody>,
) -> Result<Json<FieldRulesBody>, DbError> {
    let collection = state
        .storage
        .get_database(&db_name)?
        .get_collection(&coll_name)?;
    let rules = crate::sync::validation::set_field_rules(
        &collection,
        state.replication_log.as_deref(),
        &db_name,
        &coll_name,
        body.rules,
    )?;
    Ok(Json(FieldRulesBody {
        rules: rules.as_ref().clone(),
    }))
}

/// Remove the field rules of a collection.
pub async fn delete_field_rules(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
) -> Result<StatusCode, DbError> {
    let collection = state
        .storage
        .get_database(&db_name)?
        .get_collection(&coll_name)?;
    crate::sync::validation::set_field_rules(
        &collection,
        state.replication_log.as_deref(),
        &db_name,
        &coll_name,
        Vec::new(),
    )?;
    Ok(StatusCode::NO_CONTENT)
}

/// Remove JSON schema from a collection
pub async fn delete_collection_schema(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
) -> Result<StatusCode, DbError> {
    let database = state.storage.get_database(&db_name)?;
    let collection = database.get_collection(&coll_name)?;

    crate::sync::validation::set_schema(
        &collection,
        state.replication_log.as_deref(),
        &db_name,
        &coll_name,
        None,
    )?;

    Ok(StatusCode::NO_CONTENT)
}

pub(crate) fn validation_mode(
    raw: &str,
) -> Result<crate::storage::schema::SchemaValidationMode, DbError> {
    use crate::storage::schema::SchemaValidationMode as Mode;
    match raw.to_ascii_lowercase().as_str() {
        "strict" => Ok(Mode::Strict),
        "lenient" => Ok(Mode::Lenient),
        "off" => Ok(Mode::Off),
        _ => Err(DbError::BadRequest(
            "validationMode must be strict, lenient or off".into(),
        )),
    }
}
