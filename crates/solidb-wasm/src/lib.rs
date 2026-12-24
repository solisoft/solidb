//! Embedded in-memory SoliDB running in the browser via WebAssembly.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use solidb_sdbql::QueryExecutor;
use solidb_storage::storage::index::{IndexType, VectorIndexConfig};
use solidb_storage::StorageEngine;
use wasm_bindgen::prelude::*;

fn parse_index_type(s: &str) -> Result<IndexType, JsValue> {
    match s.to_ascii_lowercase().as_str() {
        "hash" => Ok(IndexType::Hash),
        "persistent" | "btree" => Ok(IndexType::Persistent),
        "trigram" => Ok(IndexType::Trigram),
        "multikey" => Ok(IndexType::Multikey),
        "nonempty" | "non_empty" => Ok(IndexType::NonEmpty),
        "bloom" => Ok(IndexType::Bloom),
        "cuckoo" => Ok(IndexType::Cuckoo),
        other => Err(JsValue::from_str(&format!(
            "Unsupported index_type '{other}' (use hash, persistent, trigram, multikey, nonempty, bloom, cuckoo)"
        ))),
    }
}

#[wasm_bindgen]
pub struct SoliDb {
    storage: Arc<StorageEngine>,
}

fn to_js_err(e: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&e.to_string())
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console)]
    fn error(s: &str);
}

fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            error(&format!("[solidb-wasm panic] {info}"));
        }));
    });
}

#[wasm_bindgen]
impl SoliDb {
    /// Create a fresh in-memory SoliDB instance with a `_system` database.
    #[wasm_bindgen(constructor)]
    pub fn new() -> Result<SoliDb, JsValue> {
        install_panic_hook();
        let storage = StorageEngine::new("/wasm-memory").map_err(to_js_err)?;
        Ok(Self {
            storage: Arc::new(storage),
        })
    }

    /// Create a database.
    pub fn create_database(&self, name: &str) -> Result<(), JsValue> {
        self.storage
            .create_database(name.to_string())
            .map_err(to_js_err)
    }

    /// Drop a database by name.
    pub fn drop_database(&self, name: &str) -> Result<(), JsValue> {
        self.storage.delete_database(name).map_err(to_js_err)
    }

    /// List all databases as a JSON array string.
    pub fn list_databases(&self) -> Result<String, JsValue> {
        serde_json::to_string(&self.storage.list_databases()).map_err(to_js_err)
    }

    /// Create a collection (`kind`: `"document"`, `"edge"`, `"timeseries"`, or omitted).
    pub fn create_collection(
        &self,
        db: &str,
        name: &str,
        kind: Option<String>,
    ) -> Result<(), JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        database
            .create_collection(name.to_string(), kind)
            .map_err(to_js_err)
    }

    /// List collections in `db` as a JSON array string.
    pub fn list_collections(&self, db: &str) -> Result<String, JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        serde_json::to_string(&database.list_collections()).map_err(to_js_err)
    }

    /// Insert a JSON document string into `db.collection`. Returns the stored document JSON.
    pub fn insert(&self, db: &str, collection: &str, doc_json: &str) -> Result<String, JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let coll = database.get_collection(collection).map_err(to_js_err)?;
        let value: Value = serde_json::from_str(doc_json).map_err(to_js_err)?;
        let (_, stored) = coll.insert_value(value).map_err(to_js_err)?;
        serde_json::to_string(&stored).map_err(to_js_err)
    }

    /// Get a document by `_key` as JSON (or `null` if not found).
    pub fn get(&self, db: &str, collection: &str, key: &str) -> Result<String, JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let coll = database.get_collection(collection).map_err(to_js_err)?;
        match coll.get(key) {
            Ok(doc) => serde_json::to_string(&doc.to_value()).map_err(to_js_err),
            Err(solidb_types::DbError::DocumentNotFound(_)) => Ok("null".to_string()),
            Err(e) => Err(to_js_err(e)),
        }
    }

    /// Delete a document by `_key`.
    pub fn delete(&self, db: &str, collection: &str, key: &str) -> Result<(), JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let coll = database.get_collection(collection).map_err(to_js_err)?;
        coll.delete(key).map_err(to_js_err)
    }

    /// Update a document by `_key` (merges `patch_json` into the existing document).
    /// Returns the updated document JSON.
    pub fn update(
        &self,
        db: &str,
        collection: &str,
        key: &str,
        patch_json: &str,
    ) -> Result<String, JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let coll = database.get_collection(collection).map_err(to_js_err)?;
        let patch: Value = serde_json::from_str(patch_json).map_err(to_js_err)?;
        let doc = coll.update(key, patch).map_err(to_js_err)?;
        serde_json::to_string(&doc.to_value()).map_err(to_js_err)
    }

    /// Return the document count in `db.collection` without executing a query.
    pub fn count(&self, db: &str, collection: &str) -> Result<usize, JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let coll = database.get_collection(collection).map_err(to_js_err)?;
        Ok(coll.count())
    }

    /// Drop a collection from `db`.
    pub fn drop_collection(&self, db: &str, name: &str) -> Result<(), JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        database.delete_collection(name).map_err(to_js_err)
    }

    /// Create a secondary index (`hash`, `persistent`, `trigram`, `multikey`, `nonempty`, `bloom`, `cuckoo`).
    pub fn create_index(
        &self,
        db: &str,
        collection: &str,
        name: &str,
        fields_json: &str,
        index_type: &str,
        unique: bool,
    ) -> Result<String, JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let coll = database.get_collection(collection).map_err(to_js_err)?;
        let fields: Vec<String> = serde_json::from_str(fields_json).map_err(to_js_err)?;
        let kind = parse_index_type(index_type)?;
        let stats = coll
            .create_index(name.to_string(), fields, kind, unique)
            .map_err(to_js_err)?;
        serde_json::to_string(&stats).map_err(to_js_err)
    }

    /// Create a full-text index on `fields_json` (JSON array of field names).
    pub fn create_fulltext_index(
        &self,
        db: &str,
        collection: &str,
        name: &str,
        fields_json: &str,
        min_length: Option<usize>,
    ) -> Result<(), JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let coll = database.get_collection(collection).map_err(to_js_err)?;
        let fields: Vec<String> = serde_json::from_str(fields_json).map_err(to_js_err)?;
        coll.create_fulltext_index(name.to_string(), fields, min_length)
            .map_err(to_js_err)
    }

    /// Create a vector (HNSW) index from a JSON `VectorIndexConfig` object.
    pub fn create_vector_index(
        &self,
        db: &str,
        collection: &str,
        config_json: &str,
    ) -> Result<String, JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let coll = database.get_collection(collection).map_err(to_js_err)?;
        let config: VectorIndexConfig = serde_json::from_str(config_json).map_err(to_js_err)?;
        let stats = coll.create_vector_index(config).map_err(to_js_err)?;
        serde_json::to_string(&stats).map_err(to_js_err)
    }

    /// List secondary, full-text, and vector indexes on `db.collection` as JSON.
    pub fn list_indexes(&self, db: &str, collection: &str) -> Result<String, JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let coll = database.get_collection(collection).map_err(to_js_err)?;
        let indexes = coll.get_all_indexes();
        let fulltext = coll.get_all_fulltext_indexes();
        let vector = coll.list_vector_indexes();
        serde_json::to_string(&serde_json::json!({
            "indexes": indexes,
            "fulltext": fulltext,
            "vector": vector,
        }))
        .map_err(to_js_err)
    }

    /// Drop a secondary index by name.
    pub fn drop_index(&self, db: &str, collection: &str, name: &str) -> Result<(), JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let coll = database.get_collection(collection).map_err(to_js_err)?;
        coll.drop_index(name).map_err(to_js_err)
    }

    /// Drop a full-text index by name.
    pub fn drop_fulltext_index(
        &self,
        db: &str,
        collection: &str,
        name: &str,
    ) -> Result<(), JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let coll = database.get_collection(collection).map_err(to_js_err)?;
        coll.drop_fulltext_index(name).map_err(to_js_err)
    }

    /// Drop a vector index by name.
    pub fn drop_vector_index(&self, db: &str, collection: &str, name: &str) -> Result<(), JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let coll = database.get_collection(collection).map_err(to_js_err)?;
        coll.drop_vector_index(name).map_err(to_js_err)
    }

    /// Create a columnar table from a JSON array of `ColumnDef` objects
    /// (`{ name, data_type: "Int64"|"Float64"|"String"|"Bool"|"Timestamp"|"Json", nullable }`).
    pub fn create_columnar(&self, db: &str, name: &str, columns_json: &str) -> Result<(), JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let cols: Vec<Value> = serde_json::from_str(columns_json).map_err(to_js_err)?;
        database
            .create_columnar(name.to_string(), cols)
            .map_err(to_js_err)
    }

    /// Insert a JSON array of rows into a columnar table. Returns the row count inserted.
    pub fn insert_columnar(&self, db: &str, name: &str, rows_json: &str) -> Result<usize, JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let rows: Vec<Value> = serde_json::from_str(rows_json).map_err(to_js_err)?;
        database.insert_columnar(name, rows).map_err(to_js_err)
    }

    /// Drop a columnar table by name.
    pub fn drop_columnar(&self, db: &str, name: &str) -> Result<(), JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        database.delete_columnar(name).map_err(to_js_err)
    }

    /// Create an index on a columnar table column.
    pub fn create_columnar_index(
        &self,
        db: &str,
        table: &str,
        column: &str,
    ) -> Result<(), JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        database
            .create_columnar_index(table, column)
            .map_err(to_js_err)
    }

    /// Insert a JSON array of documents into `db.collection` in a single call.
    /// Returns the number of inserted documents.
    pub fn bulk_insert(
        &self,
        db: &str,
        collection: &str,
        docs_json: &str,
    ) -> Result<usize, JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let coll = database.get_collection(collection).map_err(to_js_err)?;
        let value: Value = serde_json::from_str(docs_json).map_err(to_js_err)?;
        let items = value
            .as_array()
            .ok_or_else(|| JsValue::from_str("bulk_insert expects a JSON array"))?;
        let mut count = 0usize;
        for item in items {
            coll.insert_value(item.clone()).map_err(to_js_err)?;
            count += 1;
        }
        Ok(count)
    }

    /// Export all collections and documents in `db` as a JSON snapshot string.
    pub fn export_snapshot(&self, db: &str) -> Result<String, JsValue> {
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let names = database.list_collections();
        let mut collections = serde_json::Map::new();
        for name in names {
            if let Some(table) = name.strip_prefix("_columnar_") {
                let safe = table.replace('`', "");
                let columns = database
                    .get_columnar(table)
                    .map(|m| m.columns)
                    .unwrap_or_default();
                let col_indexes: Vec<String> = database
                    .list_columnar_indexes(table)
                    .map(|v| v.into_iter().map(|i| i.column).collect())
                    .unwrap_or_default();
                let sdbql = format!("FOR doc IN `{safe}` RETURN doc");
                let parsed = solidb_sdbql::parse(&sdbql).map_err(to_js_err)?;
                let executor = QueryExecutor::with_database(&self.storage, db.to_string());
                let docs = executor.execute(&parsed).map_err(to_js_err)?;
                collections.insert(
                    table.to_string(),
                    serde_json::json!({
                        "kind": "columnar",
                        "columns": columns,
                        "columnar_indexes": col_indexes,
                        "docs": docs,
                    }),
                );
                continue;
            }
            let safe = name.replace('`', "");
            let (kind, indexes, fulltext, vector) = database
                .get_collection(&name)
                .map(|c| {
                    let vec_cfgs: Vec<Value> = c
                        .list_vector_indexes()
                        .into_iter()
                        .map(|s| {
                            serde_json::json!({
                                "name": s.name,
                                "field": s.field,
                                "dimension": s.dimension,
                                "metric": s.metric,
                                "m": s.m,
                                "ef_construction": s.ef_construction,
                                "multivector": s.multivector,
                            })
                        })
                        .collect();
                    (
                        c.get_type(),
                        c.get_all_indexes(),
                        c.get_all_fulltext_indexes(),
                        vec_cfgs,
                    )
                })
                .unwrap_or_else(|_| ("document".to_string(), Vec::new(), Vec::new(), Vec::new()));
            let sdbql = format!("FOR doc IN `{safe}` RETURN doc");
            let parsed = solidb_sdbql::parse(&sdbql).map_err(to_js_err)?;
            let executor = QueryExecutor::with_database(&self.storage, db.to_string());
            let docs = executor.execute(&parsed).map_err(to_js_err)?;
            collections.insert(
                name,
                serde_json::json!({
                    "kind": kind,
                    "indexes": indexes,
                    "fulltext": fulltext,
                    "vector": vector,
                    "docs": docs,
                }),
            );
        }
        serde_json::to_string(&serde_json::json!({
            "db": db,
            "collections": collections,
        }))
        .map_err(to_js_err)
    }

    /// Restore a JSON snapshot produced by `export_snapshot` into `db`.
    /// Existing collections in the snapshot are replaced. Returns `{ collections, documents }`.
    pub fn import_snapshot(&self, db: &str, snapshot_json: &str) -> Result<String, JsValue> {
        let payload: Value = serde_json::from_str(snapshot_json).map_err(to_js_err)?;
        let cols = payload
            .get("collections")
            .and_then(Value::as_object)
            .ok_or_else(|| JsValue::from_str("snapshot missing 'collections' object"))?;
        if self.storage.get_database(db).is_err() {
            self.storage
                .create_database(db.to_string())
                .map_err(to_js_err)?;
        }
        let database = self.storage.get_database(db).map_err(to_js_err)?;
        let mut coll_count = 0usize;
        let mut doc_count = 0usize;
        for (name, entry) in cols {
            let kind = entry
                .get("kind")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            if kind.as_deref() == Some("columnar") {
                if database
                    .get_collection(&format!("_columnar_{name}"))
                    .is_ok()
                {
                    let _ = database.delete_columnar(name);
                }
                let columns: Vec<Value> = entry
                    .get("columns")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                database
                    .create_columnar(name.clone(), columns)
                    .map_err(to_js_err)?;
                if let Some(docs) = entry.get("docs").and_then(Value::as_array) {
                    if !docs.is_empty() {
                        doc_count += database
                            .insert_columnar(name, docs.clone())
                            .map_err(to_js_err)?;
                    }
                }
                if let Some(cidxs) = entry.get("columnar_indexes").and_then(Value::as_array) {
                    for ci in cidxs {
                        if let Some(col) = ci.as_str() {
                            let _ = database.create_columnar_index(name, col);
                        }
                    }
                }
                coll_count += 1;
                continue;
            }
            if database.get_collection(name).is_ok() {
                let _ = database.delete_collection(name);
            }
            database
                .create_collection(name.clone(), kind)
                .map_err(to_js_err)?;
            let coll = database.get_collection(name).map_err(to_js_err)?;
            if let Some(docs) = entry.get("docs").and_then(Value::as_array) {
                for doc in docs {
                    coll.insert_value(doc.clone()).map_err(to_js_err)?;
                    doc_count += 1;
                }
            }
            if let Some(idxs) = entry.get("indexes").and_then(Value::as_array) {
                for idx in idxs {
                    let Some(iname) = idx.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let fields: Vec<String> = idx
                        .get("fields")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                    let itype: IndexType = idx
                        .get("index_type")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or(IndexType::Persistent);
                    let unique = idx.get("unique").and_then(Value::as_bool).unwrap_or(false);
                    let sparse = idx.get("sparse").and_then(Value::as_bool).unwrap_or(true);
                    if !fields.is_empty() {
                        let _ = coll.create_index_with(
                            iname.to_string(),
                            fields,
                            itype,
                            unique,
                            sparse,
                        );
                    }
                }
            }
            if let Some(fts) = entry.get("fulltext").and_then(Value::as_array) {
                for ft in fts {
                    let Some(iname) = ft.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let fields: Vec<String> = ft
                        .get("fields")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                    let min_len = ft
                        .get("min_length")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize);
                    if !fields.is_empty() {
                        let _ = coll.create_fulltext_index(iname.to_string(), fields, min_len);
                    }
                }
            }
            if let Some(vecs) = entry.get("vector").and_then(Value::as_array) {
                for v in vecs {
                    if let Ok(cfg) = serde_json::from_value::<VectorIndexConfig>(v.clone()) {
                        let _ = coll.create_vector_index(cfg);
                    }
                }
            }
            coll_count += 1;
        }
        serde_json::to_string(&serde_json::json!({
            "collections": coll_count,
            "documents": doc_count,
        }))
        .map_err(to_js_err)
    }

    /// Execute an SDBQL query against `db` and return the results as JSON.
    pub fn query(
        &self,
        db: &str,
        sdbql: &str,
        bind_json: Option<String>,
    ) -> Result<String, JsValue> {
        let bind_vars: HashMap<String, Value> = match bind_json {
            Some(s) if !s.trim().is_empty() => serde_json::from_str(&s).map_err(to_js_err)?,
            _ => HashMap::new(),
        };
        let parsed = solidb_sdbql::parse(sdbql).map_err(to_js_err)?;
        let executor =
            QueryExecutor::with_database_and_bind_vars(&self.storage, db.to_string(), bind_vars);
        let result = executor.execute(&parsed).map_err(to_js_err)?;
        serde_json::to_string(&result).map_err(to_js_err)
    }

    /// Explain the execution plan of an SDBQL query against `db` as JSON.
    pub fn explain(
        &self,
        db: &str,
        sdbql: &str,
        bind_json: Option<String>,
    ) -> Result<String, JsValue> {
        let bind_vars: HashMap<String, Value> = match bind_json {
            Some(s) if !s.trim().is_empty() => serde_json::from_str(&s).map_err(to_js_err)?,
            _ => HashMap::new(),
        };
        let parsed = solidb_sdbql::parse(sdbql).map_err(to_js_err)?;
        let executor =
            QueryExecutor::with_database_and_bind_vars(&self.storage, db.to_string(), bind_vars);
        let plan = executor.explain(&parsed).map_err(to_js_err)?;
        serde_json::to_string(&plan).map_err(to_js_err)
    }

    /// Translate SQL to SDBQL and execute it against `db`. Returns `{ sdbql, result }` as JSON.
    pub fn sql(&self, db: &str, sql: &str) -> Result<String, JsValue> {
        let sdbql = solidb_sql::translate_sql_to_sdbql(sql).map_err(to_js_err)?;
        let parsed = solidb_sdbql::parse(&sdbql).map_err(to_js_err)?;
        let executor = QueryExecutor::with_database(&self.storage, db.to_string());
        let result = executor.execute(&parsed).map_err(to_js_err)?;
        serde_json::to_string(&serde_json::json!({
            "sdbql": sdbql,
            "result": result,
        }))
        .map_err(to_js_err)
    }
}
