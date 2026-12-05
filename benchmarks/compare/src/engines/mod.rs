//! One module per database. Each turns the same operations into that
//! database's own idiom, through its own client, and returns what the
//! correctness guard needs to check the answer.

use serde::Deserialize;
use serde_json::Value;
use std::future::Future;
use surrealdb::types::SurrealValue;

pub mod arango;
pub mod arcade;
pub mod mongo;
pub mod postgres;
pub mod soli;
pub mod solikv;
pub mod surreal;

pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub fn err<T>(msg: impl Into<String>) -> Res<T> {
    Err(msg.into().into())
}

/// Settings every engine reads; each takes what applies to it.
#[derive(Clone)]
pub struct Settings {
    pub addr: String,
    pub password: String,
    /// Make every write durable before it is acknowledged, where the engine
    /// lets a client or a collection ask for it.
    pub durable: bool,
    /// postgres only: real columns instead of one jsonb column.
    pub typed: bool,
    /// Declare that an order's `customer_id` refers to a customer: a foreign
    /// key, on the engines that have one (SoliDB, PostgreSQL with `typed`).
    pub fk: bool,
    /// SoliDB only: no secondary index on orders, the store used for its
    /// keys alone (the key-value comparison with SoliKV).
    pub no_indexes: bool,
}

#[derive(Clone, Copy)]
pub enum Table {
    Orders,
    Customers,
}

/// (status, count, sum of amounts) per group.
pub type Groups = Vec<(String, u64, f64)>;

/// An order as every adapter reads it back in `by_customer` and `recent`:
/// every field of the generated document but its identifier (whose name
/// and type differ per engine), decoded into these Rust types through the
/// serde support each client documents — `query_as` for SoliDB, `Json<T>`
/// columns for PostgreSQL, a typed `Collection<T>` for MongoDB, a typed
/// cursor body for ArangoDB, `take::<Vec<T>>` for SurrealDB. Every engine
/// thus pays for the same decoding, which a generic JSON tree would not
/// give: its cost depends on how many fields an engine adds to a row.
#[derive(Debug, Deserialize, SurrealValue)]
#[surreal(crate = "surrealdb::types")]
pub struct Order {
    pub customer_id: String,
    pub status: String,
    pub amount: f64,
    pub currency: String,
    pub created_at: String,
    pub country: String,
    pub channel: String,
    pub tags: Vec<String>,
    pub items: Vec<Item>,
    pub address: Address,
    pub note: String,
}

#[derive(Debug, Deserialize, SurrealValue)]
#[surreal(crate = "surrealdb::types")]
pub struct Item {
    pub sku: String,
    pub qty: i64,
    pub price: f64,
}

#[derive(Debug, Deserialize, SurrealValue)]
#[surreal(crate = "surrealdb::types")]
pub struct Address {
    pub street: String,
    pub city: String,
    pub zip: String,
}

/// A row of `join`: the order's amount and its customer's name and tier
/// (the order's identifier, named differently by each engine, is returned
/// but not decoded).
#[derive(Debug, Deserialize, SurrealValue)]
#[surreal(crate = "surrealdb::types")]
pub struct JoinRow {
    pub amount: f64,
    pub name: Option<String>,
    pub tier: Option<String>,
}

pub trait Engine: Sized + Send + Sync + 'static {
    type Conn: Send + 'static;

    fn open(s: &Settings) -> impl Future<Output = Res<Self>> + Send;
    /// The server's own version string.
    fn version(&self) -> impl Future<Output = Res<String>> + Send;
    /// Drop and recreate both collections and their indexes. Indexes exist
    /// before the load, as they do in a running application.
    fn reset(&self) -> impl Future<Output = Res<()>> + Send;
    /// One connection per worker.
    fn connect(&self) -> impl Future<Output = Res<Self::Conn>> + Send;

    /// Insert a batch of documents in one request (each has a `key` field).
    fn load(c: &mut Self::Conn, t: Table, docs: Vec<Value>)
        -> impl Future<Output = Res<()>> + Send;
    fn insert_one(c: &mut Self::Conn, doc: Value) -> impl Future<Output = Res<()>> + Send;
    /// The document's `customer_id`, read back to check it is the right one.
    fn get(c: &mut Self::Conn, key: &str) -> impl Future<Output = Res<Option<String>>> + Send;
    fn update_status(
        c: &mut Self::Conn,
        key: &str,
        status: &str,
    ) -> impl Future<Output = Res<()>> + Send;
    /// Every order of a customer: the number of rows returned.
    fn by_customer(c: &mut Self::Conn, customer: &str) -> impl Future<Output = Res<usize>> + Send;
    /// The 20 most recent orders in `[lo, hi)`: the rows returned.
    fn recent(c: &mut Self::Conn, lo: &str, hi: &str) -> impl Future<Output = Res<usize>> + Send;
    /// The same 20 orders, each with its customer's name: the rows that
    /// came back with a name.
    fn join(c: &mut Self::Conn, lo: &str, hi: &str) -> impl Future<Output = Res<usize>> + Send;
    /// Count and total amount per status, over the whole collection.
    fn aggregate(c: &mut Self::Conn) -> impl Future<Output = Res<Groups>> + Send;

    /// The query text of each scenario, as sent, for the published results.
    fn queries(s: &Settings) -> Vec<(&'static str, String)>;
}

/// A JSON number or string as f64 (Arango and SoliDB return sums as
/// numbers; nothing here should return them as strings, but be lenient).
pub fn as_f64(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => s.parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

pub fn as_u64(v: &Value) -> u64 {
    match v {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| f as u64))
            .unwrap_or(0),
        _ => 0,
    }
}

/// Rename the generator's `key` field to the engine's identifier field.
pub fn rekey(mut doc: Value, field: &str) -> Value {
    if let Some(obj) = doc.as_object_mut() {
        if let Some(k) = obj.remove("key") {
            obj.insert(field.to_string(), k);
        }
    }
    doc
}
