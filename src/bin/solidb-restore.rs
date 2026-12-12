#[path = "shared/password.rs"]
mod password;

use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

/// Records that named no target database/collection and could not be routed.
static SKIPPED_UNROUTABLE: AtomicU64 = AtomicU64::new(0);

/// One-shot warning when `-c` overrides a record's embedded collection.
static WARNED_COLLECTION_OVERRIDE: AtomicBool = AtomicBool::new(false);

/// Rows per POST to the columnar insert endpoint.
const MAX_COLUMNAR_ROWS_PER_INSERT: usize = 10_000;

/// Percent-encode a single URL path segment (RFC 3986 unreserved left alone).
fn path_seg(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Resolve the target database and collection for a record.
///
/// CLI flags are overrides: they win over the names embedded in the dump.
/// Returns `None` when neither the record nor the flags name a target.
fn resolve_target(record: &Value, args: &Args) -> Option<(String, String)> {
    let db = args.database.clone().or_else(|| {
        record
            .get("_database")
            .and_then(|s| s.as_str())
            .map(String::from)
    })?;
    let coll = args.collection.clone().or_else(|| {
        record
            .get("_collection")
            .and_then(|s| s.as_str())
            .map(String::from)
    })?;

    // Warn once when -c forces a different collection than the dump named.
    if let Some(ref override_coll) = args.collection {
        if let Some(embedded) = record.get("_collection").and_then(|s| s.as_str()) {
            if embedded != override_coll.as_str()
                && !WARNED_COLLECTION_OVERRIDE.swap(true, Ordering::Relaxed)
            {
                eprintln!(
                    "  {} -c/--collection overrides dump collection names \
                     (e.g. '{}' → '{}'); every record will land in that collection.",
                    "Warning:".yellow().bold(),
                    embedded,
                    override_coll
                );
            }
        }
    }

    Some((db, coll))
}

/// Classify a dump record as one of the control records solidb-dump emits
/// rather than a document to import.
///
/// A stored document always carries a `_key`, and no control record ever does
/// (document envelopes use `_type: "document"` with the payload nested under
/// `doc`). Requiring the absence of `_key` keeps a user document that happens
/// to have a field named `_type` from being mistaken for a control record.
fn control_record_type(record: &Value) -> Option<String> {
    if record.get("_key").is_some() {
        return None;
    }
    let t = record.get("_type")?.as_str()?;
    matches!(
        t,
        "collection"
            | "view"
            | "index"
            | "view_index"
            | "foreign_key"
            | "counter"
            | "field_rules"
            | "schema"
            | "document"
            | "columnar"
            | "columnar_row"
            | "columnar_index"
            | "blob_chunk"
    )
    .then(|| t.to_string())
}

/// Force every column's `indexed` flag off for columnar create.
///
/// Server create only stores the flag; real indexes must be created via
/// `columnar_index` records. Older dumps may still ship `indexed: true`.
fn sanitize_columnar_columns(columns: &Value) -> Value {
    match columns.as_array() {
        Some(arr) => Value::Array(
            arr.iter()
                .map(|c| {
                    let mut obj = c.as_object().cloned().unwrap_or_default();
                    obj.insert("indexed".to_string(), Value::Bool(false));
                    // Prefer create-endpoint field name `type` over `data_type`.
                    if !obj.contains_key("type") {
                        if let Some(dt) = obj.remove("data_type") {
                            obj.insert("type".to_string(), dt);
                        }
                    }
                    Value::Object(obj)
                })
                .collect(),
        ),
        None => Value::Array(vec![]),
    }
}

/// Records dropped because their collection matched `--exclude-collection`.
static EXCLUDED_RECORDS: AtomicU64 = AtomicU64::new(0);

/// Excluded collection names already announced, so the note prints once each
/// rather than once per record.
static ANNOUNCED_EXCLUSIONS: LazyLock<Mutex<BTreeSet<String>>> =
    LazyLock::new(|| Mutex::new(BTreeSet::new()));

/// Match a collection name against one `--exclude-collection` pattern.
///
/// Exact by default; `*` matches any run of characters, so `events_*` covers a
/// family of collections and `*` excludes everything. Deliberately not a full
/// glob — no `?`, no character classes — because a collection name is a plain
/// identifier and anything richer invites a pattern that quietly matches more
/// than the operator meant.
fn glob_match(pattern: &str, name: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == name;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let Some(mut rest) = name.strip_prefix(parts[0]) else {
        return false;
    };
    let last = parts.len() - 1;
    for (i, part) in parts.iter().enumerate().skip(1) {
        // Empty part: a trailing `*`, or two in a row. Both match anything left.
        if part.is_empty() {
            continue;
        }
        if i == last {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(idx) => rest = &rest[idx + part.len()..],
            None => return false,
        }
    }
    true
}

/// Resolve a record's target, dropping it if `--exclude-collection` matches.
///
/// The name matched is the one the *dump* carries, falling back to the
/// resolved target when the record names no collection of its own. That way
/// `--exclude-collection events` filters the dump's `events` records even when
/// `-c` is rewriting everything into one collection — the operator is
/// reasoning about what is in the file, not about what it will be renamed to.
///
/// Exclusion is not a failure: unlike an unroutable record it does not warn
/// per record and does not affect the exit status, because dropping these is
/// exactly what was asked for.
fn route(record: &Value, args: &Args) -> Option<(String, String)> {
    let (db, coll) = match resolve_target(record, args) {
        Some(t) => t,
        None => {
            note_unroutable();
            return None;
        }
    };

    if args.exclude_collection.is_empty() {
        return Some((db, coll));
    }

    let matched_against = record
        .get("_collection")
        .and_then(|v| v.as_str())
        .unwrap_or(coll.as_str());

    let Some(pattern) = args
        .exclude_collection
        .iter()
        .find(|p| glob_match(p, matched_against))
    else {
        return Some((db, coll));
    };

    EXCLUDED_RECORDS.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut announced) = ANNOUNCED_EXCLUSIONS.lock() {
        if announced.insert(matched_against.to_string()) {
            eprintln!(
                "  {} excluding {} (matched --exclude-collection {})",
                "Note:".yellow().bold(),
                matched_against.cyan(),
                pattern
            );
        }
    }
    None
}

/// Report a record that carries no routing metadata.
fn note_unroutable() {
    let seen = SKIPPED_UNROUTABLE.fetch_add(1, Ordering::Relaxed);
    if seen == 0 {
        eprintln!(
            "  {} record with no _database/_collection — skipping. This dump \
             predates the blob metadata fix; re-run solidb-dump with an updated \
             binary, or restore that collection on its own with -d/-c.",
            "Warning:".yellow().bold()
        );
    }
}

#[derive(Parser, Debug)]
#[command(name = "solidb-restore")]
#[command(
    about = "Import SoliDB database or collection from dump (JSONL, JSON Array, CSV, SQL INSERT statements).",
    long_about = None
)]
struct Args {
    /// Database host
    #[arg(short = 'H', long, default_value = "localhost")]
    host: String,

    /// Database port
    #[arg(short = 'P', long, default_value = "6745")]
    port: u16,

    /// URL scheme (http or https)
    #[arg(long, default_value = "http")]
    scheme: String,

    /// Input file (JSONL, JSON Array, CSV, or SQL INSERT statements)
    #[arg(short, long)]
    input: String,

    /// Override database name (use instead of name in dump)
    #[arg(short = 'd', long)]
    database: Option<String>,

    /// Override collection name (routes every record into this collection)
    #[arg(short = 'c', long)]
    collection: Option<String>,

    /// Skip these collections. Repeatable, and comma-separated values are
    /// accepted: `--exclude-collection a,b --exclude-collection c`.
    ///
    /// `*` matches any run of characters, so `--exclude-collection 'events_*'`
    /// drops a whole family (quote it so the shell does not expand it first).
    /// Matched against the collection name in the dump, so it still selects
    /// the right records when -c is rewriting the target. Excluded records are
    /// counted and reported, and do not affect the exit status.
    #[arg(long = "exclude-collection", value_delimiter = ',')]
    exclude_collection: Vec<String>,

    /// Create database if it doesn't exist
    #[arg(long)]
    create_database: bool,

    /// Drop existing collections before restore
    #[arg(long)]
    drop: bool,

    /// Upsert documents by `_key` instead of failing when a key already exists.
    /// Requires a server that accepts `?mode=upsert` on the import endpoint.
    /// Prefer `--drop` for a clean restore when possible.
    #[arg(long)]
    overwrite: bool,

    /// Do not fail the process when records lack routing metadata (legacy dumps).
    /// Failed imports still cause a non-zero exit.
    #[arg(long)]
    allow_skipped: bool,

    /// Username for authentication
    #[arg(short = 'u', long)]
    user: Option<String>,

    /// Password for authentication. Visible in `ps` and shell history:
    /// prefer SOLIDB_PASSWORD, --password-file, or the interactive prompt
    /// shown when -u is given without a password on a terminal.
    #[arg(short = 'p', long, conflicts_with = "password_file")]
    password: Option<String>,

    /// Read the password from this file (one trailing newline is ignored).
    #[arg(long)]
    password_file: Option<String>,

    /// SQL input only: how backslashes in '…' strings are read. `mysql`
    /// treats them as escapes; `postgres` and `sqlite` keep them literally
    /// (except in PostgreSQL's E'…' strings). `auto` picks mysql when the
    /// dump says it is one (a MySQL/MariaDB header, `/*!` or backticks).
    #[arg(long, default_value = "auto", value_parser = ["auto", "mysql", "postgres", "sqlite"])]
    sql_dialect: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    let scheme = args.scheme.to_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("Invalid --scheme '{}': expected http or https", args.scheme).into());
    }
    let base_url = format!("{}://{}:{}", scheme, args.host, args.port);

    // SOLIDB_PASSWORD alone does not imply a login: it may be exported for
    // other tools, and without -u there is no user to log in as.
    if args.user.is_none() && (args.password.is_some() || args.password_file.is_some()) {
        return Err("-u/--user is required when a password is given".into());
    }
    let password = match &args.user {
        Some(user) => password::resolve_password(
            args.password.as_deref(),
            args.password_file.as_deref(),
            Some(user),
        )?,
        None => None,
    };

    let token = match (&args.user, &password) {
        (None, _) => None,
        (Some(user), Some(password)) => {
            let login_url = format!("{}/auth/login", base_url);
            let client = reqwest::Client::new();
            eprintln!("Authenticating as user: {}", user);

            let response = client
                .post(&login_url)
                .json(&serde_json::json!({
                    "username": user,
                    "password": password
                }))
                .send()
                .await?;

            if !response.status().is_success() {
                return Err(format!("Authentication failed: {}", response.status()).into());
            }

            let login_data: Value = response.json().await?;
            if let Some(token) = login_data["token"].as_str() {
                Some(token.to_string())
            } else {
                return Err("Authentication response missing token".into());
            }
        }
        (Some(_), None) => {
            return Err(format!(
                "-u/--user needs a password: set {}, pass --password-file, or run on a \
                 terminal to be prompted",
                password::PASSWORD_ENV
            )
            .into());
        }
    };

    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(t) = token {
        let mut auth_val = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", t))?;
        auth_val.set_sensitive(true);
        headers.insert(reqwest::header::AUTHORIZATION, auth_val);
    }

    let client = reqwest::Client::builder()
        .default_headers(headers)
        .build()?;

    let file = File::open(&args.input)?;
    let metadata = file.metadata()?;
    let total_size = metadata.len();

    let pb = ProgressBar::new(total_size);
    pb.set_style(ProgressStyle::default_bar()
        .template("{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta})")
        .unwrap()
        .progress_chars("#>-"));

    let mut reader = BufReader::new(pb.wrap_read(file));

    let mut format = "csv";

    if args.input.to_lowercase().ends_with(".sql") {
        format = "sql";
    }

    if format == "csv" {
        let buf = reader.fill_buf()?;
        for &byte in buf {
            if !byte.is_ascii_whitespace() {
                if byte == b'[' {
                    format = "json_array";
                } else if byte == b'{' {
                    format = "jsonl";
                } else {
                    let start_idx = buf
                        .iter()
                        .position(|&b| !b.is_ascii_whitespace())
                        .unwrap_or(0);
                    if buf.len() >= start_idx + 6 {
                        let potential_insert = &buf[start_idx..start_idx + 6];
                        if potential_insert.eq_ignore_ascii_case(b"INSERT") {
                            format = "sql";
                        }
                    }
                }
                break;
            }
        }
    }

    let mut current_batch: Vec<Vec<u8>> = Vec::new();
    let mut current_batch_size = 0;
    let mut current_batch_meta: Option<(String, String)> = None;
    let max_batch_count = 20000;
    let max_batch_size = 25 * 1024 * 1024; // 25MB

    let mut initialized_collections: HashMap<String, bool> = HashMap::new();
    let mut columnar_batch = ColumnarBatch::default();
    let mut views = Vec::new();
    let mut view_indexes = Vec::new();
    let mut total_imported = 0;
    let mut total_failed = 0;

    if format == "csv" {
        let mut csv_reader = csv::ReaderBuilder::new()
            .has_headers(true)
            .from_reader(reader);

        for result in csv_reader.deserialize() {
            let record: HashMap<String, Value> = match result {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("Failed to parse CSV record: {}", e);
                    total_failed += 1;
                    continue;
                }
            };

            let doc = serde_json::to_value(record)?;
            process_doc(
                doc,
                &args,
                &client,
                &base_url,
                &mut current_batch,
                &mut current_batch_size,
                &mut current_batch_meta,
                max_batch_count,
                max_batch_size,
                &mut initialized_collections,
                &mut total_imported,
                &mut total_failed,
            )
            .await?;
        }
    } else if format == "sql" {
        let mysql = match args.sql_dialect.as_str() {
            "mysql" => true,
            "postgres" | "sqlite" => false,
            _ => looks_like_mysql(reader.fill_buf()?),
        };
        eprintln!(
            "Restoring from SQL INSERT statements (other statements are skipped; {} strings)...",
            if mysql { "MySQL" } else { "standard" }
        );
        let mut splitter = SqlSplitter {
            mysql,
            ..SqlSplitter::default()
        };
        let mut pending: Vec<String> = Vec::new();
        let mut line = String::new();
        let mut at_eof = false;
        while !at_eof {
            line.clear();
            at_eof = reader.read_line(&mut line)? == 0;
            if at_eof {
                splitter.finish(&mut pending);
            } else {
                splitter.feed(&line, &mut pending);
            }
            for stmt in pending.drain(..) {
                let insert = match parse_sql_insert(&stmt, mysql) {
                    Ok(Some(i)) => i,
                    Ok(None) => continue,
                    Err(e) => {
                        eprintln!("Skipping SQL statement: {}", e);
                        total_failed += 1;
                        continue;
                    }
                };
                for row in insert.rows {
                    let mut doc = serde_json::Map::with_capacity(row.len() + 1);
                    for (col, val) in insert.columns.iter().zip(row) {
                        doc.insert(col.clone(), val);
                    }
                    // The table names the collection unless --collection overrides it.
                    doc.insert(
                        "_collection".to_string(),
                        Value::String(insert.table.clone()),
                    );
                    process_doc(
                        Value::Object(doc),
                        &args,
                        &client,
                        &base_url,
                        &mut current_batch,
                        &mut current_batch_size,
                        &mut current_batch_meta,
                        max_batch_count,
                        max_batch_size,
                        &mut initialized_collections,
                        &mut total_imported,
                        &mut total_failed,
                    )
                    .await?;
                }
            }
        }
    } else if format == "json_array" {
        eprintln!("Warning: JSON Array format loads all data into memory. Not recommended for large restores.");
        let all_documents: Vec<Value> = serde_json::from_reader(reader)?;
        for doc in all_documents {
            process_doc(
                doc,
                &args,
                &client,
                &base_url,
                &mut current_batch,
                &mut current_batch_size,
                &mut current_batch_meta,
                max_batch_count,
                max_batch_size,
                &mut initialized_collections,
                &mut total_imported,
                &mut total_failed,
            )
            .await?;
        }
    } else {
        eprintln!("Restoring using streaming mode (JSONL/Mixed)...");
        let mut buffer = Vec::new();

        loop {
            let bytes_read = reader.read_until(b'\n', &mut buffer)?;
            if bytes_read == 0 {
                break;
            }

            let line_slice = if buffer.ends_with(b"\n") {
                &buffer[..buffer.len() - 1]
            } else {
                &buffer
            };
            if line_slice.iter().all(|b| b.is_ascii_whitespace()) {
                buffer.clear();
                continue;
            }

            match serde_json::from_slice::<Value>(line_slice) {
                Ok(doc) => {
                    let record_type = control_record_type(&doc);

                    match record_type.as_deref() {
                        Some("view") => {
                            if let Some((db, name)) = route(&doc, &args) {
                                if args.collection.is_some() {
                                    return Err("Cannot redirect a view with --collection".into());
                                }
                                let request = view_request(&name, &doc)?;
                                views.push((db, name, request));
                            }
                            buffer.clear();
                            continue;
                        }
                        Some("columnar") => {
                            flush_columnar_batch(
                                &mut columnar_batch,
                                &client,
                                &base_url,
                                &mut total_imported,
                                &mut total_failed,
                            )
                            .await?;
                            process_columnar_record(
                                doc,
                                &args,
                                &client,
                                &base_url,
                                &mut initialized_collections,
                                &mut total_failed,
                            )
                            .await?;
                            buffer.clear();
                            continue;
                        }
                        Some("columnar_index") => {
                            process_columnar_index_record(
                                doc,
                                &args,
                                &client,
                                &base_url,
                                &mut total_imported,
                                &mut total_failed,
                            )
                            .await?;
                            buffer.clear();
                            continue;
                        }
                        Some("columnar_row") => {
                            let Some(target) = route(&doc, &args) else {
                                buffer.clear();
                                continue;
                            };
                            if columnar_batch.target.as_ref() != Some(&target) {
                                flush_columnar_batch(
                                    &mut columnar_batch,
                                    &client,
                                    &base_url,
                                    &mut total_imported,
                                    &mut total_failed,
                                )
                                .await?;
                                columnar_batch.target = Some(target);
                            }
                            let row = doc
                                .get("row")
                                .filter(|row| row.is_object())
                                .ok_or("Malformed columnar_row envelope: expected a row object")?;
                            columnar_batch.rows.push(row.clone());
                            if columnar_batch.rows.len() >= MAX_COLUMNAR_ROWS_PER_INSERT {
                                flush_columnar_batch(
                                    &mut columnar_batch,
                                    &client,
                                    &base_url,
                                    &mut total_imported,
                                    &mut total_failed,
                                )
                                .await?;
                            }
                            buffer.clear();
                            continue;
                        }
                        Some("document") => {
                            // Envelope: routing on the outer record, payload in `doc`.
                            // Do not merge routing into the payload — user documents
                            // may legitimately store fields named `_database` etc.
                            let Some((db, coll)) = route(&doc, &args) else {
                                buffer.clear();
                                continue;
                            };
                            let payload = doc
                                .get("doc")
                                .filter(|value| value.is_object())
                                .cloned()
                                .ok_or("Malformed document envelope: expected a doc object")?;
                            let collection_type =
                                doc.get("_collectionType").and_then(|v| v.as_str());
                            let shard_config = doc.get("_shardConfig");
                            process_doc_routed(
                                payload,
                                &db,
                                &coll,
                                collection_type,
                                shard_config,
                                &args,
                                &client,
                                &base_url,
                                &mut current_batch,
                                &mut current_batch_size,
                                &mut current_batch_meta,
                                max_batch_count,
                                max_batch_size,
                                &mut initialized_collections,
                                &mut total_imported,
                                &mut total_failed,
                            )
                            .await?;
                            buffer.clear();
                            continue;
                        }
                        _ => {}
                    }

                    if record_type.as_deref() == Some("collection") {
                        if let Some((db, coll)) = current_batch_meta.clone() {
                            flush_batch(
                                &mut current_batch,
                                &mut current_batch_size,
                                &client,
                                &base_url,
                                &db,
                                &coll,
                                args.overwrite,
                                &mut total_imported,
                                &mut total_failed,
                            )
                            .await?;
                            current_batch_meta = None;
                        }
                        process_collection_record(
                            doc,
                            &args,
                            &client,
                            &base_url,
                            &mut initialized_collections,
                        )
                        .await?;
                        buffer.clear();
                        continue;
                    }

                    // Declared once every document is in: see
                    // `declare_foreign_keys`.
                    if record_type.as_deref() == Some("foreign_key") {
                        if let Some((db, coll)) = resolve_target(&doc, &args) {
                            hold_foreign_key(&db, &coll, doc, true);
                        }
                        buffer.clear();
                        continue;
                    }

                    // Declared once every document is in, like a foreign
                    // key: the documents hold their numbers, which a
                    // counter already on the target would refuse.
                    if record_type.as_deref() == Some("counter") {
                        if let Some((db, coll)) = resolve_target(&doc, &args) {
                            hold_counter(&client, &base_url, &db, &coll, doc).await;
                        }
                        buffer.clear();
                        continue;
                    }

                    // Declared once every document is in: a document stored
                    // before a rule or a schema existed is not held to it.
                    if matches!(record_type.as_deref(), Some("field_rules" | "schema")) {
                        if let Some((db, coll)) = resolve_target(&doc, &args) {
                            VALIDATIONS
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push((db, coll, doc));
                        }
                        buffer.clear();
                        continue;
                    }

                    if record_type.as_deref() == Some("view_index") {
                        view_indexes.push(doc);
                        buffer.clear();
                        continue;
                    }
                    if record_type.as_deref() == Some("index") {
                        if let Some((db, coll)) = current_batch_meta.clone() {
                            flush_batch(
                                &mut current_batch,
                                &mut current_batch_size,
                                &client,
                                &base_url,
                                &db,
                                &coll,
                                args.overwrite,
                                &mut total_imported,
                                &mut total_failed,
                            )
                            .await?;
                        }
                        process_index_record(
                            doc,
                            &args,
                            &client,
                            &base_url,
                            &mut initialized_collections,
                            &mut total_imported,
                            &mut total_failed,
                        )
                        .await?;
                        buffer.clear();
                        continue;
                    }

                    let is_blob_chunk = record_type.as_deref() == Some("blob_chunk");

                    if is_blob_chunk {
                        if let Some(data_len) = doc.get("_data_length").and_then(|v| v.as_u64()) {
                            let mut data_buffer = vec![0u8; data_len as usize];
                            reader.read_exact(&mut data_buffer).map_err(|e| {
                                format!(
                                    "Truncated dump: expected {} bytes of blob data for key '{}' \
                                     chunk {}: {}",
                                    data_len,
                                    doc.get("_doc_key").and_then(|v| v.as_str()).unwrap_or("?"),
                                    doc.get("_chunk_index")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(0),
                                    e
                                )
                            })?;

                            let mut newline_buf = [0u8; 1];
                            reader.read_exact(&mut newline_buf)?;
                            if newline_buf[0] != b'\n' {
                                return Err(format!(
                                    "Misframed dump: expected newline after {} bytes of blob data \
                                     for key '{}' chunk {}, found byte 0x{:02x}",
                                    data_len,
                                    doc.get("_doc_key").and_then(|v| v.as_str()).unwrap_or("?"),
                                    doc.get("_chunk_index")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(0),
                                    newline_buf[0]
                                )
                                .into());
                            }

                            process_blob_chunk(
                                doc,
                                data_buffer,
                                &args,
                                &client,
                                &base_url,
                                &mut current_batch,
                                &mut current_batch_size,
                                &mut current_batch_meta,
                                max_batch_count,
                                max_batch_size,
                                &mut initialized_collections,
                                &mut total_imported,
                                &mut total_failed,
                            )
                            .await?;
                        } else {
                            return Err(
                                "Malformed blob_chunk: missing or invalid _data_length".into()
                            );
                        }
                    } else {
                        process_doc(
                            doc,
                            &args,
                            &client,
                            &base_url,
                            &mut current_batch,
                            &mut current_batch_size,
                            &mut current_batch_meta,
                            max_batch_count,
                            max_batch_size,
                            &mut initialized_collections,
                            &mut total_imported,
                            &mut total_failed,
                        )
                        .await?;
                    }
                }
                Err(e) => {
                    eprintln!("Failed to parse line: {}", e);
                    total_failed += 1;
                }
            }
            buffer.clear();
        }
    }

    if !current_batch.is_empty() {
        if let Some((db, coll)) = &current_batch_meta {
            flush_batch(
                &mut current_batch,
                &mut current_batch_size,
                &client,
                &base_url,
                db,
                coll,
                args.overwrite,
                &mut total_imported,
                &mut total_failed,
            )
            .await?;
        }
    }
    flush_columnar_batch(
        &mut columnar_batch,
        &client,
        &base_url,
        &mut total_imported,
        &mut total_failed,
    )
    .await?;

    declare_foreign_keys(&client, &base_url, &mut total_imported, &mut total_failed).await;
    declare_counters(&client, &base_url, &mut total_imported, &mut total_failed).await;
    declare_validations(&client, &base_url, &mut total_imported, &mut total_failed).await;

    // Build derived collections only once all sources and validations are in place.
    if total_failed == 0 {
        for (db, name, request) in views {
            if args.create_database {
                create_database_if_not_exists(
                    &client,
                    &base_url,
                    &db,
                    &mut initialized_collections,
                )
                .await?;
            }
            let url = format!("{base_url}/_api/database/{}", path_seg(&db));
            if args.drop
                && request["query"]
                    .as_str()
                    .is_some_and(|q| q.starts_with("CREATE MATERIALIZED VIEW"))
            {
                let response = client
                    .delete(format!("{url}/materialized-view/{}", path_seg(&name)))
                    .send()
                    .await?;
                if response.status().as_u16() != 404 {
                    response.error_for_status()?;
                }
            }
            client
                .post(format!("{url}/cursor"))
                .json(&request)
                .send()
                .await?
                .error_for_status()?;
            total_imported += 1;
        }
        for record in view_indexes {
            process_index_record(
                record,
                &args,
                &client,
                &base_url,
                &mut initialized_collections,
                &mut total_imported,
                &mut total_failed,
            )
            .await?;
        }
    }
    eprintln!("  → {} items imported", total_imported.to_string().green());
    if total_failed > 0 {
        eprintln!("  → {} items failed", total_failed.to_string().red());
    }
    let skipped = SKIPPED_UNROUTABLE.load(Ordering::Relaxed);
    if skipped > 0 {
        eprintln!(
            "  → {} items skipped (no target collection in dump)",
            skipped.to_string().yellow()
        );
    }
    let excluded = EXCLUDED_RECORDS.load(Ordering::Relaxed);
    if excluded > 0 {
        let names = ANNOUNCED_EXCLUSIONS
            .lock()
            .map(|n| n.iter().cloned().collect::<Vec<_>>().join(", "))
            .unwrap_or_default();
        eprintln!(
            "  → {} items excluded ({})",
            excluded.to_string().yellow(),
            names
        );
    } else if !args.exclude_collection.is_empty() {
        // A typo'd pattern silently restores everything, which is the opposite
        // of what was asked for. Say so rather than reporting a clean run.
        eprintln!(
            "  {} --exclude-collection {:?} matched nothing in this dump",
            "Warning:".yellow().bold(),
            args.exclude_collection
        );
    }

    if total_failed > 0 {
        return Err(format!("Restore finished with {} failed item(s)", total_failed).into());
    }
    if skipped > 0 && !args.allow_skipped {
        return Err(format!(
            "Restore skipped {} unroutable record(s); re-dump with a current solidb-dump, \
             pass -d/-c, or use --allow-skipped",
            skipped
        )
        .into());
    }

    eprintln!("✓ Restore completed");
    Ok(())
}

fn view_request(name: &str, record: &Value) -> Result<Value, Box<dyn std::error::Error>> {
    match record["kind"].as_str() {
        Some("graph") => Ok(
            serde_json::json!({"query":"RETURN CREATE_GRAPH(@name, @spec)", "bindVars":{"name":name,"spec":record["spec"]},"cache":false}),
        ),
        Some("search") => Ok(
            serde_json::json!({"query":"RETURN CREATE_VIEW(@name, @spec)", "bindVars":{"name":name,"spec":record["spec"]},"cache":false}),
        ),
        Some("materialized") => {
            let source = record["source"]
                .as_str()
                .ok_or("View lacks a source query")?;
            let schedule = record["schedule"]
                .as_str()
                .map(|s| format!(" REFRESH {}", Value::String(s.into())))
                .unwrap_or_default();
            let text = format!(
                "CREATE MATERIALIZED VIEW `{}`{schedule} AS {source}",
                name.replace('`', "``")
            );
            let parsed = solidb::sdbql::parse(&text)?;
            let clause = parsed
                .create_materialized_view_clause
                .ok_or("Invalid view declaration")?;
            if clause.name != name
                || clause.query.has_mutations()
                || clause.refresh_schedule.as_deref() != record["schedule"].as_str()
            {
                return Err("Invalid materialized view in dump".into());
            }
            Ok(serde_json::json!({"query":text,"cache":false}))
        }
        _ => Err("Unknown view type in dump".into()),
    }
}

use std::io::Read;

#[derive(Default)]
struct ColumnarBatch {
    target: Option<(String, String)>,
    rows: Vec<Value>,
}

async fn process_columnar_record(
    record: Value,
    args: &Args,
    client: &reqwest::Client,
    base_url: &str,
    initialized_cols: &mut HashMap<String, bool>,
    total_failed: &mut u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((db, coll)) = route(&record, args) else {
        return Ok(());
    };

    if args.create_database {
        create_database_if_not_exists(client, base_url, &db, initialized_cols).await?;
    }

    if args.drop {
        let url = format!(
            "{}/_api/database/{}/columnar/{}",
            base_url,
            path_seg(&db),
            path_seg(&coll)
        );
        let response = client.delete(&url).send().await?;
        if response.status().as_u16() != 404 {
            response.error_for_status()?;
        }
    }

    let url = format!("{}/_api/database/{}/columnar", base_url, path_seg(&db));
    let columns = sanitize_columnar_columns(
        &record
            .get("columns")
            .cloned()
            .unwrap_or_else(|| Value::Array(vec![])),
    );
    let payload = serde_json::json!({
        "name": coll,
        "columns": columns,
        "compression": record.get("compression").cloned().unwrap_or(Value::Null),
    });

    let response = client.post(&url).json(&payload).send().await?;
    let status = response.status();
    if status.is_success() {
        if let Some(seconds) = record["retention_secs"].as_u64() {
            client
                .put(format!("{url}/{}/retention", path_seg(&coll)))
                .json(&serde_json::json!({"seconds":seconds}))
                .send()
                .await?
                .error_for_status()?;
        }
    } else if args.drop || status.as_u16() != 409 {
        let body = response.text().await.unwrap_or_default();
        eprintln!(
            "  {} failed to create columnar collection {}/{}: {} {}",
            "Warning:".yellow().bold(),
            db,
            coll,
            status,
            body
        );
        *total_failed += 1;
    }

    initialized_cols.insert(format!("{}/{}", db, coll), true);
    Ok(())
}

async fn process_columnar_index_record(
    record: Value,
    args: &Args,
    client: &reqwest::Client,
    base_url: &str,
    total_imported: &mut u64,
    total_failed: &mut u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((db, coll)) = route(&record, args) else {
        return Ok(());
    };

    let url = format!(
        "{}/_api/database/{}/columnar/{}/index",
        base_url,
        path_seg(&db),
        path_seg(&coll)
    );
    let payload = serde_json::json!({
        "column": record.get("column").cloned().unwrap_or(Value::Null),
        "index_type": record.get("index_type").cloned().unwrap_or(Value::Null),
    });

    let response = client.post(&url).json(&payload).send().await?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    // 409 / "already has an index" is acceptable on re-run without --drop.
    // It is NOT expected on a fresh create after sanitize_columnar_columns.
    if status.is_success() || status.as_u16() == 409 || body.contains("already has an index") {
        *total_imported += 1;
    } else {
        eprintln!(
            "  {} failed to create columnar index on {}/{}.{}: {} {}",
            "Warning:".yellow().bold(),
            db,
            coll,
            record
                .get("column")
                .and_then(|v| v.as_str())
                .unwrap_or("<unknown>"),
            status,
            body
        );
        *total_failed += 1;
    }
    Ok(())
}

async fn flush_columnar_batch(
    batch: &mut ColumnarBatch,
    client: &reqwest::Client,
    base_url: &str,
    total_imported: &mut u64,
    total_failed: &mut u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((db, coll)) = batch.target.clone() else {
        batch.rows.clear();
        return Ok(());
    };
    if batch.rows.is_empty() {
        return Ok(());
    }

    let url = format!(
        "{}/_api/database/{}/columnar/{}/insert",
        base_url,
        path_seg(&db),
        path_seg(&coll)
    );
    let count = batch.rows.len();
    let response = client
        .post(&url)
        .json(&serde_json::json!({ "rows": batch.rows }))
        .send()
        .await?;

    if response.status().is_success() {
        let result: Value = response.json().await?;
        if result["inserted"].as_u64() != Some(count as u64) {
            return Err(format!(
                "Unconfirmed columnar batch for {db}/{coll}: expected {count} rows"
            )
            .into());
        }
        *total_imported += count as u64;
    } else {
        eprintln!(
            "  {} columnar insert into {}/{} failed: {}",
            "Warning:".yellow().bold(),
            db,
            coll,
            response.status()
        );
        *total_failed += count as u64;
    }

    batch.rows.clear();
    Ok(())
}

async fn process_collection_record(
    record: Value,
    args: &Args,
    client: &reqwest::Client,
    base_url: &str,
    initialized_cols: &mut HashMap<String, bool>,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((db, coll)) = route(&record, args) else {
        return Ok(());
    };

    let key = format!("{}/{}", db, coll);
    if initialized_cols.contains_key(&key) {
        return Ok(());
    }

    if args.create_database {
        create_database_if_not_exists(client, base_url, &db, initialized_cols).await?;
    }

    let shard_config = record.get("_shardConfig");
    let collection_type = record.get("_collectionType").and_then(|v| v.as_str());
    ensure_collection_exists(
        client,
        base_url,
        &db,
        &coll,
        shard_config,
        collection_type,
        args.drop,
    )
    .await?;

    let mut settings = serde_json::json!({});
    for flag in ["versioning", "autoIndex"] {
        if let Some(v) = record[flag].as_bool() {
            settings[flag] = Value::Bool(v);
        }
    }
    if settings != serde_json::json!({}) {
        client
            .put(format!(
                "{base_url}/_api/database/{}/collection/{}/properties",
                path_seg(&db),
                path_seg(&coll)
            ))
            .json(&settings)
            .send()
            .await?
            .error_for_status()?;
    }
    // POST /collection only honours `type` for blob collections, and does not
    // honour it at all when the collection already exists (409). Setting the
    // type explicitly is the only way "edge" and "timeseries" survive.
    if let Some(ctype) = collection_type {
        if ctype != "document" {
            let url = format!(
                "{}/_api/database/{}/collection/{}/properties",
                base_url,
                path_seg(&db),
                path_seg(&coll)
            );
            let mut payload = serde_json::json!({ "type": ctype });
            if let Some(config) = shard_config {
                if let Some(num_shards) = config.get("num_shards") {
                    payload["numShards"] = num_shards.clone();
                }
                if let Some(rf) = config.get("replication_factor") {
                    payload["replicationFactor"] = rf.clone();
                }
            }
            let response = client.put(&url).json(&payload).send().await?;
            if !response.status().is_success() {
                eprintln!(
                    "  {} could not set type '{}' on {}/{}: {}",
                    "Warning:".yellow().bold(),
                    ctype,
                    db,
                    coll,
                    response.status()
                );
            }
        }
    }

    initialized_cols.insert(key, true);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn process_index_record(
    record: Value,
    args: &Args,
    client: &reqwest::Client,
    base_url: &str,
    initialized_cols: &mut HashMap<String, bool>,
    total_imported: &mut u64,
    total_failed: &mut u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((db, coll)) = route(&record, args) else {
        return Ok(());
    };

    let key = format!("{}/{}", db, coll);
    if record["_type"] != "view_index" && !initialized_cols.contains_key(&key) {
        if args.create_database {
            create_database_if_not_exists(client, base_url, &db, initialized_cols).await?;
        }
        let collection_type = record.get("_collectionType").and_then(|v| v.as_str());
        ensure_collection_exists(
            client,
            base_url,
            &db,
            &coll,
            None,
            collection_type,
            args.drop,
        )
        .await?;
        initialized_cols.insert(key, true);
    }

    let kind = record
        .get("_index_kind")
        .and_then(|v| v.as_str())
        .unwrap_or("persistent");

    let db_enc = path_seg(&db);
    let coll_enc = path_seg(&coll);

    let (url, payload) = match kind {
        "geo" => {
            let url = format!("{}/_api/database/{}/geo/{}", base_url, db_enc, coll_enc);
            let payload = serde_json::json!({
                "name": record.get("name").cloned().unwrap_or(Value::Null),
                "field": record.get("field").cloned().unwrap_or(Value::Null),
            });
            (url, payload)
        }
        "ttl" => {
            let url = format!("{}/_api/database/{}/ttl/{}", base_url, db_enc, coll_enc);
            let payload = serde_json::json!({
                "name": record.get("name").cloned().unwrap_or(Value::Null),
                "field": record.get("field").cloned().unwrap_or(Value::Null),
                "expire_after_seconds": record
                    .get("expire_after_seconds")
                    .cloned()
                    .unwrap_or(Value::Null),
            });
            (url, payload)
        }
        "vector" => {
            let url = format!("{}/_api/database/{}/vector/{}", base_url, db_enc, coll_enc);
            let mut payload = serde_json::json!({
                "name": record.get("name").cloned().unwrap_or(Value::Null),
                "field": record.get("field").cloned().unwrap_or(Value::Null),
                "dimension": record.get("dimension").cloned().unwrap_or(Value::Null),
            });
            if let Some(metric) = record.get("metric") {
                payload["metric"] = metric.clone();
            }
            if let Some(m) = record.get("m") {
                if !m.is_null() {
                    payload["m"] = m.clone();
                }
            }
            for key in [
                "multivector",
                "embedding_source",
                "embedding_provider",
                "embedding_model",
            ] {
                if let Some(value) = record.get(key).filter(|v| !v.is_null()) {
                    payload[key] = value.clone();
                }
            }
            if let Some(ef) = record.get("ef_construction") {
                if !ef.is_null() {
                    payload["ef_construction"] = ef.clone();
                }
            }
            if let Some(q) = record.get("quantization") {
                payload["quantization"] = q.clone();
            }
            (url, payload)
        }
        other => {
            let url = format!("{}/_api/database/{}/index/{}", base_url, db_enc, coll_enc);
            let mut payload = serde_json::json!({
                "name": record.get("name").cloned().unwrap_or(Value::Null),
                "type": other,
                "unique": record.get("unique").cloned().unwrap_or(Value::Bool(false)),
            });
            if let Some(fields) = record.get("fields") {
                payload["fields"] = fields.clone();
            }
            if let Some(field) = record.get("field") {
                payload["field"] = field.clone();
            }
            // Fulltext options; a dump made before they existed has neither,
            // and the index is recreated with the defaults as before.
            for key in ["min_length", "fold_accents", "sparse"] {
                if let Some(v) = record.get(key).filter(|v| !v.is_null()) {
                    payload[key] = v.clone();
                }
            }
            (url, payload)
        }
    };

    let response = client.post(&url).json(&payload).send().await?;
    let status = response.status();
    if status.is_success() || status.as_u16() == 409 {
        *total_imported += 1;
    } else {
        let body = response.text().await.unwrap_or_default();
        // Edge collections sometimes report duplicate indexes as 400.
        if body.to_lowercase().contains("already exists") {
            *total_imported += 1;
        } else {
            eprintln!(
                "  Failed to create {} index '{}' on {}/{}: {} {}",
                kind,
                record
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("<unknown>"),
                db,
                coll,
                status,
                body
            );
            *total_failed += 1;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn process_blob_chunk(
    header_doc: Value,
    data: Vec<u8>,
    args: &Args,
    client: &reqwest::Client,
    base_url: &str,
    batch: &mut Vec<Vec<u8>>,
    batch_size: &mut usize,
    batch_meta: &mut Option<(String, String)>,
    max_count: usize,
    max_size: usize,
    initialized_cols: &mut HashMap<String, bool>,
    total_imported: &mut u64,
    total_failed: &mut u64,
) -> Result<(), Box<dyn std::error::Error>> {
    // The chunk's payload bytes were already consumed by the caller, so the
    // stream stays framed whether or not this record is imported.
    let Some((db, coll)) = route(&header_doc, args) else {
        return Ok(());
    };

    let key = format!("{}/{}", db, coll);
    if !initialized_cols.contains_key(&key) {
        if args.create_database {
            create_database_if_not_exists(client, base_url, &db, initialized_cols).await?;
        }
        let shard_config = header_doc.get("_shardConfig");
        let collection_type = header_doc.get("_collectionType").and_then(|v| v.as_str());
        ensure_collection_exists(
            client,
            base_url,
            &db,
            &coll,
            shard_config,
            collection_type,
            args.drop,
        )
        .await?;
        initialized_cols.insert(key.clone(), true);
    }

    if let Some((curr_db, curr_coll)) = batch_meta {
        if curr_db != &db || curr_coll != &coll {
            flush_batch(
                batch,
                batch_size,
                client,
                base_url,
                curr_db,
                curr_coll,
                args.overwrite,
                total_imported,
                total_failed,
            )
            .await?;
            *batch_meta = None;
        }
    }

    if batch_meta.is_none() {
        *batch_meta = Some((db.clone(), coll.clone()));
    }

    // One acknowledgement per chunk, including its binary body.
    let mut record = serde_json::to_vec(&header_doc)?;
    record.push(b'\n');
    record.extend_from_slice(&data);
    *batch_size += record.len();
    batch.push(record);

    if batch.len() >= max_count || *batch_size >= max_size {
        if let Some((curr_db, curr_coll)) = batch_meta {
            flush_batch(
                batch,
                batch_size,
                client,
                base_url,
                curr_db,
                curr_coll,
                args.overwrite,
                total_imported,
                total_failed,
            )
            .await?;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn process_doc(
    doc: Value,
    args: &Args,
    client: &reqwest::Client,
    base_url: &str,
    batch: &mut Vec<Vec<u8>>,
    batch_size: &mut usize,
    batch_meta: &mut Option<(String, String)>,
    max_count: usize,
    max_size: usize,
    initialized_cols: &mut HashMap<String, bool>,
    total_imported: &mut u64,
    total_failed: &mut u64,
) -> Result<(), Box<dyn std::error::Error>> {
    // Legacy flat records: routing fields live on the same object as user data.
    let Some((db, coll)) = route(&doc, args) else {
        return Ok(());
    };
    let collection_type = doc
        .get("_collectionType")
        .and_then(|v| v.as_str())
        .map(String::from);
    let shard_config = doc.get("_shardConfig").cloned();

    let mut clean_doc = doc;
    if let Some(obj) = clean_doc.as_object_mut() {
        obj.remove("_database");
        obj.remove("_collection");
        obj.remove("_shardConfig");
        obj.remove("_collectionType");
    }

    process_doc_routed(
        clean_doc,
        &db,
        &coll,
        collection_type.as_deref(),
        shard_config.as_ref(),
        args,
        client,
        base_url,
        batch,
        batch_size,
        batch_meta,
        max_count,
        max_size,
        initialized_cols,
        total_imported,
        total_failed,
    )
    .await
}

/// Import a document whose target collection is already known.
///
/// Used by envelope dumps (routing is outside the payload) and by the legacy
/// flat path after routing fields have been stripped.
#[allow(clippy::too_many_arguments)]
async fn process_doc_routed(
    clean_doc: Value,
    db: &str,
    coll: &str,
    collection_type: Option<&str>,
    shard_config: Option<&Value>,
    args: &Args,
    client: &reqwest::Client,
    base_url: &str,
    batch: &mut Vec<Vec<u8>>,
    batch_size: &mut usize,
    batch_meta: &mut Option<(String, String)>,
    max_count: usize,
    max_size: usize,
    initialized_cols: &mut HashMap<String, bool>,
    total_imported: &mut u64,
    total_failed: &mut u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let key = format!("{}/{}", db, coll);
    if !initialized_cols.contains_key(&key) {
        if args.create_database {
            create_database_if_not_exists(client, base_url, db, initialized_cols).await?;
        }
        ensure_collection_exists(
            client,
            base_url,
            db,
            coll,
            shard_config,
            collection_type,
            args.drop,
        )
        .await?;
        initialized_cols.insert(key.clone(), true);
    }

    if let Some((curr_db, curr_coll)) = batch_meta {
        if curr_db != db || curr_coll != coll {
            flush_batch(
                batch,
                batch_size,
                client,
                base_url,
                curr_db,
                curr_coll,
                args.overwrite,
                total_imported,
                total_failed,
            )
            .await?;
            *batch_meta = None;
        }
    }

    if batch_meta.is_none() {
        *batch_meta = Some((db.to_string(), coll.to_string()));
    }

    let doc_bytes = serde_json::to_vec(&clean_doc)?;
    *batch_size += doc_bytes.len();
    batch.push(doc_bytes);

    if batch.len() >= max_count || *batch_size >= max_size {
        if let Some((curr_db, curr_coll)) = batch_meta {
            flush_batch(
                batch,
                batch_size,
                client,
                base_url,
                curr_db,
                curr_coll,
                args.overwrite,
                total_imported,
                total_failed,
            )
            .await?;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn flush_batch(
    batch: &mut Vec<Vec<u8>>,
    batch_size: &mut usize,
    client: &reqwest::Client,
    base_url: &str,
    db: &str,
    coll: &str,
    overwrite: bool,
    total_imported: &mut u64,
    total_failed: &mut u64,
) -> Result<(), Box<dyn std::error::Error>> {
    if batch.is_empty() {
        return Ok(());
    }

    let mut url = format!(
        "{}/_api/database/{}/collection/{}/import",
        base_url,
        path_seg(db),
        path_seg(coll)
    );
    // The documents keep their creation and update times (card #1185); a
    // server before that option ignores it and stamps them now.
    if overwrite {
        url.push_str("?mode=upsert");
    } else {
        url.push_str("?timestamps=keep");
    }

    let mut jsonl_data = Vec::with_capacity(*batch_size + batch.len());
    for doc_bytes in batch.iter() {
        jsonl_data.extend_from_slice(doc_bytes);
        jsonl_data.push(b'\n');
    }

    let part = reqwest::multipart::Part::bytes(jsonl_data)
        .file_name("restore.jsonl")
        .mime_str("application/x-ndjson")?;

    let form = reqwest::multipart::Form::new().part("file", part);

    let response = client.post(&url).multipart(form).send().await?;

    if !response.status().is_success() {
        eprintln!("  Batch failed: {}", response.status());
        *total_failed += batch.len() as u64;
    } else {
        let result: Value = response.json().await?;
        let imported = result
            .get("count")
            .and_then(|v| v.as_u64())
            .or_else(|| result.get("imported").and_then(|v| v.as_u64()))
            .ok_or("Unconfirmed batch: missing import count")?;
        let failed = match result.get("failed") {
            Some(n) => n.as_u64().ok_or("Invalid failed count")?,
            None => 0,
        };
        if imported.checked_add(failed) != Some(batch.len() as u64) {
            return Err(format!(
                "Unconfirmed batch for {db}/{coll}: sent {}, imported {imported}, failed {failed}",
                batch.len()
            )
            .into());
        }
        *total_imported += imported;
        *total_failed += failed;
    }

    batch.clear();
    *batch_size = 0;
    Ok(())
}

async fn ensure_collection_exists(
    client: &reqwest::Client,
    base_url: &str,
    database: &str,
    collection: &str,
    shard_config: Option<&Value>,
    collection_type: Option<&str>,
    drop: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if drop {
        // A collection that others refer to cannot be dropped: its keys are
        // set aside and declared again at the end.
        release_foreign_keys(client, base_url, database, collection).await;
        let url = format!(
            "{}/_api/database/{}/collection/{}",
            base_url,
            path_seg(database),
            path_seg(collection)
        );
        let response = client.delete(&url).send().await?;
        if response.status().as_u16() != 404 {
            response.error_for_status()?;
        }
    }

    let url = format!(
        "{}/_api/database/{}/collection",
        base_url,
        path_seg(database)
    );
    let mut create_payload = serde_json::json!({ "name": collection });

    if let Some(config) = shard_config {
        if let Some(num_shards) = config.get("num_shards") {
            create_payload["numShards"] = num_shards.clone();
        }
        if let Some(replication_factor) = config.get("replication_factor") {
            create_payload["replicationFactor"] = replication_factor.clone();
        }
        if let Some(shard_key) = config.get("shard_key") {
            create_payload["shardKey"] = shard_key.clone();
        }
        if let Some(zones) = config.get("zones").filter(|v| !v.is_null()) {
            create_payload["zones"] = zones.clone();
        }
    }

    if let Some(ctype) = collection_type {
        create_payload["type"] = serde_json::Value::String(ctype.to_string());
    }

    // Type is also set via PUT .../properties for non-document collections
    // (see process_collection_record). Blob is honoured on create.

    let response = client.post(&url).json(&create_payload).send().await?;
    if !response.status().is_success() && (drop || response.status().as_u16() != 409) {
        return Err(format!(
            "Failed to create collection {collection}: {}",
            response.status()
        )
        .into());
    }
    Ok(())
}

/// Foreign keys to declare once the data is in: `(database, collection,
/// definition)`. Those read from the dump come first and win over those
/// set aside by `--drop`.
static FOREIGN_KEYS: std::sync::Mutex<Vec<(String, String, Value)>> =
    std::sync::Mutex::new(Vec::new());

fn hold_foreign_key(database: &str, collection: &str, key: Value, from_dump: bool) {
    let mut held = FOREIGN_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    let same = |(db, coll, other): &(String, String, Value)| {
        db == database && coll == collection && other["name"] == key["name"]
    };
    match held.iter().position(same) {
        Some(at) if from_dump => held[at].2 = key,
        Some(_) => {}
        None => held.push((database.to_string(), collection.to_string(), key)),
    }
}

/// Before `collection` is dropped: remove the foreign keys declared on it
/// and those of other collections that refer to it, keeping them for
/// [`declare_foreign_keys`]. Silent on a server without foreign keys.
async fn release_foreign_keys(
    client: &reqwest::Client,
    base_url: &str,
    database: &str,
    collection: &str,
) {
    let keys_url = |coll: &str| {
        format!(
            "{}/_api/database/{}/collection/{}/foreign-keys",
            base_url,
            path_seg(database),
            path_seg(coll)
        )
    };
    let Ok(resp) = client.get(keys_url(collection)).send().await else {
        return;
    };
    if !resp.status().is_success() {
        return;
    }
    let Ok(body) = resp.json::<Value>().await else {
        return;
    };
    let own = body["foreign_keys"].as_array().into_iter().flatten();
    let referring = body["referenced_by"].as_array().into_iter().flatten();
    let all = own
        .map(|key| (collection.to_string(), key))
        .chain(referring.filter_map(|key| Some((key["collection"].as_str()?.to_string(), key))));
    for (child, key) in all {
        let Some(name) = key["name"].as_str() else {
            continue;
        };
        let url = format!("{}/{}", keys_url(&child), path_seg(name));
        if client.delete(&url).send().await.is_ok() {
            hold_foreign_key(database, &child, key.clone(), false);
        }
    }
}

/// Declare the foreign keys held back during the restore. Declaring checks
/// the documents: a key the restored data breaks is reported and left out.
async fn declare_foreign_keys(
    client: &reqwest::Client,
    base_url: &str,
    total_imported: &mut u64,
    total_failed: &mut u64,
) {
    let held = std::mem::take(&mut *FOREIGN_KEYS.lock().unwrap_or_else(|e| e.into_inner()));
    for (database, collection, key) in held {
        let url = format!(
            "{}/_api/database/{}/collection/{}/foreign-keys",
            base_url,
            path_seg(&database),
            path_seg(&collection)
        );
        let mut body = serde_json::Map::new();
        for field in ["name", "field", "references", "on_delete", "by", "also"] {
            if let Some(value) = key.get(field).filter(|v| !v.is_null()) {
                body.insert(field.to_string(), value.clone());
            }
        }
        let name = key["name"].as_str().unwrap_or("?");
        match client.post(&url).json(&body).send().await {
            Ok(resp) if resp.status().is_success() => *total_imported += 1,
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                // Already there: the collection was not dropped.
                if status.as_u16() == 409 && text.contains("already") {
                    continue;
                }
                eprintln!(
                    " Warning: foreign key '{}' of {}/{} was not declared: {} {}",
                    name, database, collection, status, text
                );
                *total_failed += 1;
            }
            Err(e) => {
                eprintln!(
                    " Warning: foreign key '{}' of {}/{} was not declared: {}",
                    name, database, collection, e
                );
                *total_failed += 1;
            }
        }
    }
}

/// Field rules and JSON schemas to declare once the data is in:
/// `(database, collection, record)`.
static VALIDATIONS: std::sync::Mutex<Vec<(String, String, Value)>> =
    std::sync::Mutex::new(Vec::new());

/// Declare the field rules and JSON schemas held back during the restore,
/// in place of those the target collection has. They hold the writes made
/// from then on: the restored documents are not checked against them.
async fn declare_validations(
    client: &reqwest::Client,
    base_url: &str,
    total_imported: &mut u64,
    total_failed: &mut u64,
) {
    let held = std::mem::take(&mut *VALIDATIONS.lock().unwrap_or_else(|e| e.into_inner()));
    for (database, collection, record) in held {
        let collection_url = format!(
            "{}/_api/database/{}/collection/{}",
            base_url,
            path_seg(&database),
            path_seg(&collection)
        );
        let (what, request) = if record["_type"] == "field_rules" {
            (
                "field rules",
                client
                    .put(format!("{collection_url}/rules"))
                    .json(&serde_json::json!({ "rules": record["rules"] })),
            )
        } else {
            (
                "schema",
                client
                    .post(format!("{collection_url}/schema"))
                    .json(&serde_json::json!({
                        "schema": record["schema"],
                        "validationMode": record["validationMode"],
                    })),
            )
        };
        match request.send().await {
            Ok(resp) if resp.status().is_success() => *total_imported += 1,
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                eprintln!(
                    " Warning: the {} of {}/{} were not declared: {} {}",
                    what, database, collection, status, text
                );
                *total_failed += 1;
            }
            Err(e) => {
                eprintln!(
                    " Warning: the {} of {}/{} were not declared: {}",
                    what, database, collection, e
                );
                *total_failed += 1;
            }
        }
    }
}

/// Counter fields to declare once the data is in: `(database, collection,
/// record)`.
static COUNTERS: std::sync::Mutex<Vec<(String, String, Value)>> = std::sync::Mutex::new(Vec::new());

fn counters_url(base_url: &str, database: &str, collection: &str) -> String {
    format!(
        "{}/_api/database/{}/collection/{}/counters",
        base_url,
        path_seg(database),
        path_seg(collection)
    )
}

/// Keep a dumped counter for [`declare_counters`], and take the same
/// counter off the target meanwhile: the documents about to be loaded hold
/// their numbers, which a counter refuses from a client.
async fn hold_counter(
    client: &reqwest::Client,
    base_url: &str,
    database: &str,
    collection: &str,
    record: Value,
) {
    if let Some(field) = record["field"].as_str() {
        let url = format!(
            "{}/{}",
            counters_url(base_url, database, collection),
            path_seg(field)
        );
        let _ = client.delete(&url).send().await;
    }
    COUNTERS.lock().unwrap_or_else(|e| e.into_inner()).push((
        database.to_string(),
        collection.to_string(),
        record,
    ));
}

/// Declare the counters held back during the restore, each where the dump
/// left it. One whose next number a restored document holds is reported
/// and left out.
async fn declare_counters(
    client: &reqwest::Client,
    base_url: &str,
    total_imported: &mut u64,
    total_failed: &mut u64,
) {
    let held = std::mem::take(&mut *COUNTERS.lock().unwrap_or_else(|e| e.into_inner()));
    for (database, collection, record) in held {
        let mut body = record.clone();
        if let Some(fields) = body.as_object_mut() {
            fields.retain(|name, _| !name.starts_with('_'));
        }
        let field = record["field"].as_str().unwrap_or("?");
        let url = counters_url(base_url, &database, &collection);
        let failed = match client.post(&url).json(&body).send().await {
            Ok(resp) if resp.status().is_success() => None,
            Ok(resp) => {
                let status = resp.status();
                Some(format!(
                    "{} {}",
                    status,
                    resp.text().await.unwrap_or_default()
                ))
            }
            Err(e) => Some(e.to_string()),
        };
        match failed {
            None => *total_imported += 1,
            Some(why) => {
                eprintln!(
                    " Warning: counter '{}' of {}/{} was not declared: {}",
                    field, database, collection, why
                );
                *total_failed += 1;
            }
        }
    }
}

/// Create the database unless we already tried during this run.
///
/// `ensured` is the same map used for collections; collection keys are
/// `"{db}/{coll}"`, so a bare database name cannot collide.
async fn create_database_if_not_exists(
    client: &reqwest::Client,
    base_url: &str,
    database: &str,
    ensured: &mut HashMap<String, bool>,
) -> Result<(), Box<dyn std::error::Error>> {
    if ensured.contains_key(database) {
        return Ok(());
    }

    let url = format!("{}/_api/database", base_url);

    let response = client
        .post(&url)
        .json(&serde_json::json!({ "name": database }))
        .send()
        .await?;

    let status = response.status();
    if status.is_success() {
        eprintln!("  Created database: {}", database);
    } else if status.as_u16() == 409 {
        eprintln!("  Database already exists: {}", database);
    } else {
        return Err(format!("Failed to create database: {}", status).into());
    }

    ensured.insert(database.to_string(), true);
    Ok(())
}

use colored::*;

// ==================== SQL INSERT import ====================
//
// Reads `INSERT INTO t (cols) VALUES (...), (...);` statements, as written by
// `mysqldump --complete-insert`, `pg_dump --column-inserts` and sqlite's
// `.dump`. Everything else in the file (DDL, SET, BEGIN, COPY...) is skipped.
// An INSERT without a column list is refused: the names of the fields cannot
// be guessed.

/// Splits SQL text into statements on `;` outside quotes and comments.
#[derive(Default)]
struct SqlSplitter {
    stmt: String,
    quote: Option<char>,
    /// Backslash escapes the next character in the quote being read.
    quote_escapes: bool,
    escaped: bool,
    block_comment: bool,
    /// MySQL reads `\` as an escape in every string; PostgreSQL and SQLite
    /// only in E'…'.
    mysql: bool,
}

/// Is the `'` about to be pushed onto `stmt` the start of a PostgreSQL E'…'
/// string (an `E` that is not the end of a longer word)?
fn opens_escape_string(stmt: &str) -> bool {
    let mut rev = stmt.chars().rev();
    matches!(rev.next(), Some('E' | 'e'))
        && !rev.next().is_some_and(|c| c.is_alphanumeric() || c == '_')
}

impl SqlSplitter {
    /// Feed one line (with its newline); complete statements are pushed to `out`.
    fn feed(&mut self, line: &str, out: &mut Vec<String>) {
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if self.block_comment {
                if c == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    self.block_comment = false;
                }
                continue;
            }
            if let Some(q) = self.quote {
                self.stmt.push(c);
                if self.escaped {
                    self.escaped = false;
                } else if c == '\\' && self.quote_escapes {
                    self.escaped = true;
                } else if c == q {
                    self.quote = None;
                }
                continue;
            }
            match c {
                '\'' | '"' | '`' => {
                    self.quote_escapes =
                        c == '\'' && (self.mysql || opens_escape_string(&self.stmt));
                    self.quote = Some(c);
                    self.stmt.push(c);
                }
                '-' if chars.peek() == Some(&'-') => {
                    // Line comment: drop the rest of the line.
                    return self.end_of_line();
                }
                '#' if self.stmt.trim().is_empty() => return self.end_of_line(),
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    self.block_comment = true;
                }
                ';' => {
                    let done = std::mem::take(&mut self.stmt);
                    if !done.trim().is_empty() {
                        out.push(done);
                    }
                }
                _ => self.stmt.push(c),
            }
        }
    }

    fn end_of_line(&mut self) {
        self.stmt.push('\n');
    }

    /// A last statement with no closing `;`.
    fn finish(&mut self, out: &mut Vec<String>) {
        let done = std::mem::take(&mut self.stmt);
        if !done.trim().is_empty() {
            out.push(done);
        }
    }
}

#[derive(Debug)]
struct SqlInsert {
    table: String,
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
}

struct SqlCursor<'a> {
    s: &'a str,
    pos: usize,
    mysql: bool,
}

impl<'a> SqlCursor<'a> {
    fn rest(&self) -> &'a str {
        &self.s[self.pos..]
    }
    fn skip_ws(&mut self) {
        let t = self.rest().trim_start();
        self.pos = self.s.len() - t.len();
    }
    fn eat(&mut self, c: char) -> bool {
        self.skip_ws();
        if self.rest().starts_with(c) {
            self.pos += c.len_utf8();
            true
        } else {
            false
        }
    }
    fn eat_keyword(&mut self, kw: &str) -> bool {
        self.skip_ws();
        let r = self.rest();
        if r.len() >= kw.len()
            && r.is_char_boundary(kw.len())
            && r[..kw.len()].eq_ignore_ascii_case(kw)
            && !r[kw.len()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            self.pos += kw.len();
            true
        } else {
            false
        }
    }

    /// One identifier, quoted (`"x"`, `` `x` ``, `[x]`) or bare.
    fn identifier(&mut self) -> Result<String, String> {
        self.skip_ws();
        let r = self.rest();
        let (open, close) = match r.chars().next() {
            Some('"') => ('"', '"'),
            Some('`') => ('`', '`'),
            Some('[') => ('[', ']'),
            _ => {
                let end = r
                    .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                    .unwrap_or(r.len());
                if end == 0 {
                    return Err(format!("expected an identifier near '{}'", preview(r)));
                }
                self.pos += end;
                return Ok(r[..end].to_string());
            }
        };
        let body = &r[open.len_utf8()..];
        let end = body
            .find(close)
            .ok_or_else(|| "unterminated quoted identifier".to_string())?;
        self.pos += open.len_utf8() + end + close.len_utf8();
        Ok(body[..end].to_string())
    }

    /// `a`, `schema.a`, `"s"."a"` — the last part names the collection.
    fn qualified_name(&mut self) -> Result<String, String> {
        let mut name = self.identifier()?;
        while self.rest().starts_with('.') {
            self.pos += 1;
            name = self.identifier()?;
        }
        Ok(name)
    }

    fn value(&mut self) -> Result<Value, String> {
        self.skip_ws();
        let r = self.rest();
        // E'...' (PostgreSQL) and N'...' (SQL Server) prefixes.
        let quoted_at = if r.len() > 1
            && matches!(r.as_bytes()[0], b'E' | b'e' | b'N' | b'n')
            && r.as_bytes()[1] == b'\''
        {
            Some(1)
        } else if r.starts_with('\'') {
            Some(0)
        } else {
            None
        };
        if let Some(off) = quoted_at {
            let escapes = self.mysql || (off == 1 && matches!(r.as_bytes()[0], b'E' | b'e'));
            return self.quoted_string(off, escapes);
        }
        let end = r
            .find(|c: char| c == ',' || c == ')' || c.is_whitespace())
            .unwrap_or(r.len());
        let tok = &r[..end];
        let v = if tok.eq_ignore_ascii_case("null") {
            Value::Null
        } else if tok.eq_ignore_ascii_case("true") {
            Value::Bool(true)
        } else if tok.eq_ignore_ascii_case("false") {
            Value::Bool(false)
        } else if let Ok(i) = tok.parse::<i64>() {
            Value::from(i)
        } else if let Some(n) = tok
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
        {
            Value::Number(n)
        } else {
            return Err(format!("unsupported value '{}'", preview(tok)));
        };
        self.pos += end;
        Ok(v)
    }

    fn quoted_string(&mut self, quote_at: usize, escapes: bool) -> Result<Value, String> {
        let body_start = self.pos + quote_at + 1;
        let mut out = String::new();
        let mut chars = self.s[body_start..].char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            match c {
                '\'' if matches!(chars.peek(), Some((_, '\''))) => {
                    chars.next();
                    out.push('\'');
                }
                '\'' => {
                    self.pos = body_start + i + 1;
                    return Ok(Value::String(out));
                }
                '\\' if escapes => match chars.next() {
                    Some((_, 'n')) => out.push('\n'),
                    Some((_, 'r')) => out.push('\r'),
                    Some((_, 't')) => out.push('\t'),
                    Some((_, '0')) => out.push('\0'),
                    Some((_, 'b')) => out.push('\u{8}'),
                    Some((_, 'Z')) => out.push('\u{1a}'),
                    Some((_, other)) => out.push(other),
                    None => break,
                },
                other => out.push(other),
            }
        }
        Err("unterminated string".to_string())
    }
}

/// Does the start of a dump say it came from MySQL/MariaDB? Only MySQL reads
/// backslashes as escapes in ordinary strings, and reading a PostgreSQL or
/// SQLite dump that way swallows every statement after a value ending in `\`.
fn looks_like_mysql(head: &[u8]) -> bool {
    let head = String::from_utf8_lossy(head);
    head.contains("MySQL dump")
        || head.contains("MariaDB dump")
        || head.contains("/*!")
        || head.contains("INSERT INTO `")
}

fn preview(s: &str) -> String {
    s.chars().take(24).collect()
}

/// Parse one statement; `Ok(None)` if it is not an INSERT. `mysql` selects
/// MySQL's backslash escapes in every string (see [`SqlSplitter::mysql`]).
fn parse_sql_insert(stmt: &str, mysql: bool) -> Result<Option<SqlInsert>, String> {
    let mut c = SqlCursor {
        s: stmt,
        pos: 0,
        mysql,
    };
    if !c.eat_keyword("insert") {
        return Ok(None);
    }
    // MySQL: INSERT IGNORE / LOW_PRIORITY ...; SQLite: INSERT OR REPLACE.
    while c.eat_keyword("ignore") || c.eat_keyword("low_priority") || c.eat_keyword("delayed") {}
    if c.eat_keyword("or") {
        c.identifier()?;
    }
    c.eat_keyword("into");
    let table = c.qualified_name()?;

    if !c.eat('(') {
        return Err(format!(
            "INSERT INTO {} has no column list; dump with --complete-insert \
             (mysqldump) or --column-inserts (pg_dump)",
            table
        ));
    }
    let mut columns = Vec::new();
    loop {
        columns.push(c.identifier()?);
        if c.eat(',') {
            continue;
        }
        if c.eat(')') {
            break;
        }
        return Err("malformed column list".to_string());
    }

    if !(c.eat_keyword("values") || c.eat_keyword("value")) {
        return Err(format!("INSERT INTO {}: only VALUES is supported", table));
    }
    let mut rows = Vec::new();
    loop {
        if !c.eat('(') {
            return Err("expected '(' before a row".to_string());
        }
        let mut row = Vec::with_capacity(columns.len());
        loop {
            row.push(c.value()?);
            if c.eat(',') {
                continue;
            }
            if c.eat(')') {
                break;
            }
            return Err("malformed row".to_string());
        }
        if row.len() != columns.len() {
            return Err(format!(
                "row has {} values for {} columns",
                row.len(),
                columns.len()
            ));
        }
        rows.push(row);
        if !c.eat(',') {
            break;
        }
    }
    // ON CONFLICT / ON DUPLICATE KEY clauses and RETURNING are ignored: the
    // restore's own conflict handling (--overwrite) applies.
    Ok(Some(SqlInsert {
        table,
        columns,
        rows,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(
        database: Option<&str>,
        collection: Option<&str>,
        overwrite: bool,
        allow_skipped: bool,
    ) -> Args {
        Args {
            host: "localhost".to_string(),
            port: 6745,
            scheme: "http".to_string(),
            input: "dump.jsonl".to_string(),
            database: database.map(String::from),
            collection: collection.map(String::from),
            exclude_collection: Vec::new(),
            create_database: false,
            drop: false,
            overwrite,
            allow_skipped,
            user: None,
            password: None,
            password_file: None,
            sql_dialect: "auto".to_string(),
        }
    }

    fn args_excluding(patterns: &[&str]) -> Args {
        let mut a = args(None, None, false, false);
        a.exclude_collection = patterns.iter().map(|s| s.to_string()).collect();
        a
    }

    fn sql(text: &str) -> Vec<SqlInsert> {
        sql_as(text, true)
    }

    fn sql_as(text: &str, mysql: bool) -> Vec<SqlInsert> {
        let mut sp = SqlSplitter {
            mysql,
            ..SqlSplitter::default()
        };
        let mut stmts = Vec::new();
        for line in text.split_inclusive('\n') {
            sp.feed(line, &mut stmts);
        }
        sp.finish(&mut stmts);
        stmts
            .iter()
            .filter_map(|s| parse_sql_insert(s, mysql).expect("parses"))
            .collect()
    }

    #[test]
    fn sql_inserts_become_rows_and_other_statements_are_skipped() {
        let dump = r#"
-- a comment; with a semicolon
/*!40101 SET NAMES utf8 */;
CREATE TABLE `users` (id int, name text);
BEGIN;
INSERT INTO `users` (`id`, `name`, `note`, `ok`, `score`) VALUES
  (1, 'O''Brien; Jr.', NULL, TRUE, 1.5),
  (2, 'line\nbreak', 'it\'s', false, -3);
INSERT INTO public."events" ("id") VALUES (7);
COMMIT;
"#;
        let inserts = sql(dump);
        assert_eq!(inserts.len(), 2);
        assert_eq!(inserts[0].table, "users");
        assert_eq!(inserts[0].columns, ["id", "name", "note", "ok", "score"]);
        assert_eq!(
            inserts[0].rows[0],
            [
                json!(1),
                json!("O'Brien; Jr."),
                Value::Null,
                json!(true),
                json!(1.5)
            ]
        );
        assert_eq!(inserts[0].rows[1][1], json!("line\nbreak"));
        assert_eq!(inserts[0].rows[1][2], json!("it's"));
        assert_eq!(inserts[0].rows[1][4], json!(-3));
        assert_eq!(inserts[1].table, "events");
    }

    #[test]
    fn postgres_and_sqlite_keep_backslashes_literally() {
        // A Windows path, and a value ending in a backslash: read as MySQL,
        // the second one's `\'` would never close the string and every later
        // statement would be swallowed.
        let dump = "INSERT INTO t (p) VALUES ('C:\\dir\\');\n\
                    INSERT INTO t (p) VALUES ('a\\nb');\n\
                    INSERT INTO t (p) VALUES (E'tab\\there');\n\
                    INSERT INTO t (p) VALUES ('last');\n";
        let rows: Vec<Value> = sql_as(dump, false)
            .into_iter()
            .map(|i| i.rows[0][0].clone())
            .collect();
        assert_eq!(
            rows,
            [
                json!("C:\\dir\\"),
                json!("a\\nb"),
                json!("tab\there"),
                json!("last")
            ]
        );
    }

    #[test]
    fn mysql_dumps_are_recognised_by_their_header() {
        assert!(looks_like_mysql(b"-- MySQL dump 10.13  Distrib 8.0\n"));
        assert!(looks_like_mysql(b"/*!40101 SET NAMES utf8 */;"));
        assert!(looks_like_mysql(b"INSERT INTO `users` (`id`) VALUES (1);"));
        assert!(!looks_like_mysql(b"--\n-- PostgreSQL database dump\n--\n"));
        assert!(!looks_like_mysql(
            b"PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;"
        ));
        assert!(!opens_escape_string("INSERT INTO t (a) VALUES (DATE"));
        assert!(opens_escape_string("INSERT INTO t (a) VALUES (E"));
    }

    #[test]
    fn sql_insert_problems_are_reported_not_guessed() {
        let err = |s: &str| parse_sql_insert(s, true).unwrap_err();
        assert!(err("INSERT INTO t VALUES (1)").contains("no column list"));
        assert!(err("INSERT INTO t (a, b) VALUES (1)").contains("1 values for 2 columns"));
        assert!(err("INSERT INTO t (a) VALUES (now())").contains("unsupported value"));
        assert!(err("INSERT INTO t (a) VALUES ('open").contains("unterminated"));
        assert!(parse_sql_insert("CREATE TABLE t (a int)", true)
            .unwrap()
            .is_none());
    }

    #[test]
    fn control_records_are_recognised() {
        for t in [
            "collection",
            "index",
            "view_index",
            "foreign_key",
            "counter",
            "field_rules",
            "schema",
            "document",
            "columnar",
            "columnar_row",
            "columnar_index",
            "blob_chunk",
        ] {
            let rec = json!({"_type": t, "_database": "db", "_collection": "c"});
            assert_eq!(control_record_type(&rec).as_deref(), Some(t));
        }
    }

    #[test]
    fn documents_are_never_control_records() {
        let doc = json!({
            "_key": "42",
            "_type": "index",
            "_database": "db",
            "_collection": "articles",
            "title": "Indexing for beginners",
        });
        assert_eq!(control_record_type(&doc), None);
    }

    #[test]
    fn unknown_type_values_are_documents() {
        let doc = json!({"_type": "invoice", "_database": "db", "_collection": "c"});
        assert_eq!(control_record_type(&doc), None);
    }

    #[test]
    fn cli_flags_override_the_names_in_the_dump() {
        let rec = json!({"_database": "prod", "_collection": "users"});
        assert_eq!(
            resolve_target(&rec, &args(Some("staging"), None, false, false)),
            Some(("staging".to_string(), "users".to_string()))
        );
        assert_eq!(
            resolve_target(&rec, &args(Some("staging"), Some("people"), false, false)),
            Some(("staging".to_string(), "people".to_string()))
        );
    }

    #[test]
    fn records_without_a_target_are_unroutable() {
        let rec = json!({"_type": "blob_chunk", "_doc_key": "k", "_chunk_index": 0});
        assert_eq!(resolve_target(&rec, &args(None, None, false, false)), None);
        assert_eq!(
            resolve_target(&rec, &args(Some("db"), None, false, false)),
            None
        );
        assert!(resolve_target(&rec, &args(Some("db"), Some("c"), false, false)).is_some());
    }

    #[test]
    fn sanitize_columnar_forces_indexed_false() {
        let cols = json!([
            {"name": "host", "type": "string", "indexed": true},
            {"name": "ts", "data_type": "timestamp", "indexed": true},
        ]);
        let out = sanitize_columnar_columns(&cols);
        let arr = out.as_array().unwrap();
        assert_eq!(arr[0]["indexed"], false);
        assert_eq!(arr[1]["indexed"], false);
        // data_type promoted to type for create endpoint
        assert_eq!(arr[1]["type"], "timestamp");
        assert!(arr[1].get("data_type").is_none());
    }

    #[test]
    fn glob_match_is_exact_without_a_star() {
        assert!(glob_match("users", "users"));
        assert!(!glob_match("users", "users2"));
        assert!(!glob_match("users", "Users"));
        assert!(!glob_match("user", "users"));
    }

    #[test]
    fn glob_match_handles_stars() {
        assert!(glob_match("events_*", "events_2024"));
        assert!(glob_match("events_*", "events_"));
        assert!(!glob_match("events_*", "events"));
        assert!(glob_match("*_2024", "events_2024"));
        assert!(!glob_match("*_2024", "events_2025"));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("*", ""));
        assert!(glob_match("a*c", "abc"));
        // `*` may match nothing at all.
        assert!(glob_match("a*b", "ab"));
        assert!(glob_match("a*b*c", "axbyc"));
        assert!(!glob_match("a*b*c", "axbyd"));
        assert!(!glob_match("a*b", "xab"));
    }

    #[test]
    fn excluded_collections_are_dropped_without_being_unroutable() {
        let before = SKIPPED_UNROUTABLE.load(Ordering::Relaxed);

        let rec = json!({"_database": "prod", "_collection": "events"});
        assert_eq!(route(&rec, &args_excluding(&["events"])), None);

        // Dropping an excluded record must not count as unroutable — that
        // counter fails the process unless --allow-skipped is passed.
        assert_eq!(SKIPPED_UNROUTABLE.load(Ordering::Relaxed), before);

        // Anything not matched still routes.
        let rec = json!({"_database": "prod", "_collection": "users"});
        assert_eq!(
            route(&rec, &args_excluding(&["events"])),
            Some(("prod".to_string(), "users".to_string()))
        );
    }

    #[test]
    fn exclusion_matches_the_dump_name_not_the_c_override() {
        let rec = json!({"_database": "prod", "_collection": "events"});

        // -c rewrites every record into `merged`, but the operator excluded
        // `events` — the name in the file — so this record still goes.
        let mut a = args(None, Some("merged"), false, false);
        a.exclude_collection = vec!["events".to_string()];
        assert_eq!(route(&rec, &a), None);

        // And a record from another collection survives the same run.
        let other = json!({"_database": "prod", "_collection": "users"});
        assert_eq!(
            route(&other, &a),
            Some(("prod".to_string(), "merged".to_string()))
        );
    }

    #[test]
    fn exclusion_falls_back_to_the_resolved_name() {
        // A record with no `_collection` of its own is matched on the target
        // the flags gave it, otherwise -c records could never be excluded.
        let rec = json!({"_key": "1"});
        let mut a = args(Some("db"), Some("scratch"), false, false);
        a.exclude_collection = vec!["scratch".to_string()];
        assert_eq!(route(&rec, &a), None);
    }

    #[test]
    fn no_exclusions_configured_routes_everything() {
        let rec = json!({"_database": "prod", "_collection": "events"});
        assert_eq!(
            route(&rec, &args(None, None, false, false)),
            Some(("prod".to_string(), "events".to_string()))
        );
    }

    #[test]
    fn path_seg_encodes_special_chars() {
        assert_eq!(path_seg("users"), "users");
        assert_eq!(path_seg("a b"), "a%20b");
    }
}
