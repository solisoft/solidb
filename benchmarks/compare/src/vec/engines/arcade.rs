//! ArcadeDB's vector index, as its documentation shows it: a document type
//! with the vector in an `ARRAY_OF_FLOATS` property, an `LSM_VECTOR` index
//! (cosine) created after the load, searched with `vector.neighbors`, all
//! in SQL over its HTTP API.
//!
//! Its `maxConnections` is the most links a node keeps at the base layer,
//! where pgvector's and SoliDB's M counts those of the upper layers and
//! doubles at the base: it is given 2 × M. `beamWidth` is the width of the
//! build, `efSearch` that of a search.
//!
//! A filtered search has two forms. The documented one hands the search
//! the records it may return (`filter: (SELECT @rid FROM items WHERE cat =
//! :cat)`), which reads every record of the category at each search. With
//! `ARCADE_FILTER=post` the adapter instead asks for ten times `k`
//! neighbours (`ARCADE_OVERFETCH` times) and keeps the first `k` of the
//! category: faster, and it can come back short. At a million vectors the documented form is exact and
//! takes 160 ms a search: a filter that keeps under 20% of the vectors
//! (`vectorIndex.prefilterMaxSelectivity`) is scored record by record
//! without the graph, and with that setting lowered to 5% the search walks
//! the graph and still takes 112 ms, the time going to the subquery that
//! lists the 100,000 records of the category. Its documentation has
//! another layout for such a filter, a bucket per category
//! (`partitioned('cat')`) with a graph each, which changes the plain
//! search too and was not tried.

use super::{Engine, Res, Settings};
use reqwest::Client;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

const DB: &str = "bench";

const SCHEMA: [&str; 6] = [
    "CREATE DOCUMENT TYPE items",
    "CREATE PROPERTY items.id LONG",
    "CREATE PROPERTY items.cat LONG",
    "CREATE PROPERTY items.emb ARRAY_OF_FLOATS",
    "CREATE INDEX ON items (id) UNIQUE",
    "CREATE INDEX ON items (cat) NOTUNIQUE",
];
const Q_INSERT: &str = "INSERT INTO items CONTENT :docs RETURN @rid";
const Q_SEARCH: &str =
    "SELECT id FROM (SELECT expand(vector.neighbors('items[emb]', :q, :k, :ef)))";
const Q_FILTERED: &str = "SELECT id FROM (SELECT expand(vector.neighbors('items[emb]', :q, :k, \
     { efSearch: :ef, filter: (SELECT @rid FROM items WHERE cat = :cat) })))";
const Q_FILTERED_POST: &str =
    "SELECT id FROM (SELECT expand(vector.neighbors('items[emb]', :q, :wide, :ef))) \
     WHERE cat = :cat LIMIT :k";

/// Its index is one layer by default (a Vamana graph), which its
/// documentation recommends under 100,000 vectors, and several layers with
/// this, which it recommends above. At a million vectors of 128 dimensions
/// the flat graph gave a recall@10 of 0.467, 0.814 and 0.955 at ef 40, 100
/// and 200; with the layers, 0.735, 0.903 and 0.960 on a trial.
const HIERARCHY: &str = "addHierarchy: true";

fn post_filter() -> bool {
    std::env::var("ARCADE_FILTER").is_ok_and(|v| v == "post")
}

/// How many times `k` the post-filter form asks for. A category holds a
/// tenth of the vectors, so ten times `k` returns `k` of them on average
/// and fewer half of the time.
fn overfetch() -> usize {
    static TIMES: OnceLock<usize> = OnceLock::new();
    *TIMES.get_or_init(|| {
        std::env::var("ARCADE_OVERFETCH")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&times| times > 0)
            .unwrap_or(10)
    })
}

pub struct Arcade {
    conn: Conn,
    m: usize,
    ef_construction: usize,
    dim: AtomicUsize,
}

#[derive(Clone)]
pub struct Conn {
    http: Client,
    base: String,
    password: String,
}

impl Conn {
    async fn sql(
        &self,
        endpoint: &str,
        text: &str,
        params: Value,
        limit: Option<u32>,
    ) -> Res<Vec<Value>> {
        let mut body = json!({"language": "sql", "command": text, "params": params});
        if let Some(limit) = limit {
            body["limit"] = json!(limit);
        }
        let response = self
            .http
            .post(format!("{}/api/v1/{endpoint}/{DB}", self.base))
            .basic_auth("root", Some(&self.password))
            .json(&body)
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            return Err(format!("{status}: {}", response.text().await?).into());
        }
        let body: Value = response.json().await?;
        match body.get("result") {
            Some(Value::Array(rows)) => Ok(rows.clone()),
            _ => Err(format!("no result: {body}").into()),
        }
    }
}

impl Arcade {
    async fn server(&self, command: &str) -> Res<()> {
        let response = self
            .conn
            .http
            .post(format!("{}/api/v1/server", self.conn.base))
            .basic_auth("root", Some(&self.conn.password))
            .json(&json!({"command": command}))
            .send()
            .await?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(format!("{command}: {}", response.text().await?).into())
        }
    }
}

impl Engine for Arcade {
    type Conn = Conn;

    async fn open(s: &Settings) -> Res<Self> {
        let http = Client::builder()
            .pool_max_idle_per_host(64)
            .tcp_nodelay(true)
            .build()?;
        Ok(Arcade {
            conn: Conn {
                http,
                base: format!("http://{}", s.addr),
                password: s.password.clone(),
            },
            m: s.m,
            ef_construction: s.ef_construction,
            dim: AtomicUsize::new(0),
        })
    }

    async fn version(&self) -> Res<String> {
        let v: Value = self
            .conn
            .http
            .get(format!("{}/api/v1/server", self.conn.base))
            .basic_auth("root", Some(&self.conn.password))
            .send()
            .await?
            .json()
            .await?;
        Ok(v["version"].as_str().unwrap_or("unknown").to_string())
    }

    async fn reset(&self, dim: usize) -> Res<()> {
        self.dim.store(dim, Ordering::Relaxed);
        self.server("drop database bench").await.ok();
        self.server("create database bench").await?;
        for statement in SCHEMA {
            self.conn.sql("command", statement, json!({}), None).await?;
        }
        Ok(())
    }

    async fn connect(&self) -> Res<Conn> {
        Ok(self.conn.clone())
    }

    async fn insert(c: &mut Conn, rows: Vec<(u64, Vec<f32>)>) -> Res<()> {
        let docs: Vec<Value> = rows
            .into_iter()
            .map(|(id, emb)| json!({"id": id, "cat": id % crate::CATEGORIES, "emb": emb}))
            .collect();
        // The answer would be every record stored: one identifier is enough.
        c.sql("command", Q_INSERT, json!({ "docs": docs }), Some(1))
            .await?;
        Ok(())
    }

    /// The statement returns when the graph is built (`buildGraphNow`, its
    /// default).
    async fn build_index(&self) -> Res<()> {
        // ARCADE_VEC_META replaces the metadata added to the common ones, for
        // a trial: "none" for the flat graph, "quantization: 'INT8'", …
        let more = match std::env::var("ARCADE_VEC_META") {
            Ok(m) if m == "none" => String::new(),
            Ok(m) if !m.is_empty() => format!(", {m}"),
            _ => format!(", {HIERARCHY}"),
        };
        let create = format!(
            "CREATE INDEX ON items (emb) LSM_VECTOR METADATA {{dimensions: {}, similarity: 'COSINE', \
             maxConnections: {}, beamWidth: {}{more}}}",
            self.dim.load(Ordering::Relaxed),
            2 * self.m,
            self.ef_construction
        );
        self.conn.sql("command", &create, json!({}), None).await?;
        Ok(())
    }

    async fn search(
        c: &mut Conn,
        q: &[f32],
        k: usize,
        ef: usize,
        cat: Option<u64>,
    ) -> Res<Vec<u64>> {
        let rows = match cat {
            None => {
                c.sql("query", Q_SEARCH, json!({"q": q, "k": k, "ef": ef}), None)
                    .await?
            }
            Some(cat) if post_filter() => {
                let wide = overfetch() * k;
                let params = json!({"q": q, "k": k, "wide": wide, "ef": ef.max(wide), "cat": cat});
                c.sql("query", Q_FILTERED_POST, params, None).await?
            }
            Some(cat) => {
                let params = json!({"q": q, "k": k, "ef": ef, "cat": cat});
                c.sql("query", Q_FILTERED, params, None).await?
            }
        };
        Ok(rows.iter().filter_map(|r| r["id"].as_u64()).collect())
    }

    fn queries() -> Vec<(&'static str, String)> {
        vec![
            ("schema", SCHEMA.join("; ")),
            (
                "index",
                "CREATE INDEX ON items (emb) LSM_VECTOR METADATA {dimensions: <dim>, similarity: 'COSINE', \
                 maxConnections: <2 × M>, beamWidth: <ef_construction>, addHierarchy: true}"
                    .into(),
            ),
            ("insert", Q_INSERT.into()),
            ("search", Q_SEARCH.into()),
            (
                "filtered",
                if post_filter() { Q_FILTERED_POST } else { Q_FILTERED }.into(),
            ),
        ]
    }
}
