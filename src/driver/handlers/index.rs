use crate::driver::protocol::{DriverError, Response};
use crate::driver::DriverHandler;
use crate::storage::{VectorIndexConfig, VectorMetric};

// ==================== Configuration Structs ====================

/// Configuration for geo_near query
pub struct GeoNearConfig {
    pub collection: String,
    pub field: String,
    pub latitude: f64,
    pub longitude: f64,
    pub radius: Option<f64>,
    pub limit: Option<i32>,
}

/// Configuration for creating a vector index
pub struct VectorIndexCreateConfig {
    pub collection: String,
    pub name: String,
    pub field: String,
    pub dimensions: i32,
    pub metric: Option<String>,
    pub ef_construction: Option<i32>,
    pub m: Option<i32>,
}

// ==================== Standard Index Operations ====================

/// Build a persistent index on an already-resolved collection. Synchronous;
/// the dispatcher runs it on the blocking pool.
pub fn create_persistent_index(
    coll: &crate::storage::Collection,
    name: String,
    fields: Vec<String>,
    unique: bool,
) -> Response {
    let index_type = crate::storage::IndexType::Persistent;
    match coll.create_index(name, fields, index_type, unique) {
        Ok(stats) => Response::ok(serde_json::to_value(stats).unwrap_or_default()),
        Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
    }
}

/// Off the runtime: a drop waits for the queries reading the index.
async fn off_the_runtime(drop: impl FnOnce() -> Response + Send + 'static) -> Response {
    tokio::task::spawn_blocking(drop).await.unwrap_or_else(|e| {
        Response::error(DriverError::DatabaseError(format!("Task join error: {e}")))
    })
}

pub async fn handle_delete_index(
    handler: &DriverHandler,
    database: String,
    collection: String,
    name: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => {
            off_the_runtime(move || {
                // Try dropping as standard index first. An index a foreign key
                // stands on is there and refused: say so, not "not found".
                match coll.drop_index(&name) {
                    Ok(()) => return Response::ok_empty(),
                    Err(e @ crate::error::DbError::ConflictError(_)) => {
                        return Response::error(DriverError::DatabaseError(e.to_string()))
                    }
                    Err(_) => {}
                }
                // Try dropping as fulltext index
                if coll.drop_fulltext_index(&name).is_ok() {
                    return Response::ok_empty();
                }
                // Try dropping as geo index
                if coll.drop_geo_index(&name).is_ok() {
                    return Response::ok_empty();
                }
                // Try dropping as TTL index
                if coll.drop_ttl_index(&name).is_ok() {
                    return Response::ok_empty();
                }
                Response::error(DriverError::DatabaseError(format!(
                    "Index '{}' not found",
                    name
                )))
            })
            .await
        }
        Err(e) => Response::error(e),
    }
}

pub fn handle_list_indexes(
    handler: &DriverHandler,
    database: String,
    collection: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => {
            let indexes = coll.list_indexes();
            Response::ok(serde_json::to_value(indexes).unwrap_or_default())
        }
        Err(e) => Response::error(e),
    }
}

// ==================== Foreign Keys ====================

/// A foreign key to declare or check, from a command's fields.
pub fn foreign_key_spec(
    field: String,
    references: String,
    on_delete: Option<String>,
    by: Option<String>,
    name: Option<String>,
) -> Result<crate::storage::collection::references::ForeignKeySpec, DriverError> {
    // The names the HTTP endpoint takes, read the same way.
    let word = |value: Option<String>| value.map(serde_json::Value::String);
    let mut spec = serde_json::Map::new();
    spec.insert("field".to_string(), serde_json::Value::String(field));
    spec.insert(
        "references".to_string(),
        serde_json::Value::String(references),
    );
    for (key, value) in [
        ("on_delete", word(on_delete)),
        ("by", word(by)),
        ("name", word(name)),
    ] {
        if let Some(value) = value {
            spec.insert(key.to_string(), value);
        }
    }
    serde_json::from_value(serde_json::Value::Object(spec))
        .map_err(|e| DriverError::InvalidCommand(format!("Invalid foreign key: {}", e)))
}

pub fn handle_list_foreign_keys(
    handler: &DriverHandler,
    database: String,
    collection: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => Response::ok(serde_json::json!({
            "collection": collection,
            "foreign_keys": coll.foreign_keys(),
            "referenced_by": coll.referenced_by(),
        })),
        Err(e) => Response::error(e),
    }
}

pub fn handle_delete_foreign_key(
    handler: &DriverHandler,
    database: String,
    collection: String,
    name: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => match coll.drop_foreign_key(&name) {
            Ok(()) => {
                handler.log_replication(
                    &database,
                    &collection,
                    crate::sync::protocol::Operation::DropForeignKey,
                    &name,
                    None,
                );
                Response::ok_empty()
            }
            Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
        },
        Err(e) => Response::error(e),
    }
}

pub fn handle_rebuild_indexes(
    handler: &DriverHandler,
    database: String,
    collection: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => match coll.rebuild_all_indexes() {
            Ok(stats) => Response::ok(serde_json::to_value(stats).unwrap_or_default()),
            Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
        },
        Err(e) => Response::error(e),
    }
}

// ==================== Geo Index Operations ====================

pub fn handle_create_geo_index(
    handler: &DriverHandler,
    database: String,
    collection: String,
    name: String,
    field: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => match coll.create_geo_index(name, field) {
            Ok(_) => Response::ok_empty(),
            Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
        },
        Err(e) => Response::error(e),
    }
}

pub fn handle_list_geo_indexes(
    handler: &DriverHandler,
    database: String,
    collection: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => {
            let indexes = coll.list_geo_indexes();
            Response::ok(serde_json::to_value(indexes).unwrap_or_default())
        }
        Err(e) => Response::error(e),
    }
}

pub async fn handle_delete_geo_index(
    handler: &DriverHandler,
    database: String,
    collection: String,
    name: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => {
            off_the_runtime(move || match coll.drop_geo_index(&name) {
                Ok(_) => Response::ok_empty(),
                Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
            })
            .await
        }
        Err(e) => Response::error(e),
    }
}

pub fn handle_geo_near(
    handler: &DriverHandler,
    database: String,
    config: GeoNearConfig,
) -> Response {
    match handler.get_collection(&database, &config.collection) {
        Ok(coll) => {
            let limit_val = config.limit.map(|l| l.max(0) as usize).unwrap_or(10);

            let results_opt = if let Some(r) = config.radius {
                coll.geo_within(&config.field, config.latitude, config.longitude, r)
                    .map(|mut res| {
                        // `geo_within` answers in index order: the nearest
                        // first, or the limit keeps arbitrary ones.
                        res.sort_by(|a, b| a.1.total_cmp(&b.1));
                        res.truncate(limit_val);
                        res
                    })
            } else {
                coll.geo_near(&config.field, config.latitude, config.longitude, limit_val)
            };

            match results_opt {
                Some(results) => Response::ok(serde_json::json!(results)),
                None => Response::error(DriverError::DatabaseError(
                    "Geo index not found".to_string(),
                )),
            }
        }
        Err(e) => Response::error(e),
    }
}

/// Most vertices a polygon may carry; the ring is tested against every
/// indexed point, so its size is client-controlled work.
const GEO_POLYGON_MAX_VERTICES: usize = 10_000;

pub fn handle_geo_within(
    handler: &DriverHandler,
    database: String,
    collection: String,
    field: String,
    polygon: Vec<(f64, f64)>,
) -> Response {
    if polygon.len() > GEO_POLYGON_MAX_VERTICES {
        return Response::error(DriverError::InvalidCommand(format!(
            "polygon has {} vertices; the limit is {}",
            polygon.len(),
            GEO_POLYGON_MAX_VERTICES
        )));
    }
    if polygon
        .iter()
        .any(|(a, b)| !a.is_finite() || !b.is_finite())
    {
        return Response::error(DriverError::InvalidCommand(
            "polygon coordinates must be finite".to_string(),
        ));
    }
    match handler.get_collection(&database, &collection) {
        Ok(coll) => match coll.geo_within_polygon(&field, &polygon) {
            Some(docs) => Response::ok(serde_json::json!(docs
                .into_iter()
                .map(|d| d.to_value())
                .collect::<Vec<_>>())),
            None => Response::error(DriverError::DatabaseError(
                "Geo index not found".to_string(),
            )),
        },
        Err(e) => Response::error(e),
    }
}

// ==================== Vector Index Operations ====================

pub fn handle_create_vector_index(
    handler: &DriverHandler,
    database: String,
    config: VectorIndexCreateConfig,
) -> Response {
    match handler.get_collection(&database, &config.collection) {
        Ok(coll) => {
            let mut idx_config =
                VectorIndexConfig::new(config.name, config.field, config.dimensions as usize);

            if let Some(m_str) = config.metric {
                if let Ok(val) =
                    serde_json::from_value::<VectorMetric>(serde_json::Value::String(m_str))
                {
                    idx_config = idx_config.with_metric(val);
                }
            }

            if let Some(ef) = config.ef_construction {
                idx_config = idx_config.with_ef_construction(ef as usize);
            }

            if let Some(m_val) = config.m {
                idx_config = idx_config.with_m(m_val as usize);
            }

            match coll.create_vector_index(idx_config) {
                Ok(_) => Response::ok_empty(),
                Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
            }
        }
        Err(e) => Response::error(e),
    }
}

pub fn handle_list_vector_indexes(
    handler: &DriverHandler,
    database: String,
    collection: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => {
            let indexes = coll.list_vector_indexes();
            Response::ok(serde_json::to_value(indexes).unwrap_or_default())
        }
        Err(e) => Response::error(e),
    }
}

pub fn handle_delete_vector_index(
    handler: &DriverHandler,
    database: String,
    collection: String,
    name: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => match coll.drop_vector_index(&name) {
            Ok(_) => Response::ok_empty(),
            Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
        },
        Err(e) => Response::error(e),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn handle_hybrid_search(
    handler: &DriverHandler,
    database: String,
    collection: String,
    vector: Vec<f32>,
    text_query: String,
    vector_index: String,
    fulltext_field: String,
    vector_weight: Option<f32>,
    text_weight: Option<f32>,
    limit: Option<u32>,
    fusion: Option<String>,
) -> Response {
    use crate::storage::{FusionMethod, HybridSearchOptions};

    let fusion = match fusion.as_deref() {
        None => FusionMethod::default(),
        Some(s) => match FusionMethod::parse(s) {
            Some(f) => f,
            None => {
                return Response::error(DriverError::InvalidCommand(format!(
                    "Invalid fusion method '{}': expected \"weighted\" or \"rrf\"",
                    s
                )))
            }
        },
    };
    let defaults = HybridSearchOptions::default();
    let opts = HybridSearchOptions {
        vector_weight: vector_weight.unwrap_or(defaults.vector_weight),
        text_weight: text_weight.unwrap_or(defaults.text_weight),
        limit: limit.map(|l| l as usize).unwrap_or(defaults.limit),
        fusion,
    };

    match handler.get_collection(&database, &collection) {
        Ok(coll) => {
            match coll.hybrid_search(&vector_index, &fulltext_field, &vector, &text_query, &opts) {
                Ok(results) => Response::ok(serde_json::json!(results)),
                Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
            }
        }
        Err(e) => Response::error(e),
    }
}

/// Candidates fetched per requested row when a metadata filter is applied.
const VECTOR_FILTER_OVERFETCH: usize = 4;

pub struct VectorSearchConfig {
    pub collection: String,
    pub index_name: String,
    pub vector: Vec<f32>,
    pub limit: Option<i32>,
    pub ef_search: Option<i32>,
    pub filter: Option<String>,
}

pub fn handle_vector_search(
    handler: &DriverHandler,
    database: String,
    cfg: VectorSearchConfig,
) -> Response {
    let VectorSearchConfig {
        collection,
        index_name,
        vector,
        limit,
        ef_search,
        filter,
    } = cfg;
    // `filter` is a JSON object of `field -> value` equalities.
    let filter = match filter.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
        None => None,
        Some(f) => match serde_json::from_str::<serde_json::Value>(f) {
            Ok(serde_json::Value::Object(m)) => Some(m),
            _ => {
                return Response::error(DriverError::InvalidCommand(
                    "vector search filter must be a JSON object of field -> value".to_string(),
                ))
            }
        },
    };
    match handler.get_collection(&database, &collection) {
        Ok(coll) => {
            if let Some(filter) = filter {
                let k = limit.map(|l| l.max(0) as usize).unwrap_or(10);
                return match coll.vector_search_filtered(
                    &index_name,
                    &vector,
                    k,
                    VECTOR_FILTER_OVERFETCH,
                    ef_search.map(|v| v.max(0) as usize),
                    &filter,
                ) {
                    Ok(rows) => Response::ok(serde_json::json!(rows
                        .into_iter()
                        .map(|(doc, score)| {
                            serde_json::json!({
                                "doc_key": doc.get("_key").cloned().unwrap_or_default(),
                                "score": score,
                                "document": doc,
                            })
                        })
                        .collect::<Vec<_>>())),
                    Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
                };
            }
            match coll.vector_search(
                &index_name,
                &vector,
                limit.map(|l| l.max(0) as usize).unwrap_or(10),
                ef_search.map(|v| v.max(0) as usize),
            ) {
                Ok(results) => Response::ok(serde_json::json!(results)),
                Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
            }
        }
        Err(e) => Response::error(e),
    }
}

pub fn handle_quantize_vector_index(
    handler: &DriverHandler,
    database: String,
    collection: String,
    index_name: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => match coll.quantize_vector_index(
            &index_name,
            crate::storage::index::VectorQuantization::Scalar,
        ) {
            Ok(_) => Response::ok_empty(),
            Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
        },
        Err(e) => Response::error(e),
    }
}

pub fn handle_dequantize_vector_index(
    handler: &DriverHandler,
    database: String,
    collection: String,
    index_name: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => match coll.dequantize_vector_index(&index_name) {
            Ok(_) => Response::ok_empty(),
            Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
        },
        Err(e) => Response::error(e),
    }
}

// ==================== TTL Index Operations ====================

pub fn handle_create_ttl_index(
    handler: &DriverHandler,
    database: String,
    collection: String,
    name: String,
    field: String,
    expire_after_seconds: i64,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => match coll.create_ttl_index(name, field, expire_after_seconds as u64) {
            Ok(_) => Response::ok_empty(),
            Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
        },
        Err(e) => Response::error(e),
    }
}

pub fn handle_list_ttl_indexes(
    handler: &DriverHandler,
    database: String,
    collection: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => {
            let indexes = coll.list_ttl_indexes();
            Response::ok(serde_json::to_value(indexes).unwrap_or_default())
        }
        Err(e) => Response::error(e),
    }
}

pub fn handle_delete_ttl_index(
    handler: &DriverHandler,
    database: String,
    collection: String,
    name: String,
) -> Response {
    match handler.get_collection(&database, &collection) {
        Ok(coll) => match coll.drop_ttl_index(&name) {
            Ok(_) => Response::ok_empty(),
            Err(e) => Response::error(DriverError::DatabaseError(e.to_string())),
        },
        Err(e) => Response::error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::StorageEngine;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn vector_search_filter_selects_matching_rows() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
        engine.create_database("d".to_string()).unwrap();
        let db = engine.get_database("d").unwrap();
        db.create_collection("c".to_string(), None).unwrap();
        let coll = db.get_collection("c").unwrap();
        coll.create_vector_index(VectorIndexConfig::new(
            "v".to_string(),
            "emb".to_string(),
            2,
        ))
        .unwrap();
        for i in 0..20 {
            let kind = if i % 2 == 0 { "a" } else { "b" };
            coll.insert(
                json!({"_key": format!("k{i}"), "kind": kind, "emb": [1.0, i as f32 * 0.01]}),
            )
            .unwrap();
        }
        let h = DriverHandler::new(engine, None);

        let run = |filter: Option<&str>| {
            handle_vector_search(
                &h,
                "d".into(),
                VectorSearchConfig {
                    collection: "c".into(),
                    index_name: "v".into(),
                    vector: vec![1.0, 0.0],
                    limit: Some(5),
                    ef_search: None,
                    filter: filter.map(String::from),
                },
            )
        };
        let rows = |r: Response| match r {
            Response::Ok { data: Some(d), .. } => d.as_array().unwrap().clone(),
            other => panic!("{:?}", other),
        };
        let filtered = rows(run(Some(r#"{"kind":"b"}"#)));
        assert_eq!(filtered.len(), 5);
        assert!(filtered.iter().all(|r| r["document"]["kind"] == "b"));
        assert_eq!(rows(run(None)).len(), 5);
        assert!(matches!(run(Some("[1]")), Response::Error { .. }));
    }

    #[test]
    fn quantize_shrinks_the_index_and_dequantize_restores_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
        engine.create_database("d".to_string()).unwrap();
        let db = engine.get_database("d").unwrap();
        db.create_collection("c".to_string(), None).unwrap();
        let coll = db.get_collection("c").unwrap();
        coll.create_vector_index(VectorIndexConfig::new("v".into(), "emb".into(), 4))
            .unwrap();
        for i in 0..10 {
            coll.insert(json!({"emb": [1.0, i as f32, 0.5, 0.25]}))
                .unwrap();
        }
        let stats = coll
            .quantize_vector_index("v", crate::storage::index::VectorQuantization::Scalar)
            .unwrap();
        assert_eq!(stats.vectors_quantized, 10);
        assert_eq!(stats.original_size, 4 * stats.compressed_size);
        assert!(coll.get_vector_index("v").unwrap().is_quantized());
        assert_eq!(
            coll.vector_search("v", &[1.0, 3.0, 0.5, 0.25], 3, None)
                .unwrap()
                .len(),
            3
        );
        coll.dequantize_vector_index("v").unwrap();
        assert!(!coll.get_vector_index("v").unwrap().is_quantized());
    }

    #[test]
    fn geo_within_returns_points_inside_the_polygon() {
        let tmp = tempfile::TempDir::new().unwrap();
        let engine = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
        engine.create_database("d".to_string()).unwrap();
        let db = engine.get_database("d").unwrap();
        db.create_collection("c".to_string(), None).unwrap();
        let coll = db.get_collection("c").unwrap();
        coll.create_geo_index("g".to_string(), "loc".to_string())
            .unwrap();
        for (k, lat, lon) in [("in", 1.0, 1.0), ("out", 5.0, 5.0), ("edge_out", -1.0, 1.0)] {
            coll.insert(json!({"_key": k, "loc": {"lat": lat, "lon": lon}}))
                .unwrap();
        }
        let h = DriverHandler::new(engine, None);
        let square = vec![(0.0, 0.0), (0.0, 2.0), (2.0, 2.0), (2.0, 0.0)];
        let r = handle_geo_within(&h, "d".into(), "c".into(), "loc".into(), square);
        match r {
            Response::Ok { data: Some(d), .. } => {
                let keys: Vec<_> = d
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|x| x["_key"].clone())
                    .collect();
                assert_eq!(keys, vec![json!("in")]);
            }
            other => panic!("{:?}", other),
        }
        let r = handle_geo_within(&h, "d".into(), "c".into(), "nope".into(), vec![]);
        assert!(matches!(r, Response::Error { .. }));
    }
}
