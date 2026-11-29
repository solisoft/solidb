//! ArcadeDB through its HTTP API (`/api/v1/query` and `/api/v1/command`),
//! in its two graph languages. `--flavor` says which text each scenario
//! gets:
//!
//! - `http` (the default): for each scenario, whichever of the two answered
//!   it fastest when both were timed. openCypher for one hop, the filtered
//!   traversal, `fof_bought` and the shortest path; SQL (`TRAVERSE …
//!   STRATEGY BREADTH_FIRST`) for two and three hops, where its Cypher
//!   expands every path (`EXPAND PATH … [DFS]` in its profile) and keeps
//!   the distinct people afterwards.
//! - `cypher`, `sql`: every scenario in that language, to time one against
//!   the other.
//! - `bolt`: as `http`, the Cypher scenarios through its Bolt plugin (port
//!   7687 of the same host, neo4rs) instead of HTTP. The SQL ones and the
//!   load stay on HTTP: Bolt carries Cypher only.
//!
//! The properties are declared with their types before the indexes: an
//! index created on an undeclared property (as `CREATE INDEX … FOR (p:Person)
//! ON (p.n)` does on an empty database) has string keys.

use super::{err, Engine, Knows, Person, Res, Settings, Tally};
use neo4rs::{query, ConfigBuilder, Graph};
use reqwest::Client;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::{Mutex, OnceCell};

const DB: &str = "bench";

#[derive(Clone, Copy, PartialEq)]
enum Flavor {
    Mixed,
    Cypher,
    Sql,
    Bolt,
}

impl Flavor {
    fn of(s: &Settings) -> Self {
        match s.flavor.as_str() {
            "cypher" => Flavor::Cypher,
            "sql" => Flavor::Sql,
            "bolt" => Flavor::Bolt,
            _ => Flavor::Mixed,
        }
    }
}

const C_HOP1: &str = "MATCH (a:Person {n: $n})-[:KNOWS]->(b) \
     RETURN count(b) AS c, coalesce(sum(b.n), 0) AS s";
const S_HOP1: &str = "SELECT count(*) AS c, ifnull(sum(n), 0) AS s FROM (\
     SELECT expand(out('KNOWS')) FROM Person WHERE n = :n)";
fn c_hops(depth: u32) -> String {
    format!(
        "MATCH (a:Person {{n: $n}})-[:KNOWS*1..{depth}]->(b) WHERE b <> a \
         WITH DISTINCT b RETURN count(b) AS c, coalesce(sum(b.n), 0) AS s"
    )
}
/// TRAVERSE returns its start too, at depth 0.
fn s_hops(depth: u32) -> String {
    format!(
        "SELECT count(*) AS c, ifnull(sum(n), 0) AS s FROM (\
         TRAVERSE out('KNOWS') FROM (SELECT FROM Person WHERE n = :n) \
         MAXDEPTH {depth} STRATEGY BREADTH_FIRST) WHERE n <> :n"
    )
}
fn q_hops(flavor: Flavor, depth: u32) -> String {
    match (flavor, depth) {
        (Flavor::Sql, 1) => S_HOP1.into(),
        (_, 1) => C_HOP1.into(),
        (Flavor::Cypher, _) => c_hops(depth),
        _ => s_hops(depth),
    }
}

const C_FILTERED: &str = "MATCH (a:Person {n: $n})-[:KNOWS]->(m)-[e:KNOWS]->(b) \
     WHERE e.since >= $year AND b.country = $country AND b <> a \
     WITH DISTINCT b RETURN count(b) AS c, coalesce(sum(b.n), 0) AS s";
const S_FILTERED: &str = "SELECT count(*) AS c, ifnull(sum(n), 0) AS s FROM (\
     MATCH {type: Person, as: a, where: (n = :n)}.out('KNOWS'){as: m}\
     .outE('KNOWS'){as: e, where: (since >= :year)}\
     .inV(){as: b, where: (country = :country AND n <> :n)} RETURN DISTINCT b.n AS n)";
fn q_filtered(flavor: Flavor) -> &'static str {
    if flavor == Flavor::Sql {
        S_FILTERED
    } else {
        C_FILTERED
    }
}

/// The person and the product found first, and the purchase asked as a
/// pattern on the product already held. Six other forms were timed on
/// 200,000 people (300 requests, half of them with an answer, the same
/// answers from all): this one 369 µs a request, `S_FOF` 390, the SQL text
/// sent until then (`… WHERE n <> :n AND out('BOUGHT').n CONTAINS
/// :product`, which reads the product of every purchase) 461, and the
/// Cypher that matched `(b)-[:BOUGHT]->(:Product {n: $product})` after the
/// walk 475.
const C_FOF: &str = "MATCH (a:Person {n: $n}), (p:Product {n: $product}) \
     MATCH (a)-[:KNOWS*1..2]->(b) WHERE b <> a AND (b)-[:BOUGHT]->(p) \
     WITH DISTINCT b RETURN count(b) AS c, coalesce(sum(b.n), 0) AS s";
/// The product's buyers first, then the walk kept to those among them.
const S_FOF: &str = "SELECT count(*) AS c, ifnull(sum(n), 0) AS s FROM (\
     TRAVERSE out('KNOWS') FROM (SELECT FROM Person WHERE n = :n) \
     MAXDEPTH 2 STRATEGY BREADTH_FIRST) \
     LET $b = (SELECT expand(in('BOUGHT')) FROM Product WHERE n = :product) \
     WHERE n <> :n AND @rid IN $b";
fn q_fof(flavor: Flavor) -> &'static str {
    if flavor == Flavor::Sql {
        S_FOF
    } else {
        C_FOF
    }
}

const C_SHORTEST: &str = "MATCH (a:Person {n: $from}), (b:Person {n: $to}) \
     MATCH p = shortestPath((a)-[:KNOWS*..15]->(b)) RETURN length(p) AS l";
/// The function returns the vertices of the path: one more than its edges.
const S_SHORTEST: &str = "SELECT shortestPath($a, $b, 'OUT', 'KNOWS').size() - 1 AS l \
     LET $a = (SELECT FROM Person WHERE n = :from), $b = (SELECT FROM Person WHERE n = :to)";
fn q_shortest(flavor: Flavor) -> &'static str {
    if flavor == Flavor::Sql {
        S_SHORTEST
    } else {
        C_SHORTEST
    }
}

const Q_REWEIGH: &str =
    "MATCH (:Person {n: $from})-[e:KNOWS]->(:Person {n: $to}) SET e.weight = $weight";

/// Types, typed properties, then the indexes a lookup by number needs.
const SCHEMA: [&str; 12] = [
    "CREATE VERTEX TYPE Person",
    "CREATE PROPERTY Person.n LONG",
    "CREATE PROPERTY Person.country STRING",
    "CREATE PROPERTY Person.age LONG",
    "CREATE INDEX ON Person (n) UNIQUE",
    "CREATE VERTEX TYPE Product",
    "CREATE PROPERTY Product.n LONG",
    "CREATE INDEX ON Product (n) UNIQUE",
    "CREATE EDGE TYPE KNOWS",
    "CREATE PROPERTY KNOWS.since LONG",
    "CREATE PROPERTY KNOWS.weight LONG",
    "CREATE EDGE TYPE BOUGHT",
];

pub struct Arcade {
    conn: Conn,
    host: String,
}

#[derive(Clone)]
pub struct Conn {
    http: Client,
    base: String,
    password: String,
    flavor: Flavor,
    /// `--flavor bolt`: where the Cypher scenarios go. Opened at the first
    /// `connect`, once the database exists.
    bolt: Arc<OnceCell<Graph>>,
    /// Held by the loader that is sending purchases: see `load_bought`.
    purchases: Arc<Mutex<()>>,
}

/// The reads written in SQL start with SELECT; the schema is SQL too.
fn is_sql(text: &str) -> bool {
    text.starts_with("SELECT") || SCHEMA.contains(&text)
}

impl Conn {
    /// `query` for the reads, `command` for whatever writes.
    async fn run(&self, endpoint: &str, text: &str, params: Value) -> Res<Vec<Value>> {
        let language = if is_sql(text) { "sql" } else { "cypher" };
        let response = self
            .http
            .post(format!("{}/api/v1/{endpoint}/{DB}", self.base))
            .basic_auth("root", Some(&self.password))
            .json(&json!({"language": language, "command": text, "params": params}))
            .send()
            .await?;
        let status = response.status();
        let body: Value = response.json().await?;
        if !status.is_success() {
            return err(format!("{status}: {body}"));
        }
        match body.get("result") {
            Some(Value::Array(rows)) => Ok(rows.clone()),
            _ => err(format!("no result: {body}")),
        }
    }

    /// A batch of the load. Loaders write the same vertices' edge lists at
    /// once (the hubs), and a transaction that loses is sent again: one of
    /// those in conflict always commits, so the load advances. The wait
    /// grows to 50 ms and differs between loaders, so that the same two do
    /// not meet again at each attempt.
    async fn write(&self, text: &str, params: Value) -> Res<()> {
        let mut attempt: u64 = 0;
        loop {
            match self.run("command", text, params.clone()).await {
                Ok(_) => return Ok(()),
                Err(e) if attempt < 500 && retriable(&e.to_string()) => {
                    attempt += 1;
                    let odd = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.subsec_nanos() as u64 % 5);
                    let wait = (2 * attempt).min(50) + odd;
                    tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn tally(&self, text: &str, params: Value) -> Res<Tally> {
        let rows = self.run("query", text, params).await?;
        let Some(row) = rows.first() else {
            return err("no row");
        };
        let n = |name: &str| row.get(name).and_then(Value::as_f64).unwrap_or(0.0) as u64;
        Ok((n("c"), n("s")))
    }

    async fn tally_bolt(graph: &Graph, q: neo4rs::Query) -> Res<Tally> {
        let mut rows = graph.execute(q).await?;
        let row = rows.next().await?.ok_or("no row")?;
        Ok((row.get::<i64>("c")? as u64, row.get::<i64>("s")? as u64))
    }
}

fn retriable(message: &str) -> bool {
    message.contains("ConcurrentModification")
        || message.contains("NeedRetry")
        || message.contains("Timeout on locking")
}

fn ints(values: impl Iterator<Item = i64>) -> Vec<i64> {
    values.collect()
}

impl Engine for Arcade {
    type Conn = Conn;

    async fn open(s: &Settings) -> Res<Self> {
        let http = Client::builder()
            .pool_max_idle_per_host(64)
            .tcp_nodelay(true)
            .build()?;
        let host = s.addr.split(':').next().unwrap_or("127.0.0.1").to_string();
        let conn = Conn {
            http,
            base: format!("http://{}", s.addr),
            password: s.password.clone(),
            flavor: Flavor::of(s),
            bolt: Arc::new(OnceCell::new()),
            purchases: Arc::new(Mutex::new(())),
        };
        Ok(Arcade { conn, host })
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
        Ok(v["version"].as_str().unwrap_or("?").to_string())
    }

    async fn reset(&self) -> Res<()> {
        self.server("drop database bench").await.ok();
        self.server("create database bench").await?;
        for statement in SCHEMA {
            self.conn.run("command", statement, json!({})).await?;
        }
        Ok(())
    }

    async fn connect(&self) -> Res<Conn> {
        if self.conn.flavor == Flavor::Bolt {
            self.conn
                .bolt
                .get_or_try_init(|| async {
                    let config = ConfigBuilder::default()
                        .db(DB)
                        .uri(format!("{}:7687", self.host))
                        .user("root")
                        .password(self.conn.password.as_str())
                        .max_connections(64)
                        .fetch_size(1000)
                        .build()?;
                    Ok::<_, Box<dyn std::error::Error + Send + Sync>>(Graph::connect(config).await?)
                })
                .await?;
        }
        Ok(self.conn.clone())
    }

    async fn load_people(c: &mut Conn, rows: Vec<Person>) -> Res<()> {
        let params = json!({
            "n": ints(rows.iter().map(|r| r.0 as i64)),
            "country": rows.iter().map(|r| r.1).collect::<Vec<_>>(),
            "age": ints(rows.iter().map(|r| r.2)),
        });
        c.write(
            "UNWIND range(0, size($n) - 1) AS i \
             CREATE (:Person {n: $n[i], country: $country[i], age: $age[i]})",
            params,
        )
        .await
    }

    async fn load_products(c: &mut Conn, rows: Vec<u32>) -> Res<()> {
        let params = json!({"n": ints(rows.iter().map(|r| *r as i64))});
        c.write("UNWIND $n AS n CREATE (:Product {n: n})", params)
            .await
    }

    async fn load_knows(c: &mut Conn, rows: Vec<Knows>) -> Res<()> {
        let params = json!({
            "src": ints(rows.iter().map(|r| r.0 as i64)),
            "dst": ints(rows.iter().map(|r| r.1 as i64)),
            "since": ints(rows.iter().map(|r| r.2)),
            "weight": ints(rows.iter().map(|r| r.3)),
        });
        c.write(
            "UNWIND range(0, size($src) - 1) AS i \
             MATCH (a:Person {n: $src[i]}), (b:Person {n: $dst[i]}) \
             CREATE (a)-[:KNOWS {since: $since[i], weight: $weight[i]}]->(b)",
            params,
        )
        .await
    }

    /// One batch at a time. A batch of 2,000 purchases writes the edge
    /// lists of most of the products, so two batches sent together are
    /// always in conflict and one of them is done again: at full size eight
    /// loaders lost a batch after 20 attempts.
    async fn load_bought(c: &mut Conn, rows: Vec<(u32, u32)>) -> Res<()> {
        let params = json!({
            "person": ints(rows.iter().map(|r| r.0 as i64)),
            "product": ints(rows.iter().map(|r| r.1 as i64)),
        });
        let _alone = c.purchases.clone().lock_owned().await;
        c.write(
            "UNWIND range(0, size($person) - 1) AS i \
             MATCH (a:Person {n: $person[i]}), (p:Product {n: $product[i]}) \
             CREATE (a)-[:BOUGHT]->(p)",
            params,
        )
        .await
    }

    async fn after_load(&self) -> Res<()> {
        Ok(())
    }

    async fn hops(c: &mut Conn, start: u32, depth: u32) -> Res<Tally> {
        if let (1, Some(graph)) = (depth, c.bolt.get()) {
            return Conn::tally_bolt(graph, query(C_HOP1).param("n", start as i64)).await;
        }
        c.tally(&q_hops(c.flavor, depth), json!({"n": start})).await
    }

    async fn filtered(c: &mut Conn, start: u32, year: i64, country: &str) -> Res<Tally> {
        if let Some(graph) = c.bolt.get() {
            let q = query(C_FILTERED)
                .param("n", start as i64)
                .param("year", year)
                .param("country", country);
            return Conn::tally_bolt(graph, q).await;
        }
        let params = json!({"n": start, "year": year, "country": country});
        c.tally(q_filtered(c.flavor), params).await
    }

    async fn fof_bought(c: &mut Conn, start: u32, product: u32) -> Res<Tally> {
        if let Some(graph) = c.bolt.get() {
            let q = query(C_FOF)
                .param("n", start as i64)
                .param("product", product as i64);
            return Conn::tally_bolt(graph, q).await;
        }
        c.tally(q_fof(c.flavor), json!({"n": start, "product": product}))
            .await
    }

    async fn shortest(c: &mut Conn, from: u32, to: u32) -> Res<Option<u64>> {
        if let Some(graph) = c.bolt.get() {
            let q = query(C_SHORTEST)
                .param("from", from as i64)
                .param("to", to as i64);
            let mut rows = graph.execute(q).await?;
            return match rows.next().await? {
                Some(row) => Ok(Some(row.get::<i64>("l")? as u64)),
                None => Ok(None),
            };
        }
        let rows = c
            .run(
                "query",
                q_shortest(c.flavor),
                json!({"from": from, "to": to}),
            )
            .await?;
        // No path: no row from Cypher, a null from SQL.
        Ok(rows
            .first()
            .and_then(|r| r.get("l"))
            .and_then(Value::as_u64))
    }

    async fn reweigh(c: &mut Conn, from: u32, to: u32, weight: i64) -> Res<()> {
        c.write(Q_REWEIGH, json!({"from": from, "to": to, "weight": weight}))
            .await
    }

    fn queries(s: &Settings) -> Vec<(&'static str, String)> {
        let flavor = Flavor::of(s);
        vec![
            ("hop1", q_hops(flavor, 1)),
            ("hop2", q_hops(flavor, 2)),
            ("hop3", q_hops(flavor, 3)),
            ("filtered", q_filtered(flavor).into()),
            ("fof_bought", q_fof(flavor).into()),
            ("shortest", q_shortest(flavor).into()),
        ]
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
            err(format!("{command}: {}", response.text().await?))
        }
    }
}
