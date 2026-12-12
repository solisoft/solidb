#[path = "shared/password.rs"]
mod password;

use clap::Parser;
use serde_json::Value;
use std::collections::HashSet;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::NamedTempFile;

/// Non-fatal problems (failed index GETs, count mismatches, …). Non-zero at end
/// makes the process exit with an error so DR pipelines notice incomplete dumps.
static DUMP_WARNINGS: AtomicU64 = AtomicU64::new(0);

fn note_warning() {
    DUMP_WARNINGS.fetch_add(1, Ordering::Relaxed);
}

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

/// Quote a collection name for SDBQL (backtick identifier; double embedded ticks).
fn quote_sdbql_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Build column defs for a columnar declaration.
///
/// Always emits `indexed: false`. Real indexes are dumped as separate
/// `columnar_index` records so restore can call `POST .../index` (create only
/// stores the flag; it does not build index structures).
fn columnar_columns_for_dump(detail_columns: &[Value]) -> Vec<Value> {
    detail_columns
        .iter()
        .map(|c| {
            serde_json::json!({
                "name": c.get("name").cloned().unwrap_or(Value::Null),
                "type": c.get("data_type").cloned().unwrap_or(Value::Null),
                "nullable": c.get("nullable").cloned().unwrap_or(Value::Bool(false)),
                "indexed": false,
            })
        })
        .collect()
}

/// Columns marked indexed in live metadata that did not appear in the indexes list.
fn synthetic_columnar_index_columns(
    detail_columns: &[Value],
    listed_columns: &HashSet<String>,
) -> Vec<String> {
    detail_columns
        .iter()
        .filter_map(|c| {
            let name = c.get("name")?.as_str()?;
            let indexed = c.get("indexed").and_then(|v| v.as_bool()).unwrap_or(false);
            if indexed && !listed_columns.contains(name) {
                Some(name.to_string())
            } else {
                None
            }
        })
        .collect()
}

#[derive(Parser, Debug)]
#[command(name = "solidb-dump")]
#[command(about = "Export SoliDB database or collection to JSONL", long_about = None)]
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

    /// Database name. Required unless --all-databases.
    #[arg(short, long, required_unless_present = "all_databases")]
    database: Option<String>,

    /// Dump every database the credentials can read into one stream.
    ///
    /// Every record carries its own `_database`, so the combined dump restores
    /// to the right place without -d. The server only lists databases the
    /// caller can read, so this dumps exactly those — including `_system`,
    /// whose credential collections are skipped like anywhere else. Restore
    /// with `solidb-restore --exclude-collection` if you do not want all of it
    /// back.
    #[arg(long, conflicts_with_all = ["database", "collection"])]
    all_databases: bool,

    /// Collection name (if not specified, dumps all collections)
    #[arg(short, long)]
    collection: Option<String>,

    /// Output file (if not specified, writes to stdout)
    #[arg(short, long)]
    output: Option<String>,

    /// Deprecated: JSONL is line-oriented; pretty multi-line JSON breaks restore.
    /// Accepted for compatibility and ignored with a warning.
    #[arg(long, hide = true)]
    pretty: bool,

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
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    if args.pretty {
        eprintln!(
            "  {} --pretty is ignored: JSONL dumps must stay single-line so \
             solidb-restore can stream them (and so blob framing stays valid).",
            "Warning:".yellow().bold()
        );
        note_warning();
    }

    let scheme = args.scheme.to_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("Invalid --scheme '{}': expected http or https", args.scheme).into());
    }
    let base_url = format!("{}://{}:{}", scheme, args.host, args.port);

    // Authentication: both credentials required, or neither.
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

    // Stage beside the destination so publication is a single rename.
    // Never replace a symlink, device or pipe with a regular file.
    let mut staged = if let Some(path) = args.output.as_deref().map(Path::new) {
        match path.symlink_metadata() {
            Ok(meta) if !meta.is_file() => {
                return Err(format!("Expected a regular output file: {}", path.display()).into())
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        Some((NamedTempFile::new_in(dir)?, path))
    } else {
        None
    };
    let mut stdout = io::stdout();
    let output: &mut dyn Write = match &mut staged {
        Some((file, _)) => file,
        None => &mut stdout,
    };

    // `--all-databases` conflicts with both -d and -c (enforced by clap), so
    // exactly one of these three shapes applies.
    if args.all_databases {
        let databases = fetch_databases(&client, &base_url).await?;
        if databases.is_empty() {
            return Err("--all-databases: the server listed no readable databases".into());
        }
        eprintln!(
            "{} {} {}",
            "Found".green(),
            databases.len().to_string().yellow(),
            "database(s):".green()
        );
        for name in &databases {
            eprintln!("  {}", name.cyan());
        }

        for database in &databases {
            // Abort rather than warn-and-continue: a dump missing a whole
            // database is not something a DR pipeline should mistake for a
            // successful run, and the exit code alone cannot say which.
            let collections = fetch_collections(&client, &base_url, database)
                .await
                .map_err(|e| format!("database '{}': {}", database, e))?;
            dump_database_jsonl(&client, &base_url, database, output, &collections).await?;
        }

        output.flush()?;
        return finish(staged);
    }

    // Present whenever --all-databases is not: clap enforces
    // `required_unless_present`.
    let database = args
        .database
        .clone()
        .ok_or("-d/--database is required unless --all-databases is given")?;

    // The collection list is the single source of truth for per-collection
    // metadata (type, count, shard config). Fetch it once: the previous code
    // re-fetched it for every collection, which is O(n²) requests.
    let collections = fetch_collections(&client, &base_url, &database).await?;

    if let Some(collection_name) = &args.collection {
        // Asked for a credential collection by name: say why rather than
        // letting the query API return a bare 403 (SEC-176).
        if solidb::storage::is_protected_collection(collection_name) {
            return Err(format!(
                "'{}' stores credentials and is not exported by a logical dump. \
                 Use a physical backup (POST /_api/backup) to capture it.",
                collection_name
            )
            .into());
        }

        // Dump single collection. A columnar collection is not in this list
        // under its own name, so fall back to the columnar API before giving up.
        match collections
            .iter()
            .find(|c| c["name"] == collection_name.as_str())
        {
            Some(info) => {
                dump_collection_jsonl(&client, &base_url, &database, collection_name, output, info)
                    .await?;
            }
            None => {
                dump_columnar_collection(&client, &base_url, &database, collection_name, output)
                    .await
                    .map_err(|e| format!("Collection '{}' not found: {}", collection_name, e))?;
            }
        }
    } else {
        dump_database_jsonl(&client, &base_url, &database, output, &collections).await?;
    }

    output.flush()?;
    finish(staged)
}

/// Exit status for a completed dump.
///
/// Warnings (a failed index GET, a count mismatch) do not stop the dump, but
/// they mean the output may be incomplete, so they must not exit 0 — a DR
/// pipeline reads the status, not the log.
fn finish(staged: Option<(NamedTempFile, &Path)>) -> Result<(), Box<dyn std::error::Error>> {
    let warnings = DUMP_WARNINGS.load(Ordering::Relaxed);
    if warnings > 0 {
        return Err(format!(
            "Dump finished with {} warning(s); output may be incomplete (e.g. missing indexes)",
            warnings
        )
        .into());
    }
    if let Some((file, path)) = staged {
        file.as_file().sync_all()?;
        file.persist(path)?;
        eprintln!("✓ Dump written to {}", path.display());
    }
    Ok(())
}

use colored::*;
use indicatif::{ProgressBar, ProgressStyle};

/// Server-side cap on `batchSize` for `POST /_api/database/{db}/cursor`
/// (`MAX_BATCH_SIZE` in `src/server/handlers/query.rs`). Asking for more is
/// silently clamped, so request exactly the cap and page through the cursor.
const CURSOR_BATCH_SIZE: usize = 10_000;

/// Column-family prefix used to back a columnar collection. These appear in
/// the ordinary collection list but must be dumped through the /columnar API.
const COLUMNAR_CF_PREFIX: &str = "_columnar_";

async fn get_json_or_warn(client: &reqwest::Client, url: &str, what: &str) -> Option<Value> {
    match client.get(url).send().await {
        Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
            Ok(body) => Some(body),
            Err(e) => {
                eprintln!(
                    "  {} failed to parse {} response: {}",
                    "Warning:".yellow().bold(),
                    what,
                    e
                );
                note_warning();
                None
            }
        },
        Ok(resp) => {
            eprintln!(
                "  {} could not {}: {}",
                "Warning:".yellow().bold(),
                what,
                resp.status()
            );
            note_warning();
            None
        }
        Err(e) => {
            eprintln!("  {} could not {}: {}", "Warning:".yellow().bold(), what, e);
            note_warning();
            None
        }
    }
}

/// List the databases the credentials can read.
///
/// `GET /_api/databases` already filters by permission, so `--all-databases`
/// dumps exactly what this principal is allowed to see rather than failing
/// part-way through a database it cannot read.
async fn fetch_databases(
    client: &reqwest::Client,
    base_url: &str,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let url = format!("{}/_api/databases", base_url);
    let response = client.get(&url).send().await?;

    if !response.status().is_success() {
        return Err(format!("Failed to list databases: {}", response.status()).into());
    }

    let body: Value = response.json().await?;
    Ok(body["databases"]
        .as_array()
        .ok_or("Invalid databases response: no `databases` array")?
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect())
}

async fn fetch_collections(
    client: &reqwest::Client,
    base_url: &str,
    database: &str,
) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let collections_url = format!(
        "{}/_api/database/{}/collection",
        base_url,
        path_seg(database)
    );
    let response = client.get(&collections_url).send().await?;

    if !response.status().is_success() {
        return Err(format!("Failed to list collections: {}", response.status()).into());
    }

    let collections_data: Value = response.json().await?;
    Ok(collections_data["collections"]
        .as_array()
        .ok_or("Invalid collections response")?
        .clone())
}

async fn dump_database_jsonl(
    client: &reqwest::Client,
    base_url: &str,
    database: &str,
    output: &mut dyn Write,
    collections: &[Value],
) -> Result<(), Box<dyn std::error::Error>> {
    eprintln!("{} {}", "Dumping database:".green().bold(), database.cyan());

    eprintln!(
        "{} {} {}",
        "Found".green(),
        collections.len().to_string().yellow(),
        "collections".green()
    );

    // Never import a protected catalog through the generic document API.
    // Only omit derived rows when their identity matches the definition.
    let mut derived = std::collections::HashSet::new();
    for catalog in ["_graphs", "_views"] {
        if !collections.iter().any(|c| c["name"] == catalog) {
            continue;
        }
        let url = format!("{base_url}/_api/database/{}/cursor", path_seg(database));
        let mut page: Value = client
            .post(url)
            .json(&serde_json::json!({
                "query":format!("FOR v IN {catalog} SORT v.created_at RETURN v"),"cache":false
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        loop {
            for view in page["result"].as_array().ok_or("Invalid view catalog")? {
                let name = view["_key"].as_str().ok_or("Unnamed view")?;
                if catalog == "_graphs" {
                    writeln!(
                        output,
                        "{}",
                        serde_json::json!({"_type":"view","_database":database,"_collection":name,
                        "kind":"graph","spec":{"vertices":view["vertices"],"edges":view["edges"]}})
                    )?;
                    continue;
                }
                if view["type"] == "materialized" {
                    if let Some(text) = view["query_text"].as_str() {
                        if solidb::sdbql::lexer::Lexer::new(text)
                            .tokenize()?
                            .iter()
                            .any(|t| matches!(t, solidb::sdbql::lexer::Token::BindVar(_)))
                        {
                            return Err(format!(
                                "View '{name}' requires bind variables. Use a physical backup."
                            )
                            .into());
                        }
                    }
                    if view["query_text"].as_str().is_none()
                        || view["backing_id"].as_u64().is_none()
                        || !collections
                            .iter()
                            .any(|c| c["name"] == name && c["backing_id"] == view["backing_id"])
                    {
                        return Err(format!(
                            "Cannot verify materialized view '{name}'. Use a physical backup."
                        )
                        .into());
                    }
                    derived.insert(name.to_owned());
                }
                writeln!(
                    output,
                    "{}",
                    serde_json::json!({"_type":"view","_database":database,"_collection":name,
                    "kind":view["type"],"source":view["query_text"],"schedule":view["refresh_schedule"],
                    "spec":{"collection":view["collection"],"fields":view["fields"],"analyzer":view["analyzer"]}})
                )?;
            }
            if page["has_more"] != true {
                break;
            }
            let id = page["id"].as_str().ok_or("Missing views cursor")?;
            page = client
                .put(format!("{base_url}/_api/cursor/{}", path_seg(id)))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
        }
    }

    for collection in collections {
        let collection_name = collection["name"]
            .as_str()
            .ok_or("Collection name missing")?;

        if matches!(collection_name, "_views" | "_graphs") {
            continue;
        }
        if derived.contains(collection_name) {
            dump_collection_indexes(
                client,
                base_url,
                database,
                collection_name,
                "materialized_view",
                output,
            )
            .await?;
            continue;
        }

        // Columnar collections are backed by a `_columnar_<name>` column
        // family that shows up in this list as an empty document collection.
        // Dumping it would emit a phantom collection and none of the actual
        // columnar data; they are dumped properly via /columnar below.
        if collection_name.starts_with(COLUMNAR_CF_PREFIX) {
            continue;
        }

        // Credential collections (`_env`, `_admins`, `_api_keys`) are not
        // readable through the query API — a logical dump would otherwise
        // write argon2 password hashes and provider API keys into a plaintext
        // JSONL file (SEC-176). They are covered by the physical backup
        // (`POST /_api/backup`), which is the documented way to capture a
        // whole instance including its credentials.
        if solidb::storage::is_protected_collection(collection_name) {
            eprintln!(
                "{} skipping {} (credentials are only captured by a physical backup)",
                "Note:".yellow().bold(),
                collection_name.cyan()
            );
            continue;
        }

        dump_collection_jsonl(
            client,
            base_url,
            database,
            collection_name,
            output,
            collection,
        )
        .await?;
    }

    dump_columnar_collections(client, base_url, database, output).await?;

    Ok(())
}

/// Dump every columnar collection in the database.
///
/// Columnar collections live behind their own `/columnar` API and are invisible
/// to the document endpoints, so they need a separate pass: schema first, then
/// explicit indexes, then rows.
async fn dump_columnar_collections(
    client: &reqwest::Client,
    base_url: &str,
    database: &str,
    output: &mut dyn Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let list_url = format!("{}/_api/database/{}/columnar", base_url, path_seg(database));
    let response = match client.get(&list_url).send().await {
        Ok(r) if r.status().is_success() => r,
        // A server too old to know about columnar collections has nothing to
        // dump here; anything else is worth reporting but not fatal.
        Ok(r) if r.status().as_u16() == 404 => return Ok(()),
        Ok(r) => {
            eprintln!(
                "  {} could not list columnar collections: {}",
                "Warning:".yellow().bold(),
                r.status()
            );
            note_warning();
            return Ok(());
        }
        Err(e) => {
            eprintln!(
                "  {} could not list columnar collections: {}",
                "Warning:".yellow().bold(),
                e
            );
            note_warning();
            return Ok(());
        }
    };

    let body: Value = response.json().await?;
    let names: Vec<String> = body["collections"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c["name"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    if names.is_empty() {
        return Ok(());
    }

    eprintln!(
        "{} {} {}",
        "Found".green(),
        names.len().to_string().yellow(),
        "columnar collections".green()
    );

    for name in names {
        dump_columnar_collection(client, base_url, database, &name, output).await?;
    }

    Ok(())
}

async fn dump_columnar_collection(
    client: &reqwest::Client,
    base_url: &str,
    database: &str,
    collection: &str,
    output: &mut dyn Write,
) -> Result<(), Box<dyn std::error::Error>> {
    eprintln!("{} {}", "  Columnar:".blue(), collection.white());

    eprintln!("    Logical dump excludes columnar tags and branches. Use a physical backup to preserve historical snapshots.");
    // Schema. The detail endpoint is used rather than the list because it
    // serialises `compression` as the lowercase form the create endpoint
    // accepts ("lz4"), where the list emits Rust's Debug form ("Lz4").
    let detail_url = format!(
        "{}/_api/database/{}/columnar/{}",
        base_url,
        path_seg(database),
        path_seg(collection)
    );
    let response = client.get(&detail_url).send().await?;
    if !response.status().is_success() {
        return Err(format!(
            "Failed to read columnar collection '{}': {}",
            collection,
            response.status()
        )
        .into());
    }
    let detail: Value = response.json().await?;

    let detail_columns = detail["columns"]
        .as_array()
        .ok_or("Columnar collection has no column definitions")?;
    let columns = columnar_columns_for_dump(detail_columns);

    let declaration = serde_json::json!({
        "_type": "columnar",
        "_database": database,
        "_collection": collection,
        "retention_secs": detail["retention_secs"],
        "columns": columns,
        "compression": detail.get("compression").cloned().unwrap_or(Value::Null),
    });
    writeln!(output, "{}", serde_json::to_string(&declaration)?)?;

    // Indexes are always separate records. The create endpoint only stores
    // `indexed` as a flag; real structures come from POST .../index.
    let indexes_url = format!(
        "{}/_api/database/{}/columnar/{}/indexes",
        base_url,
        path_seg(database),
        path_seg(collection)
    );
    let mut listed: HashSet<String> = HashSet::new();
    if let Some(body) = get_json_or_warn(
        client,
        &indexes_url,
        &format!("list columnar indexes for '{}'", collection),
    )
    .await
    {
        if let Some(arr) = body["indexes"].as_array() {
            for idx in arr {
                if let Some(col) = idx.get("column").and_then(|v| v.as_str()) {
                    listed.insert(col.to_string());
                }
                let record = serde_json::json!({
                    "_type": "columnar_index",
                    "_database": database,
                    "_collection": collection,
                    "column": idx.get("column").cloned().unwrap_or(Value::Null),
                    "index_type": idx.get("index_type").cloned().unwrap_or(Value::Null),
                });
                writeln!(output, "{}", serde_json::to_string(&record)?)?;
            }
        }
    }

    // Columns still marked indexed in live metadata but missing from the list
    // (e.g. create-with-indexed without a successful create_index) get a
    // synthetic sorted index so restore still recreates *something*.
    for col_name in synthetic_columnar_index_columns(detail_columns, &listed) {
        eprintln!(
            "  {} column '{}' is marked indexed but has no index metadata; \
             emitting a default sorted columnar_index",
            "Warning:".yellow().bold(),
            col_name
        );
        note_warning();
        let record = serde_json::json!({
            "_type": "columnar_index",
            "_database": database,
            "_collection": collection,
            "column": col_name,
            "index_type": "sorted",
        });
        writeln!(output, "{}", serde_json::to_string(&record)?)?;
    }

    // Rows. The query endpoint returns everything when no limit is given.
    let column_names: Vec<&str> = columns.iter().filter_map(|c| c["name"].as_str()).collect();
    let query_url = format!(
        "{}/_api/database/{}/columnar/{}/query",
        base_url,
        path_seg(database),
        path_seg(collection)
    );
    let response = client
        .post(&query_url)
        .json(&serde_json::json!({ "columns": column_names }))
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(format!(
            "Failed to read rows of columnar collection '{}': {}",
            collection,
            response.status()
        )
        .into());
    }
    let body: Value = response.json().await?;
    let rows = body["result"].as_array().ok_or("Invalid columnar result")?;

    // Rows are nested under `row` rather than merged into the record, because
    // a column may legitimately be named `_type` or `_collection`.
    for row in rows {
        let record = serde_json::json!({
            "_type": "columnar_row",
            "_database": database,
            "_collection": collection,
            "row": row,
        });
        writeln!(output, "{}", serde_json::to_string(&record)?)?;
    }

    let expected = detail["row_count"].as_u64().unwrap_or(0);
    if expected != rows.len() as u64 {
        eprintln!(
            "  {} {} reports {} rows but {} were dumped",
            "Warning:".yellow().bold(),
            collection,
            expected,
            rows.len()
        );
        note_warning();
    }

    Ok(())
}

async fn dump_collection_jsonl(
    client: &reqwest::Client,
    base_url: &str,
    database: &str,
    collection: &str,
    output: &mut dyn Write,
    collection_info: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    eprintln!("{} {}", "  Collection:".blue(), collection.white());

    let count = collection_info["count"].as_u64().unwrap_or(0);

    let pb = ProgressBar::new(count);
    pb.set_style(
        ProgressStyle::default_bar()
            .template(
                "{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} ({eta})",
            )?
            .progress_chars("#>-"),
    );

    let collection_type = collection_info["type"].as_str().unwrap_or("document");

    // Declare the collection before anything else. Without this record a
    // collection holding no documents and no indexes writes nothing at all,
    // so it vanishes from the dump and is missing after a restore. It also
    // carries the type ("edge", "blob", "timeseries"), which is otherwise
    // only inferable from the documents that follow — and not at all when
    // there are none.
    let mut declaration = serde_json::json!({
        "_type": "collection",
        "_database": database,
        "_collection": collection,
        "_collectionType": collection_type,
    });
    if collection_info["versioning"] == true {
        declaration["versioning"] = Value::Bool(true);
    }
    if let Some(flag) = collection_info["autoIndexOverride"].as_bool() {
        declaration["autoIndex"] = Value::Bool(flag);
    }
    if let Some(shard_config) = collection_info.get("shardConfig") {
        declaration["_shardConfig"] = shard_config.clone();
    }
    writeln!(output, "{}", serde_json::to_string(&declaration)?)?;

    // Export index definitions before documents so they exist by the time
    // documents are imported back (and so they can be applied even if a
    // collection is empty)
    dump_collection_indexes(
        client,
        base_url,
        database,
        collection,
        collection_type,
        output,
    )
    .await?;

    if collection_type == "blob" {
        eprintln!("  Using streaming export for blob collection...");
        dump_blob_collection(
            client,
            base_url,
            database,
            collection,
            collection_info,
            output,
            &pb,
        )
        .await?;
    } else {
        // Standard SDBQL dump for document/edge collections.
        // The server caps batchSize at CURSOR_BATCH_SIZE and returns a cursor
        // id when more results remain — page through it, otherwise every
        // collection larger than the cap is silently truncated.
        let query = format!("FOR doc IN {} RETURN doc", quote_sdbql_ident(collection));
        let query_url = format!("{}/_api/database/{}/cursor", base_url, path_seg(database));

        let response = client
            .post(&query_url)
            .json(&serde_json::json!({
                "query": query,
                "batchSize": CURSOR_BATCH_SIZE,
                // Dumps must see current data, never a cached result set
                "cache": false
            }))
            .send()
            .await?;

        if !response.status().is_success() {
            pb.finish_with_message("Failed to query");
            return Err(format!("Failed to query collection: {}", response.status()).into());
        }

        let mut query_result: Value = response.json().await?;
        let mut dumped: u64 = 0;

        loop {
            let documents = query_result["result"]
                .as_array()
                .ok_or("Invalid query result")?;

            // Envelope form: routing metadata stays outside `doc` so a
            // user field named `_database` / `_collection` / `_type` cannot
            // collide with dump control fields.
            for doc in documents {
                let mut record = serde_json::json!({
                    "_type": "document",
                    "_database": database,
                    "_collection": collection,
                    "_collectionType": collection_type,
                    "doc": doc,
                });
                if let Some(shard_config) = collection_info.get("shardConfig") {
                    record["_shardConfig"] = shard_config.clone();
                }

                writeln!(output, "{}", serde_json::to_string(&record)?)?;
                dumped += 1;
                pb.inc(1);
            }

            let has_more = query_result["has_more"].as_bool().unwrap_or(false);
            let cursor_id = query_result["id"].as_str().map(String::from);

            let cursor_id = match (has_more, cursor_id) {
                (true, Some(id)) => id,
                _ => break,
            };

            let next_url = format!("{}/_api/cursor/{}", base_url, path_seg(&cursor_id));
            let response = client.put(&next_url).send().await?;
            if !response.status().is_success() {
                pb.finish_with_message("Cursor failed");
                return Err(format!(
                    "Failed to fetch next batch for '{}' after {} documents: {}",
                    collection,
                    dumped,
                    response.status()
                )
                .into());
            }
            query_result = response.json().await?;
        }

        // The reported count is a running statistic and can legitimately drift
        // from what a scan returns; only warn so the operator can check.
        if count > 0 && dumped != count {
            eprintln!(
                "  {} {} reports {} documents but {} were dumped",
                "Warning:".yellow().bold(),
                collection,
                count,
                dumped
            );
            note_warning();
        }
    }

    pb.finish_with_message("Done");

    Ok(())
}

/// Stream a blob collection's export, injecting the routing metadata that
/// `solidb-restore` needs on every record.
///
/// The server's `/export` endpoint emits records that identify neither the
/// database nor the collection — it is a single-collection endpoint, so it has
/// no reason to. Passing that stream through verbatim (what this tool used to
/// do) produced a dump whose blob records had no `_database`/`_collection`,
/// and restore aborted on the first one with "No collection specified in doc
/// or args".
///
/// The stream is framed: JSON lines, except a line with
/// `{"_type":"blob_chunk", "_data_length":N}` is followed by exactly N raw
/// bytes and a newline. Binary payloads are copied through byte for byte;
/// only the JSON headers are rewritten.
async fn dump_blob_collection(
    client: &reqwest::Client,
    base_url: &str,
    database: &str,
    collection: &str,
    collection_info: &Value,
    output: &mut dyn Write,
    pb: &ProgressBar,
) -> Result<(), Box<dyn std::error::Error>> {
    let export_url = format!(
        "{}/_api/database/{}/collection/{}/export",
        base_url,
        path_seg(database),
        path_seg(collection)
    );
    let mut response = client.get(&export_url).send().await?;

    if !response.status().is_success() {
        return Err(format!("Failed to export collection: {}", response.status()).into());
    }

    let mut buffer: Vec<u8> = Vec::new();
    let mut eof = false;
    let mut chunk_count: u64 = 0;

    macro_rules! fill {
        () => {
            match response.chunk().await? {
                Some(bytes) => {
                    buffer.extend_from_slice(&bytes);
                    true
                }
                None => false,
            }
        };
    }

    loop {
        let newline_pos = loop {
            if let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                break Some(pos);
            }
            if eof {
                break None;
            }
            if !fill!() {
                eof = true;
            }
        };

        let line_bytes: Vec<u8> = match newline_pos {
            Some(pos) => buffer.drain(0..=pos).collect(),
            None => {
                if buffer.iter().all(|b| b.is_ascii_whitespace()) {
                    break;
                }
                std::mem::take(&mut buffer)
            }
        };

        let line_slice = line_bytes.strip_suffix(b"\n").unwrap_or(&line_bytes);

        if line_slice.iter().all(|b| b.is_ascii_whitespace()) {
            if newline_pos.is_none() {
                break;
            }
            continue;
        }

        let mut record: Value = match serde_json::from_slice(line_slice) {
            Ok(v) => v,
            Err(e) => {
                return Err(format!(
                    "Malformed export stream for '{}': {} (offending line: {:.200})",
                    collection,
                    e,
                    String::from_utf8_lossy(line_slice)
                )
                .into());
            }
        };

        let is_blob_chunk = record.get("_type").and_then(|t| t.as_str()) == Some("blob_chunk");
        let data_length = record.get("_data_length").and_then(|v| v.as_u64());

        // Inject the routing metadata restore needs on every record.
        if let Some(obj) = record.as_object_mut() {
            obj.insert("_database".to_string(), Value::String(database.to_string()));
            obj.insert(
                "_collection".to_string(),
                Value::String(collection.to_string()),
            );
            obj.insert(
                "_collectionType".to_string(),
                Value::String("blob".to_string()),
            );
            if let Some(shard_config) = collection_info.get("shardConfig") {
                obj.entry("_shardConfig".to_string())
                    .or_insert_with(|| shard_config.clone());
            }
        }

        writeln!(output, "{}", serde_json::to_string(&record)?)?;

        if is_blob_chunk {
            if let Some(len) = data_length {
                let len = len as usize;
                while buffer.len() < len + 1 {
                    if !fill!() {
                        eof = true;
                        break;
                    }
                }
                if buffer.len() < len {
                    return Err(format!(
                        "Truncated export stream for '{}': expected {} bytes of blob data for \
                         key '{}' chunk {}, got {}",
                        collection,
                        len,
                        record
                            .get("_doc_key")
                            .and_then(|v| v.as_str())
                            .unwrap_or("<unknown>"),
                        record
                            .get("_chunk_index")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0),
                        buffer.len()
                    )
                    .into());
                }
                let data: Vec<u8> = buffer.drain(0..len).collect();
                output.write_all(&data)?;
                output.write_all(b"\n")?;
                if !buffer.is_empty() && buffer[0] == b'\n' {
                    buffer.drain(0..1);
                }
                chunk_count += 1;
            }
        } else {
            // Blob metadata docs: re-emit as document envelopes when the
            // export line is a plain document (not a chunk header).
            pb.inc(1);
        }

        if newline_pos.is_none() {
            break;
        }
        if eof && buffer.is_empty() {
            break;
        }
    }

    if chunk_count > 0 {
        eprintln!(
            "    {} blob chunks exported",
            chunk_count.to_string().cyan()
        );
    }

    Ok(())
}

/// Dump index definitions for a collection as `_type: "index"` records.
///
/// Covers all index kinds exposed by the HTTP API: regular (hash, persistent,
/// fulltext, bloom, cuckoo), geo, vector, and TTL. Each record includes the
/// minimum fields needed to recreate the index via the matching POST endpoint.
async fn dump_collection_indexes(
    client: &reqwest::Client,
    base_url: &str,
    database: &str,
    collection: &str,
    collection_type: &str,
    output: &mut dyn Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let db = path_seg(database);
    let coll = path_seg(collection);

    let record_type = if collection_type == "materialized_view" {
        "view_index"
    } else {
        "index"
    };
    // Regular indexes (hash, persistent, fulltext, bloom, cuckoo)
    let url = format!("{}/_api/database/{}/index/{}", base_url, db, coll);
    if let Some(body) = get_json_or_warn(
        client,
        &url,
        &format!("list indexes for '{}/{}'", database, collection),
    )
    .await
    {
        if let Some(arr) = body["indexes"].as_array() {
            for idx in arr {
                // Server-side IndexType is serialized with PascalCase
                // ("Persistent", "Hash", ...). Lowercase it for the
                // create endpoint, which expects strings like
                // "persistent", "hash", "fulltext".
                let kind = idx["index_type"]
                    .as_str()
                    .map(|s| s.to_lowercase())
                    .unwrap_or_else(|| "persistent".to_string());
                let mut record = serde_json::json!({
                    "_type": record_type,
                    "_database": database,
                    "_collection": collection,
                    "_collectionType": collection_type,
                    "_index_kind": kind,
                    "name": idx.get("name").cloned().unwrap_or(Value::Null),
                    "fields": idx.get("fields").cloned().unwrap_or_else(|| Value::Array(vec![])),
                    "unique": idx.get("unique").cloned().unwrap_or(Value::Bool(false)),
                });
                if let Some(field) = idx.get("field") {
                    record["field"] = field.clone();
                }
                // Fulltext options; absent for other kinds and from older servers.
                for key in ["min_length", "fold_accents", "sparse"] {
                    if let Some(v) = idx.get(key).filter(|v| !v.is_null()) {
                        record[key] = v.clone();
                    }
                }
                writeln!(output, "{}", serde_json::to_string(&record)?)?;
            }
        }
    }

    // Geo indexes
    let url = format!("{}/_api/database/{}/geo/{}", base_url, db, coll);
    if let Some(body) = get_json_or_warn(
        client,
        &url,
        &format!("list geo indexes for '{}/{}'", database, collection),
    )
    .await
    {
        if let Some(arr) = body["indexes"].as_array() {
            for idx in arr {
                let record = serde_json::json!({
                    "_type": record_type,
                    "_database": database,
                    "_collection": collection,
                    "_collectionType": collection_type,
                    "_index_kind": "geo",
                    "name": idx.get("name").cloned().unwrap_or(Value::Null),
                    "field": idx.get("field").cloned().unwrap_or(Value::Null),
                });
                writeln!(output, "{}", serde_json::to_string(&record)?)?;
            }
        }
    }

    // TTL indexes
    let url = format!("{}/_api/database/{}/ttl/{}", base_url, db, coll);
    if let Some(body) = get_json_or_warn(
        client,
        &url,
        &format!("list TTL indexes for '{}/{}'", database, collection),
    )
    .await
    {
        if let Some(arr) = body["indexes"].as_array() {
            for idx in arr {
                let record = serde_json::json!({
                    "_type": record_type,
                    "_database": database,
                    "_collection": collection,
                    "_collectionType": collection_type,
                    "_index_kind": "ttl",
                    "name": idx.get("name").cloned().unwrap_or(Value::Null),
                    "field": idx.get("field").cloned().unwrap_or(Value::Null),
                    "expire_after_seconds": idx.get("expire_after_seconds").cloned().unwrap_or(Value::Null),
                });
                writeln!(output, "{}", serde_json::to_string(&record)?)?;
            }
        }
    }

    // Vector indexes
    let url = format!("{}/_api/database/{}/vector/{}", base_url, db, coll);
    if let Some(body) = get_json_or_warn(
        client,
        &url,
        &format!("list vector indexes for '{}/{}'", database, collection),
    )
    .await
    {
        if let Some(arr) = body["indexes"].as_array() {
            for idx in arr {
                // VectorMetric serializes as PascalCase ("Cosine", "Euclidean", "DotProduct")
                // but the create endpoint expects lowercase ("cosine", "euclidean", "dot")
                let metric = idx
                    .get("metric")
                    .and_then(|v| v.as_str())
                    .map(|s| match s.to_lowercase().as_str() {
                        "dotproduct" => "dot".to_string(),
                        other => other.to_string(),
                    })
                    .unwrap_or_else(|| "cosine".to_string());
                let quantization = idx
                    .get("quantization")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_lowercase())
                    .unwrap_or_else(|| "none".to_string());
                let record = serde_json::json!({
                    "_type": record_type,
                    "_database": database,
                    "_collection": collection,
                    "_collectionType": collection_type,
                    "_index_kind": "vector",
                    "name": idx.get("name").cloned().unwrap_or(Value::Null),
                    "field": idx.get("field").cloned().unwrap_or(Value::Null),
                    "dimension": idx.get("dimension").cloned().unwrap_or(Value::Null),
                    "metric": metric,
                    "m": idx.get("m").cloned().unwrap_or(Value::Null),
                    "ef_construction": idx.get("ef_construction").cloned().unwrap_or(Value::Null),
                    "quantization": quantization,
                "multivector": idx["multivector"],
                "embedding_source": idx["embedding_source"],
                "embedding_provider": idx["embedding_provider"],
                "embedding_model": idx["embedding_model"],
                });
                writeln!(output, "{}", serde_json::to_string(&record)?)?;
            }
        }
    }

    if collection_type == "materialized_view" {
        return Ok(());
    }
    // Foreign keys, after the indexes they stand on. Restore declares them
    // once every document is in, so the order of collections in the dump
    // does not matter. A server from before foreign keys answers 404, which
    // is not worth a warning.
    let url = format!(
        "{}/_api/database/{}/collection/{}/foreign-keys",
        base_url, db, coll
    );
    if let Ok(resp) = client.get(&url).send().await {
        if resp.status().is_success() {
            if let Ok(body) = resp.json::<Value>().await {
                for key in body["foreign_keys"].as_array().into_iter().flatten() {
                    let mut record = key.clone();
                    record["_type"] = Value::String("foreign_key".to_string());
                    record["_database"] = Value::String(database.to_string());
                    record["_collection"] = Value::String(collection.to_string());
                    writeln!(output, "{}", serde_json::to_string(&record)?)?;
                }
            }
        }
    }

    // Counter fields, each with where it stands: restore declares them
    // once the documents, which hold their numbers, are in, and the count
    // goes on from there. The node that numbers is not dumped: it is the
    // target's business. A server from before counters answers 404.
    let url = format!(
        "{}/_api/database/{}/collection/{}/counters",
        base_url, db, coll
    );
    if let Ok(resp) = client.get(&url).send().await {
        if resp.status().is_success() {
            if let Ok(body) = resp.json::<Value>().await {
                for counter in body["counters"].as_array().into_iter().flatten() {
                    let mut record = counter.clone();
                    if let Some(fields) = record.as_object_mut() {
                        fields.remove("node");
                        fields.remove("index");
                    }
                    record["_type"] = Value::String("counter".to_string());
                    record["_database"] = Value::String(database.to_string());
                    record["_collection"] = Value::String(collection.to_string());
                    writeln!(output, "{}", serde_json::to_string(&record)?)?;
                }
            }
        }
    }

    // What the collection asks of its documents: its field rules and its
    // JSON schema. Restore declares them once the documents are in, as it
    // declares a foreign key: a document stored before a rule existed is
    // not held to it, and would be refused on its way back in. A server
    // from before field rules answers 404 to the first.
    let url = format!(
        "{}/_api/database/{}/collection/{}/rules",
        base_url, db, coll
    );
    if let Ok(resp) = client.get(&url).send().await {
        if resp.status().is_success() {
            if let Ok(body) = resp.json::<Value>().await {
                if body["rules"].as_array().is_some_and(|r| !r.is_empty()) {
                    let record = serde_json::json!({
                        "_type": "field_rules",
                        "_database": database,
                        "_collection": collection,
                        "rules": body["rules"],
                    });
                    writeln!(output, "{}", serde_json::to_string(&record)?)?;
                }
            }
        }
    }
    let url = format!(
        "{}/_api/database/{}/collection/{}/schema",
        base_url, db, coll
    );
    if let Ok(resp) = client.get(&url).send().await {
        if resp.status().is_success() {
            if let Ok(body) = resp.json::<Value>().await {
                if !body["schema"].is_null() {
                    let record = serde_json::json!({
                        "_type": "schema",
                        "_database": database,
                        "_collection": collection,
                        "schema": body["schema"],
                        "validationMode": body["validationMode"],
                    });
                    writeln!(output, "{}", serde_json::to_string(&record)?)?;
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn path_seg_encodes_special_chars() {
        assert_eq!(path_seg("users"), "users");
        assert_eq!(path_seg("a b"), "a%20b");
        assert_eq!(path_seg("foo/bar"), "foo%2Fbar");
    }

    #[test]
    fn quote_sdbql_escapes_backticks() {
        assert_eq!(quote_sdbql_ident("users"), "`users`");
        assert_eq!(quote_sdbql_ident("a`b"), "`a``b`");
        assert_eq!(quote_sdbql_ident("my-coll"), "`my-coll`");
    }

    #[test]
    fn columnar_columns_force_indexed_false() {
        let cols = vec![json!({
            "name": "host",
            "data_type": "string",
            "nullable": false,
            "indexed": true,
        })];
        let out = columnar_columns_for_dump(&cols);
        assert_eq!(out[0]["indexed"], false);
        assert_eq!(out[0]["name"], "host");
        assert_eq!(out[0]["type"], "string");
    }

    #[test]
    fn synthetic_indexes_for_orphaned_flags() {
        let cols = vec![
            json!({"name": "a", "indexed": true}),
            json!({"name": "b", "indexed": false}),
            json!({"name": "c", "indexed": true}),
        ];
        let mut listed = HashSet::new();
        listed.insert("a".to_string());
        let synth = synthetic_columnar_index_columns(&cols, &listed);
        assert_eq!(synth, vec!["c".to_string()]);
    }
}
