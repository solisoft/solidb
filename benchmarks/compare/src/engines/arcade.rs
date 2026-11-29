//! ArcadeDB through its HTTP API, in SQL: `/api/v1/query` for the reads,
//! `/api/v1/command` for the writes, basic authentication, one reqwest
//! client with a keep-alive pool.
//!
//! Both collections are document types whose indexed properties are
//! declared with their types first: an index on an undeclared property has
//! string keys whatever is stored. The indexes are LSM trees (`UNIQUE` on
//! the key, `NOTUNIQUE` on the three fields the scenarios filter on), the
//! kind that serves a range and an order.
//!
//! Whether a commit is flushed before it is acknowledged is a setting of
//! the server (`txWalFlush`), which `run.sh` gives the `-durable`
//! configuration: nothing in a request asks for it.

use super::{as_f64, as_u64, err, Engine, Groups, JoinRow, Order, Res, Settings, Table};
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

const DB: &str = "bench";

/// The body of a query or a command: the rows, typed.
#[derive(Deserialize)]
struct Rows<T> {
    result: Vec<T>,
}

const SCHEMA: [&str; 13] = [
    "CREATE DOCUMENT TYPE orders",
    "CREATE PROPERTY orders.key STRING",
    "CREATE PROPERTY orders.customer_id STRING",
    "CREATE PROPERTY orders.created_at STRING",
    "CREATE PROPERTY orders.status STRING",
    "CREATE PROPERTY orders.amount DOUBLE",
    "CREATE INDEX ON orders (key) UNIQUE",
    "CREATE INDEX ON orders (customer_id) NOTUNIQUE",
    "CREATE INDEX ON orders (created_at) NOTUNIQUE",
    "CREATE INDEX ON orders (status) NOTUNIQUE",
    "CREATE DOCUMENT TYPE customers",
    "CREATE PROPERTY customers.key STRING",
    "CREATE INDEX ON customers (key) UNIQUE",
];

/// An INSERT answers with the records it stored; `RETURN @rid` keeps that
/// to their identifiers, and the request's `limit` to the first of them.
const Q_LOAD_ORDERS: &str = "INSERT INTO orders CONTENT :docs RETURN @rid";
const Q_LOAD_CUSTOMERS: &str = "INSERT INTO customers CONTENT :docs RETURN @rid";
const Q_INSERT: &str = "INSERT INTO orders CONTENT :doc RETURN @rid";
const Q_GET: &str = "SELECT customer_id FROM orders WHERE key = :key";
const Q_UPDATE: &str = "UPDATE orders SET status = :status WHERE key = :key";
const Q_BY_CUSTOMER: &str = "SELECT FROM orders WHERE customer_id = :c";
const Q_RECENT: &str = "SELECT FROM orders WHERE created_at >= :lo AND created_at < :hi \
     ORDER BY created_at DESC LIMIT 20";
/// ArcadeDB's SQL has no JOIN, and links between records are its own way
/// to relate them; the documents here refer to a customer by its key, as
/// in every other engine. Written as one statement, with a subquery per
/// order (`LET $c = (SELECT … FROM customers WHERE key =
/// $parent.$current.customer_id)`), each of the 20 lookups scans the
/// customers: 14.8 ms at 5,000 customers, read in its profile. This script,
/// one request, reads the 20 orders, then their customers through the index
/// (`key IN`), then joins the two lists in memory: 0.6 ms.
const Q_JOIN: &str = "LET $o = SELECT key, amount, customer_id FROM orders \
     WHERE created_at >= :lo AND created_at < :hi ORDER BY created_at DESC LIMIT 20; \
     LET $c = SELECT key, name, tier FROM customers WHERE key IN $o.customer_id; \
     SELECT key AS order, amount, $m[0].name AS name, $m[0].tier AS tier FROM (SELECT expand($o)) \
     LET $m = (SELECT name, tier FROM (SELECT expand($c)) WHERE key = $parent.$current.customer_id);";
const Q_AGGREGATE: &str =
    "SELECT status, count(*) AS n, sum(amount) AS total FROM orders GROUP BY status";

pub struct Arcade {
    conn: Conn,
}

#[derive(Clone)]
pub struct Conn {
    http: Client,
    base: String,
    password: String,
}

impl Conn {
    async fn run<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        text: &str,
        params: Value,
        limit: Option<u32>,
    ) -> Res<Vec<T>> {
        // The join is a script of three statements; everything else is one.
        let language = if text.starts_with("LET ") {
            "sqlscript"
        } else {
            "sql"
        };
        let mut body = json!({"language": language, "command": text, "params": params});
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
            return err(format!("{status}: {}", response.text().await?));
        }
        Ok(response.json::<Rows<T>>().await?.result)
    }

    async fn query<T: DeserializeOwned>(&self, text: &str, params: Value) -> Res<Vec<T>> {
        self.run("query", text, params, None).await
    }

    /// A write, sent again when it lost to another transaction: ArcadeDB
    /// reports a conflict on a page two writers share, and asks for a retry.
    async fn write(&self, text: &str, params: Value) -> Res<()> {
        let mut attempt = 0;
        loop {
            match self
                .run::<Value>("command", text, params.clone(), Some(1))
                .await
            {
                Ok(_) => return Ok(()),
                Err(e) if attempt < 20 && retriable(&e.to_string()) => {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(attempt)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

fn retriable(message: &str) -> bool {
    message.contains("ConcurrentModification")
        || message.contains("NeedRetry")
        || message.contains("Timeout on locking")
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

    async fn reset(&self) -> Res<()> {
        self.server("drop database bench").await.ok();
        self.server("create database bench").await?;
        for statement in SCHEMA {
            self.conn
                .run::<Value>("command", statement, json!({}), None)
                .await?;
        }
        Ok(())
    }

    async fn connect(&self) -> Res<Conn> {
        Ok(self.conn.clone())
    }

    async fn load(c: &mut Conn, t: Table, docs: Vec<Value>) -> Res<()> {
        let text = match t {
            Table::Orders => Q_LOAD_ORDERS,
            Table::Customers => Q_LOAD_CUSTOMERS,
        };
        c.write(text, json!({ "docs": docs })).await
    }

    async fn insert_one(c: &mut Conn, doc: Value) -> Res<()> {
        c.write(Q_INSERT, json!({ "doc": doc })).await
    }

    async fn get(c: &mut Conn, key: &str) -> Res<Option<String>> {
        let rows: Vec<Value> = c.query(Q_GET, json!({ "key": key })).await?;
        Ok(rows
            .first()
            .and_then(|r| r["customer_id"].as_str())
            .map(str::to_string))
    }

    async fn update_status(c: &mut Conn, key: &str, status: &str) -> Res<()> {
        c.write(Q_UPDATE, json!({"key": key, "status": status}))
            .await
    }

    async fn by_customer(c: &mut Conn, customer: &str) -> Res<usize> {
        let rows: Vec<Order> = c.query(Q_BY_CUSTOMER, json!({ "c": customer })).await?;
        Ok(rows.len())
    }

    async fn recent(c: &mut Conn, lo: &str, hi: &str) -> Res<usize> {
        let rows: Vec<Order> = c.query(Q_RECENT, json!({"lo": lo, "hi": hi})).await?;
        Ok(rows.len())
    }

    async fn join(c: &mut Conn, lo: &str, hi: &str) -> Res<usize> {
        // A script goes to `command`: `query` takes one idempotent statement.
        let rows: Vec<JoinRow> = c
            .run("command", Q_JOIN, json!({"lo": lo, "hi": hi}), None)
            .await?;
        Ok(rows.iter().filter(|r| r.name.is_some()).count())
    }

    async fn aggregate(c: &mut Conn) -> Res<Groups> {
        let rows: Vec<Value> = c.query(Q_AGGREGATE, json!({})).await?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    r["status"].as_str().unwrap_or_default().to_string(),
                    as_u64(&r["n"]),
                    as_f64(&r["total"]),
                )
            })
            .collect())
    }

    fn queries(s: &Settings) -> Vec<(&'static str, String)> {
        vec![
            (
                "load",
                format!("{Q_LOAD_ORDERS} [1,000 documents in :docs, limit 1]"),
            ),
            ("insert", Q_INSERT.into()),
            ("get", Q_GET.into()),
            ("update", Q_UPDATE.into()),
            ("by_customer", Q_BY_CUSTOMER.into()),
            ("recent", Q_RECENT.into()),
            ("join", Q_JOIN.into()),
            ("aggregate", Q_AGGREGATE.into()),
            ("indexes", SCHEMA.join("; ")),
            (
                "durability",
                format!(
                    "the server's txWalFlush, set by run.sh: {}",
                    if s.durable {
                        "2 (fsync at commit)"
                    } else {
                        "0 (no flush at commit)"
                    }
                ),
            ),
        ]
    }
}
