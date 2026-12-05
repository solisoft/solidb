//! SoliKV (Redis protocol) as a key-value store: what a Redis user would
//! write. An order is a hash `orders:<key>` (scalar fields as they are, the
//! nested ones — tags, items, address — as JSON text), so that `get` reads
//! the whole document (`HGETALL`) and `update` changes one field on the
//! server (`HSET … status`), in one round trip each, as SoliDB's driver
//! does. The query scenarios have no key-value form: they are refused.

use super::{err, Engine, Groups, Res, Settings, Table};
use redis::aio::MultiplexedConnection;
use serde_json::Value;
use std::collections::HashMap;

pub struct SoliKv {
    url: String,
    durable: bool,
}

/// The hash fields of a generated document (its `key` is the hash's name).
fn fields(doc: &Value) -> Vec<(String, String)> {
    let Some(obj) = doc.as_object() else {
        return Vec::new();
    };
    obj.iter()
        .filter(|(k, _)| k.as_str() != "key")
        .map(|(k, v)| {
            let text = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            (k.clone(), text)
        })
        .collect()
}

fn hash_key(t: Table, key: &str) -> String {
    match t {
        Table::Orders => format!("orders:{key}"),
        Table::Customers => format!("customers:{key}"),
    }
}

fn refused<T>(what: &str) -> Res<T> {
    err(format!(
        "{what} has no key-value form: run solikv with --phases load,get,insert,update"
    ))
}

impl Engine for SoliKv {
    type Conn = MultiplexedConnection;

    async fn open(s: &Settings) -> Res<Self> {
        Ok(SoliKv {
            url: format!("redis://:{}@{}/", s.password, s.addr),
            durable: s.durable,
        })
    }

    async fn version(&self) -> Res<String> {
        let mut c = self.connect().await?;
        let info: String = redis::cmd("INFO").arg("server").query_async(&mut c).await?;
        Ok(info
            .lines()
            .find_map(|l| {
                l.strip_prefix("redis_version:")
                    .or_else(|| l.strip_prefix("solikv_version:"))
            })
            .unwrap_or("unknown")
            .trim()
            .to_string())
    }

    async fn reset(&self) -> Res<()> {
        let mut c = self.connect().await?;
        redis::cmd("FLUSHALL").query_async::<()>(&mut c).await?;
        // The fsync policy the configuration asked for, checked rather than
        // assumed: `always` for the durable line, `everysec` otherwise.
        let got: Vec<String> = redis::cmd("CONFIG")
            .arg("GET")
            .arg("appendfsync")
            .query_async(&mut c)
            .await?;
        let want = if self.durable { "always" } else { "everysec" };
        if got.get(1).map(String::as_str) != Some(want) {
            return err(format!(
                "appendfsync is {got:?}, the configuration wants {want}"
            ));
        }
        Ok(())
    }

    async fn connect(&self) -> Res<MultiplexedConnection> {
        let client = redis::Client::open(self.url.as_str())?;
        Ok(client.get_multiplexed_async_connection().await?)
    }

    async fn load(c: &mut MultiplexedConnection, t: Table, docs: Vec<Value>) -> Res<()> {
        // One pipeline per batch: the bulk load of the other engines.
        let mut pipe = redis::pipe();
        for d in &docs {
            let key = d["key"].as_str().unwrap_or_default();
            pipe.hset_multiple(hash_key(t, key), &fields(d)).ignore();
        }
        pipe.query_async::<()>(c).await?;
        Ok(())
    }

    async fn insert_one(c: &mut MultiplexedConnection, doc: Value) -> Res<()> {
        let key = doc["key"].as_str().unwrap_or_default().to_string();
        redis::cmd("HSET")
            .arg(hash_key(Table::Orders, &key))
            .arg(fields(&doc))
            .query_async::<()>(c)
            .await?;
        Ok(())
    }

    async fn get(c: &mut MultiplexedConnection, key: &str) -> Res<Option<String>> {
        let doc: HashMap<String, String> = redis::cmd("HGETALL")
            .arg(hash_key(Table::Orders, key))
            .query_async(c)
            .await?;
        Ok(doc.get("customer_id").cloned())
    }

    async fn update_status(c: &mut MultiplexedConnection, key: &str, status: &str) -> Res<()> {
        redis::cmd("HSET")
            .arg(hash_key(Table::Orders, key))
            .arg("status")
            .arg(status)
            .query_async::<()>(c)
            .await?;
        Ok(())
    }

    async fn by_customer(_: &mut MultiplexedConnection, _: &str) -> Res<usize> {
        refused("by_customer")
    }

    async fn recent(_: &mut MultiplexedConnection, _: &str, _: &str) -> Res<usize> {
        refused("recent")
    }

    async fn join(_: &mut MultiplexedConnection, _: &str, _: &str) -> Res<usize> {
        refused("join")
    }

    async fn aggregate(_: &mut MultiplexedConnection) -> Res<Groups> {
        refused("aggregate")
    }

    fn queries(_: &Settings) -> Vec<(&'static str, String)> {
        vec![
            ("get", "HGETALL orders:<key>".into()),
            ("update", "HSET orders:<key> status <status>".into()),
            (
                "insert",
                "HSET orders:<key> <field> <value> … (every field)".into(),
            ),
            ("load", "a pipeline of 1,000 HSET orders:<key> …".into()),
        ]
    }
}
