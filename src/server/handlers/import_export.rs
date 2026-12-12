use super::system::{sanitize_filename, AppState};
use crate::error::DbError;
use crate::storage::http_client::get_http_client;
use axum::{
    body::Body,
    extract::{Multipart, Path, Query, State},
    http::HeaderMap,
    response::{Json, Response},
};
use base64::{engine::general_purpose, Engine as _};
use futures::stream::StreamExt;
use serde::Deserialize;
use serde_json::Value;

const MAX_BLOB_CHUNK_SIZE: usize = 16 * 1024 * 1024; // 16 MiB

#[derive(Debug, Default, Deserialize)]
pub struct ImportQuery {
    /// Import mode: "insert" (default) or "upsert".
    /// Upsert updates existing `_key`s instead of failing the batch.
    #[serde(default)]
    pub mode: Option<String>,
    /// `defer`: the references of the documents are not looked up as they
    /// are written, so that children may come before their parents, in
    /// this file or in a later import; once the file is in, the
    /// collection's foreign keys are checked and the answer lists the
    /// orphans (`orphans`). Nothing is taken back. Admin of the database.
    #[serde(default)]
    pub foreign_keys: Option<String>,
    /// `keep`: a document's `_created_at` and `_updated_at` (RFC 3339) are
    /// kept instead of set to now, as `solidb-restore` asks (card #1185:
    /// a restored database had the time of its restore on every document).
    /// Only on insert; an upsert stamps them as any write does.
    #[serde(default)]
    pub timestamps: Option<String>,
    /// `parquet` or `arrow` (card #1004); when absent, the file's first
    /// bytes say (`PAR1`, an Arrow IPC stream or file), else JSON lines.
    #[serde(default)]
    pub format: Option<String>,
}

/// Apply a batch of documents using insert or upsert semantics.
fn import_doc_batch(
    collection: &crate::storage::Collection,
    batch_docs: Vec<Value>,
    (upsert, defer, keep_times): (bool, bool, bool),
) -> Result<usize, DbError> {
    if defer {
        return crate::storage::foreign_keys::deferring(|| {
            import_doc_batch(collection, batch_docs, (upsert, false, keep_times))
        });
    }
    let batch_len = batch_docs.len();
    if upsert {
        let mut pairs: Vec<(String, Value)> = Vec::with_capacity(batch_len);
        for mut doc in batch_docs {
            let key = if let Some(obj) = doc.as_object_mut() {
                if let Some(k) = obj.get("_key").and_then(|v| v.as_str()) {
                    k.to_string()
                } else {
                    let k = uuid::Uuid::new_v7(uuid::Timestamp::now(uuid::NoContext)).to_string();
                    obj.insert("_key".to_string(), Value::String(k.clone()));
                    k
                }
            } else {
                uuid::Uuid::new_v7(uuid::Timestamp::now(uuid::NoContext)).to_string()
            };
            pairs.push((key, doc));
        }
        collection.upsert_batch(pairs)?;
        Ok(batch_len)
    } else if keep_times {
        collection.insert_batch_keeping_times(batch_docs)?;
        Ok(batch_len)
    } else {
        collection.insert_batch(batch_docs)?;
        Ok(batch_len)
    }
}

/// `?format=parquet|arrow` on an export; JSON lines without it.
#[derive(Debug, Default, Deserialize)]
pub struct ExportQuery {
    #[serde(default)]
    pub format: Option<String>,
}

pub async fn export_collection(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
    Query(query): Query<ExportQuery>,
    _headers: HeaderMap,
) -> Result<Response, DbError> {
    if let Some(format) = query.format.as_deref().filter(|f| *f != "jsonl") {
        return export_typed(state, db_name, coll_name, format, false).await;
    }
    let database = state.storage.get_database(&db_name)?;
    let collection = database.get_collection(&coll_name)?;
    let shard_config = collection.get_shard_config();
    let is_blob = collection.get_type() == "blob";

    let secret_env = state.cluster_secret();
    let n = shard_config.as_ref().map_or(0, |c| c.num_shards);
    enum Source {
        Local(crate::storage::Collection),
        Remote(reqwest::Url),
    }
    let mut sources = Vec::new();
    if n == 0 {
        sources.push(Source::Local(collection));
    } else {
        let table = state
            .shard_coordinator
            .as_ref()
            .and_then(|c| c.get_shard_table(&db_name, &coll_name))
            .filter(|t| !t.frozen && t.num_shards == n)
            .ok_or_else(|| DbError::Unavailable("Missing or changing shard table".into()))?;
        let local = state
            .cluster_manager
            .as_ref()
            .map_or_else(|| "local".to_owned(), |m| m.local_node_id());
        for id in 0..n {
            let name = format!("{coll_name}_s{id}");
            let node = &table
                .assignments
                .get(&id)
                .ok_or_else(|| DbError::Unavailable(format!("Missing primary for {name}")))?
                .primary_node;
            if node == &local || node == "local" {
                sources.push(Source::Local(database.get_collection(&name)?));
            } else {
                let addr = state
                    .cluster_manager
                    .as_ref()
                    .and_then(|m| m.get_node_api_address(node))
                    .ok_or_else(|| DbError::Unavailable(format!("Missing primary {node}")))?;
                let mut url = reqwest::Url::parse(&crate::cluster::http::peer_url(&addr, "/"))
                    .map_err(|e| DbError::InternalError(e.to_string()))?;
                url.path_segments_mut()
                    .map_err(|_| DbError::InternalError("Invalid peer URL".into()))?
                    .extend(["_api", "database", &db_name, "collection", &name, "export"]);
                sources.push(Source::Remote(url));
            }
        }
    }

    // Headers may already be on the wire when a later primary fails.
    // Abort the HTTP body so a client cannot accept the prefix as a full dump.
    let stream = async_stream::try_stream! {
        use std::io::Error;
        use axum::body::Bytes;
        for source in sources {
            let coll = match source {
                Source::Local(coll) => coll,
                Source::Remote(url) => {
                    let mut remote = get_http_client().get(url)
                        .timeout(crate::cluster::http::stream_timeout())
                        .header("X-Shard-Direct", "true")
                        .header("X-Cluster-Secret", &secret_env)
                        .send().await.and_then(reqwest::Response::error_for_status)
                        .map_err(Error::other)?;
                    while let Some(bytes) = remote.chunk().await.map_err(Error::other)? {
                        yield bytes;
                    }
                    continue;
                }
            };
            for doc in coll.scan(None) {
                let mut value = doc.to_value();
                if let Some(config) = &shard_config {
                    value["_shardConfig"] = serde_json::to_value(config).map_err(Error::other)?;
                }
                value["_collectionType"] = Value::from(if is_blob { "blob" } else { "document" });
                yield Bytes::from(format!("{value}\n"));
                if is_blob {
                    let mut index = 0u32;
                    while let Some(data) = coll.get_blob_chunk(&doc.key, index).map_err(Error::other)? {
                        let header = serde_json::json!({
                            "_type": "blob_chunk", "_collectionType": "blob",
                            "_doc_key": doc.key, "_chunk_index": index, "_data_length": data.len()
                        });
                        yield Bytes::from(format!("{header}\n"));
                        yield Bytes::from(data);
                        yield Bytes::from_static(b"\n");
                        index += 1;
                    }
                }
            }
        }
    };
    fn export_body(
        stream: impl futures::Stream<Item = std::io::Result<axum::body::Bytes>> + Send + 'static,
    ) -> Body {
        Body::from_stream(stream)
    }
    let body = export_body(stream);

    Response::builder()
        .header("Content-Type", "application/x-ndjson")
        .header(
            "Content-Disposition",
            format!(
                "attachment; filename=\"{}-{}.jsonl\"",
                sanitize_filename(&db_name),
                sanitize_filename(&coll_name)
            ),
        )
        .body(body)
        .map_err(|e| DbError::InternalError(format!("Failed to build response: {}", e)))
}

pub async fn import_collection(
    State(state): State<AppState>,
    Path((db_name, coll_name)): Path<(String, String)>,
    Query(query): Query<ImportQuery>,
    claims: Option<axum::Extension<crate::server::auth::Claims>>,
    mut multipart: Multipart,
) -> Result<Json<Value>, DbError> {
    let upsert = query
        .mode
        .as_deref()
        .map(|m| m.eq_ignore_ascii_case("upsert"))
        .unwrap_or(false);

    let defer = match query.foreign_keys.as_deref() {
        None => false,
        Some(mode) if mode.eq_ignore_ascii_case("defer") => true,
        Some(other) => {
            return Err(DbError::BadRequest(format!(
                "foreign_keys: '{}' is not a mode; the one there is is 'defer'",
                other
            )))
        }
    };
    // Leaving orphans behind is an administrator's choice.
    if let (true, Some(claims)) = (defer, claims.as_deref()) {
        crate::server::authz_middleware::enforce(
            claims,
            &state,
            crate::server::authorization::PermissionAction::Admin,
            Some(&db_name),
        )
        .await?;
    }
    let keep_times = query
        .timestamps
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("keep"));
    let how = (upsert, defer, keep_times);

    let database = state.storage.get_database(&db_name)?;
    // Import is a bulk write: the same tiers as the document API apply, or
    // `_scripts` could be installed by uploading a file.
    let actor = crate::server::handlers::query::write_actor_for_collection(
        &state,
        claims.as_deref(),
        &db_name,
        &coll_name,
    )
    .await;
    let collection = database
        .get_collection_for_write(&coll_name, actor)
        .or_else(|e| {
            if matches!(e, DbError::Forbidden(_)) {
                return Err(e);
            }
            // Auto-create
            tracing::info!("Auto-creating collection '{}' during import", coll_name);
            database.create_collection(coll_name.clone(), None)?;
            database.get_collection_for_write(&coll_name, actor)
        })?;

    let sharded = collection
        .get_shard_config()
        .is_some_and(|c| c.num_shards > 0);
    if sharded && collection.get_type() == "blob" {
        return Err(DbError::OperationNotSupported(
            "Sharded blobs require the blob upload API".into(),
        ));
    }
    // A logical collection owns no rows. Send each document through the
    // same primary and replica path as an ordinary write.
    let write = {
        let collection = collection.clone();
        let coordinator = state.shard_coordinator.clone();
        let db = db_name.clone();
        let name = coll_name.clone();
        move |docs: Vec<Value>| {
            let (coll, coord, db, name) = (
                collection.clone(),
                coordinator.clone(),
                db.clone(),
                name.clone(),
            );
            async move {
                let Some(config) = coll.get_shard_config().filter(|c| c.num_shards > 0) else {
                    return import_doc_batch(&coll, docs, how).map(|n| (n, None));
                };
                let coord = coord
                    .ok_or_else(|| DbError::Unavailable("Missing shard coordinator".into()))?;
                let mut count = 0;
                for doc in docs {
                    let key = doc["_key"].as_str().map(str::to_owned);
                    let result = if let Some(key) = key.filter(|_| upsert) {
                        match coord.get(&db, &name, &key).await {
                            Ok(_) => coord.replace(&db, &name, &config, &key, doc).await,
                            Err(DbError::DocumentNotFound(_)) => {
                                coord.insert(&db, &name, &config, doc).await
                            }
                            Err(e) => Err(e),
                        }
                    } else {
                        coord
                            .insert_routed(&db, &name, &config, doc, keep_times && !upsert)
                            .await
                    };
                    match result {
                        Ok(_) => count += 1,
                        Err(e) => return Ok((count, Some(e))),
                    }
                }
                Ok((count, None))
            }
        }
    };

    let mut imported_count = 0;
    let mut failed_count = 0;
    // Why the first failed document or batch was refused: the answer used to
    // give a count only, and the reason was in the server's log.
    let mut first_error: Option<String> = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| DbError::BadRequest(e.to_string()))?
    {
        if field.name() == Some("file") {
            let mut stream = field;
            let mut buffer = Vec::new();

            // Read first chunk to detect format
            if let Some(Ok(first_chunk)) = stream.next().await {
                buffer.extend_from_slice(&first_chunk);
            } else {
                continue; // Empty file
            }

            let first_char = buffer
                .iter()
                .find(|&&b| !b.is_ascii_whitespace())
                .copied()
                .unwrap_or(b' ');

            // Parquet or Arrow (card #1004): kept in a temporary file, which
            // Parquet needs to reach its footer, then read batch by batch.
            match typed_import_format(query.format.as_deref(), &buffer)? {
                #[cfg(feature = "export-arrow")]
                Some(format) => {
                    use std::io::Write as _;
                    let mut spill = tempfile::NamedTempFile::new()
                        .map_err(|e| DbError::InternalError(format!("import: {e}")))?;
                    spill
                        .write_all(&buffer)
                        .map_err(|e| DbError::InternalError(format!("import: {e}")))?;
                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk.map_err(|e| DbError::BadRequest(e.to_string()))?;
                        spill
                            .write_all(&chunk)
                            .map_err(|e| DbError::InternalError(format!("import: {e}")))?;
                    }
                    let path = spill.into_temp_path();
                    let write = write.clone();
                    let runtime = tokio::runtime::Handle::current();
                    let (imported, failed, error) = tokio::task::spawn_blocking(move || {
                        let mut imported = 0usize;
                        let mut failed = 0usize;
                        let mut error: Option<String> = None;
                        crate::storage::arrow_import::read_file(&path, format, |docs| {
                            for chunk in docs.chunks(1000) {
                                match runtime.block_on(write(chunk.to_vec())) {
                                    Ok((n, error_at_row)) => {
                                        imported += n;
                                        failed += chunk.len() - n;
                                        if let Some(e) = error_at_row {
                                            error.get_or_insert_with(|| e.to_string());
                                        }
                                    }
                                    Err(e) => {
                                        failed += chunk.len();
                                        error.get_or_insert_with(|| e.to_string());
                                    }
                                }
                            }
                            Ok(())
                        })?;
                        Ok::<_, DbError>((imported, failed, error))
                    })
                    .await
                    .map_err(|e| DbError::InternalError(format!("Task join error: {e}")))??;
                    imported_count += imported;
                    failed_count += failed;
                    if let Some(e) = error {
                        first_error.get_or_insert(e);
                    }
                    continue;
                }
                #[cfg(not(feature = "export-arrow"))]
                Some(()) => {}
                None => {}
            }

            if first_char == b'{' {
                // Streaming Mode (JSONL / Mixed Binary)
                let mut batch_docs: Vec<Value> = Vec::with_capacity(1000);

                loop {
                    // Try to extract lines from buffer
                    while let Some(newline_pos) = buffer.iter().position(|&b| b == b'\n') {
                        let line_bytes: Vec<u8> = buffer.drain(0..=newline_pos).collect();
                        let line_slice = &line_bytes[..line_bytes.len() - 1]; // Trim newline

                        if line_slice.iter().all(|b| b.is_ascii_whitespace()) {
                            continue;
                        }

                        // Try parsing JSON
                        match serde_json::from_slice::<Value>(line_slice) {
                            Ok(doc) => {
                                // Check for Blob Chunk Header
                                let is_blob_chunk = doc
                                    .get("_type")
                                    .and_then(|t| t.as_str())
                                    .map(|t| t == "blob_chunk")
                                    .unwrap_or(false);

                                if is_blob_chunk && sharded {
                                    return Err(DbError::OperationNotSupported(
                                        "Sharded blob chunks require the blob upload API".into(),
                                    ));
                                }
                                if is_blob_chunk {
                                    // Handle Binary Chunk
                                    if let Some(data_len) =
                                        doc.get("_data_length").and_then(|v| v.as_u64())
                                    {
                                        if data_len > MAX_BLOB_CHUNK_SIZE as u64 {
                                            return Err(DbError::BadRequest(format!(
                                                "Blob chunk size {} exceeds maximum allowed size of {}",
                                                data_len,
                                                MAX_BLOB_CHUNK_SIZE
                                            )));
                                        }
                                        let required_len = data_len as usize;
                                        let total_required = required_len + 1; // +1 for trailing newline

                                        // Ensure we have enough bytes
                                        while buffer.len() < total_required {
                                            match stream.next().await {
                                                Some(Ok(chunk)) => buffer.extend_from_slice(&chunk),
                                                Some(Err(e)) => {
                                                    return Err(DbError::BadRequest(e.to_string()))
                                                }
                                                None => {
                                                    return Err(DbError::BadRequest(
                                                        "Unexpected EOF reading binary chunk"
                                                            .to_string(),
                                                    ))
                                                }
                                            }
                                        }

                                        // Extract binary data
                                        let chunk_data: Vec<u8> =
                                            buffer.drain(0..required_len).collect();
                                        // Consume trailing newline
                                        if !buffer.is_empty() && buffer[0] == b'\n' {
                                            buffer.drain(0..1);
                                        }

                                        // Put chunk (Directly, chunks are not batched usually)
                                        if let (Some(key), Some(index)) = (
                                            doc.get("_doc_key").and_then(|s| s.as_str()),
                                            doc.get("_chunk_index").and_then(|n| n.as_u64()),
                                        ) {
                                            match collection.put_blob_chunk(
                                                key,
                                                index as u32,
                                                &chunk_data,
                                            ) {
                                                Ok(_) => imported_count += 1,
                                                Err(e) => {
                                                    tracing::error!(
                                                        "Failed to import blob chunk: {}",
                                                        e
                                                    );
                                                    failed_count += 1;
                                                    first_error
                                                        .get_or_insert_with(|| e.to_string());
                                                }
                                            }
                                        }
                                    } else {
                                        // Legacy Base64 chunk or other format
                                        if let (Some(key), Some(index), Some(data_b64)) = (
                                            doc.get("_doc_key").and_then(|s| s.as_str()),
                                            doc.get("_chunk_index").and_then(|n| n.as_u64()),
                                            doc.get("_blob_data").and_then(|s| s.as_str()),
                                        ) {
                                            if let Ok(data) =
                                                general_purpose::STANDARD.decode(data_b64)
                                            {
                                                match collection.put_blob_chunk(
                                                    key,
                                                    index as u32,
                                                    &data,
                                                ) {
                                                    Ok(_) => imported_count += 1,
                                                    Err(e) => {
                                                        tracing::error!(
                                                            "Failed to import blob chunk: {}",
                                                            e
                                                        );
                                                        failed_count += 1;
                                                        first_error
                                                            .get_or_insert_with(|| e.to_string());
                                                    }
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    // Regular Document
                                    batch_docs.push(doc);
                                    if batch_docs.len() >= 1000 {
                                        let batch_len = batch_docs.len();
                                        let to_write = std::mem::take(&mut batch_docs);
                                        match write(to_write).await {
                                            Ok((n, error_at_row)) => {
                                                imported_count += n;
                                                failed_count += batch_len - n;
                                                if let Some(e) = error_at_row {
                                                    first_error
                                                        .get_or_insert_with(|| e.to_string());
                                                }
                                            }
                                            Err(e) => {
                                                tracing::error!("Batch import error: {}", e);
                                                failed_count += batch_len;
                                                first_error.get_or_insert_with(|| e.to_string());
                                            }
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::warn!("Failed to parse JSON line during import: {}", e);
                                failed_count += 1;
                                first_error.get_or_insert_with(|| e.to_string());
                            }
                        }
                    }

                    // Read next chunk
                    match stream.next().await {
                        Some(Ok(chunk)) => buffer.extend_from_slice(&chunk),
                        Some(Err(e)) => return Err(DbError::BadRequest(e.to_string())),
                        None => break, // EOF
                    }
                }

                // A last line the file does not end with a newline. It used
                // to be dropped without a word: the documents before it were
                // counted and this one was neither imported nor failed.
                if !buffer.iter().all(|b| b.is_ascii_whitespace()) {
                    match serde_json::from_slice::<Value>(&buffer) {
                        Ok(doc)
                            if doc.get("_type").and_then(|t| t.as_str()) == Some("blob_chunk") =>
                        {
                            failed_count += 1;
                            first_error.get_or_insert_with(|| {
                                "the file ends on a blob chunk header with no data after it"
                                    .to_string()
                            });
                        }
                        Ok(doc) => batch_docs.push(doc),
                        Err(e) => {
                            tracing::warn!("Failed to parse JSON line during import: {}", e);
                            failed_count += 1;
                            first_error.get_or_insert_with(|| e.to_string());
                        }
                    }
                }

                // Process remaining documents
                if !batch_docs.is_empty() {
                    let batch_len = batch_docs.len();
                    match write(batch_docs).await {
                        Ok((n, error_at_row)) => {
                            imported_count += n;
                            failed_count += batch_len - n;
                            if let Some(e) = error_at_row {
                                first_error.get_or_insert_with(|| e.to_string());
                            }
                        }
                        Err(e) => {
                            tracing::error!("Batch import error: {}", e);
                            failed_count += batch_len;
                            first_error.get_or_insert_with(|| e.to_string());
                        }
                    }
                }
            } else {
                // Legacy Import Mode (Whole Array)
                // This assumes the file is small enough to fit in memory
                // or the chunks allow it.
                // Reconstruct the full body
                let mut full_body = buffer;
                while let Some(chunk_res) = stream.next().await {
                    let chunk = chunk_res.map_err(|e| DbError::BadRequest(e.to_string()))?;
                    full_body.extend_from_slice(&chunk);
                }

                let json: Value = serde_json::from_slice(&full_body)
                    .map_err(|e| DbError::BadRequest(format!("Invalid JSON: {}", e)))?;

                if let Value::Array(batch_docs) = json {
                    // Moved, not cloned: the parsed tree is already several
                    // times the size of the body it came from.
                    let batch_len = batch_docs.len();
                    match write(batch_docs).await {
                        Ok((n, error_at_row)) => {
                            imported_count += n;
                            failed_count += batch_len - n;
                            if let Some(e) = error_at_row {
                                first_error.get_or_insert_with(|| e.to_string());
                            }
                        }
                        Err(e) => return Err(e),
                    }
                } else if json.is_object() {
                    // Single document import
                    if let (_, Some(e)) = write(vec![json]).await? {
                        return Err(e);
                    }
                    imported_count += 1;
                }
            }
        }
    }

    let mut answer = serde_json::json!({
        "status": "imported",
        "count": imported_count,
        "failed": failed_count
    });
    if let Some(error) = first_error {
        answer["error"] = Value::String(error);
    }
    // The check a deferred load ends with: what each foreign key of the
    // collection finds without its parent, now that the file is in.
    if defer {
        let checked = collection.clone();
        let orphans = tokio::task::spawn_blocking(move || {
            checked
                .foreign_keys()
                .into_iter()
                .map(|key| {
                    let spec = crate::storage::collection::references::ForeignKeySpec {
                        field: key.field.clone(),
                        references: key.references.clone(),
                        on_delete: key.on_delete,
                        by: Some(key.by),
                        name: Some(key.name.clone()),
                        also: key.also.clone(),
                    };
                    checked.foreign_key_orphans(&spec).map(|found| {
                        serde_json::json!({
                            "foreign_key": key.name,
                            "field": key.field,
                            "references": key.references,
                            "count": found.count,
                            "sample": found.sample,
                        })
                    })
                })
                .collect::<Result<Vec<Value>, DbError>>()
        })
        .await
        .map_err(|e| DbError::InternalError(format!("Task error: {}", e)))??;
        answer["orphans"] = Value::Array(orphans);
    }
    Ok(Json(answer))
}

/// A collection exported as Parquet or an Arrow IPC stream (card #980),
/// written on a blocking thread and sent as it is written: nothing holds
/// more than a batch and a megabyte of output.
pub(crate) async fn export_typed(
    state: AppState,
    db_name: String,
    name: String,
    format: &str,
    columnar: bool,
) -> Result<Response, DbError> {
    #[cfg(feature = "export-arrow")]
    {
        use crate::storage::arrow_export::{export_collection, export_columnar, ExportFormat};
        let format = ExportFormat::parse(format).ok_or_else(|| {
            DbError::BadRequest(format!(
                "Unknown export format '{format}': jsonl, parquet or arrow"
            ))
        })?;
        let database = state.storage.get_database(&db_name)?;
        // Checked before the response starts: an error after it is a cut
        // stream.
        let source = if columnar {
            let col = crate::storage::ColumnarCollection::load(
                name.clone(),
                &db_name,
                database.db_arc(),
            )?;
            // A sharded collection's rows, gathered from its shards.
            match col.sharding() {
                Some(shards) => {
                    let (coord, db, n) = (
                        state.shard_coordinator.clone(),
                        database.clone(),
                        name.clone(),
                    );
                    let rows = tokio::task::spawn_blocking(move || {
                        crate::sharding::columnar::gather(coord.as_deref(), &db, &n, &shards)
                    })
                    .await
                    .map_err(|e| DbError::InternalError(format!("Task join error: {}", e)))??;
                    Err(col.gathered(rows)?)
                }
                None => Err(col),
            }
        } else {
            let collection = database.get_collection(&name)?;
            if collection
                .get_shard_config()
                .is_some_and(|c| c.num_shards > 0)
            {
                return Err(DbError::BadRequest(
                    "A sharded collection is exported as JSON lines only".to_string(),
                ));
            }
            if collection.get_type() == "blob" {
                return Err(DbError::BadRequest(
                    "A blob collection is exported as JSON lines only".to_string(),
                ));
            }
            Ok(collection)
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(8);
        tokio::task::spawn_blocking(move || {
            let out = ChannelWriter {
                tx: tx.clone(),
                buf: Vec::with_capacity(ChannelWriter::PIECE),
            };
            let done = match &source {
                Ok(collection) => export_collection(collection, format, out),
                Err(columnar) => export_columnar(columnar, format, out),
            };
            if let Err(e) = done {
                let _ = tx.blocking_send(Err(std::io::Error::other(e.to_string())));
            }
        });
        let stream = async_stream::stream! {
            while let Some(piece) = rx.recv().await {
                yield piece;
            }
        };
        let filename = sanitize_filename(&format!("{name}.{}", format.extension()));
        Response::builder()
            .header("Content-Type", format.content_type())
            .header(
                "Content-Disposition",
                format!("attachment; filename=\"{filename}\""),
            )
            .body(Body::from_stream(stream))
            .map_err(|e| DbError::InternalError(e.to_string()))
    }
    #[cfg(not(feature = "export-arrow"))]
    {
        let _ = (state, db_name, name, columnar);
        Err(DbError::BadRequest(format!(
            "Export format '{format}' needs a server built with the `export-arrow` feature"
        )))
    }
}

/// Sends what is written to it in pieces of [`Self::PIECE`]; the rest when
/// dropped. A piece the client no longer reads is an error, which stops the
/// export.
#[cfg(feature = "export-arrow")]
struct ChannelWriter {
    tx: tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    buf: Vec<u8>,
}

#[cfg(feature = "export-arrow")]
impl ChannelWriter {
    const PIECE: usize = 1 << 20;

    fn send(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let piece = bytes::Bytes::from(std::mem::replace(
            &mut self.buf,
            Vec::with_capacity(Self::PIECE),
        ));
        self.tx
            .blocking_send(Ok(piece))
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "client gone"))
    }
}

#[cfg(feature = "export-arrow")]
impl std::io::Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= Self::PIECE {
            self.send()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.send()
    }
}

#[cfg(feature = "export-arrow")]
impl Drop for ChannelWriter {
    fn drop(&mut self) {
        let _ = self.send();
    }
}

/// The typed format of an imported file: `?format=` when given (`jsonl`
/// and `json` mean none), else what its first bytes say.
#[cfg(feature = "export-arrow")]
fn typed_import_format(
    asked: Option<&str>,
    head: &[u8],
) -> Result<Option<crate::storage::arrow_import::ImportFormat>, DbError> {
    use crate::storage::arrow_import::ImportFormat;
    match asked {
        None => Ok(ImportFormat::sniff(head)),
        Some(f) if f.eq_ignore_ascii_case("jsonl") || f.eq_ignore_ascii_case("json") => Ok(None),
        Some(f) => ImportFormat::parse(f).map(Some).ok_or_else(|| {
            DbError::BadRequest(format!(
                "unknown import format '{f}': jsonl, parquet or arrow"
            ))
        }),
    }
}

/// Without the `export-arrow` feature: JSON lines only.
#[cfg(not(feature = "export-arrow"))]
fn typed_import_format(asked: Option<&str>, _head: &[u8]) -> Result<Option<()>, DbError> {
    match asked {
        None => Ok(None),
        Some(f) if f.eq_ignore_ascii_case("jsonl") || f.eq_ignore_ascii_case("json") => Ok(None),
        Some(f) => Err(DbError::BadRequest(format!(
            "import format '{f}' needs a build with the export-arrow feature"
        ))),
    }
}
