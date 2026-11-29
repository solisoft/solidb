//! ArcadeDB's time series model, as its documentation shows it: a
//! `TIMESERIES TYPE` with the series as a tag, points written over the
//! InfluxDB line protocol (`POST /api/v1/ts/{db}/write?precision=ms`), read
//! in SQL through `/api/v1/query`, and the last point of a series through
//! its `latest` endpoint, which answers in milliseconds where SQL formats
//! the instant to the second.
//!
//! Its plans say the three aggregates are pushed down to the storage
//! (`AGGREGATE FROM TIMESERIES points […] TAGS series = …`).
//!
//! The layout is the one its documentation asks for ("Choosing the
//! layout"): `COMPACTION_INTERVAL` at the width of the buckets most asked
//! for, here the five minutes of `bucket`, the default number of shards
//! (the cores less one), and `COMPACT TIMESERIES TYPE` after the load,
//! since points wait in a mutable part that the server seals into blocks
//! once a minute and "only sealed blocks are answered from their
//! statistics". A first full-size pass had none of the three and read the
//! mutable part. What each choice gave on 1,000 series of 6 hours, 4 cores,
//! requests a second at one client (`range`, `bucket`, `window_all`):
//!
//! | Layout | `range` | `bucket` | `window_all` |
//! |---|---:|---:|---:|
//! | no interval, not compacted | 336 | 154 | 1,355 |
//! | no interval, compacted | 447 | 155 | 1,340 |
//! | 5 minutes | 593 | 135 | 5,316 |
//! | 10 minutes | 646 | 163 | 3,313 |
//! | 1 hour | 440 | 141 | 1,251 |
//! | 5 minutes, 1 shard | 264 | 58 | 9,047 |
//! | 5 minutes, 2 shards | 495 | 109 | 6,510 |
//! | 5 minutes, 32 shards | 285 | 214 | 383 |
//!
//! A block holds the points of every series of its shard, so a question
//! about one series gains little from any of them, and shards trade those
//! questions against the ones about every series.

use super::{err, Engine, Res, Settings};
use crate::{name, Point};
use reqwest::Client;
use serde_json::{json, Value};

const DB: &str = "bench";

const Q_CREATE: &str = "CREATE TIMESERIES TYPE points TIMESTAMP ts PRECISION MILLISECOND \
     TAGS (series STRING) FIELDS (v DOUBLE)";
const Q_RANGE: &str =
    "SELECT count(*) AS c, sum(v) AS s FROM points WHERE series = :series AND ts >= :lo AND ts < :hi";
const Q_BUCKET: &str = "SELECT ts.timeBucket('5m', ts) AS b, avg(v) AS a FROM points \
     WHERE series = :series AND ts >= :lo AND ts < :hi GROUP BY b";
const Q_WINDOW: &str = "SELECT count(*) AS c, sum(v) AS s FROM points WHERE ts >= :lo AND ts < :hi";
const Q_COUNT: &str = "SELECT count(*) AS c FROM points";
const Q_COMPACT: &str = "COMPACT TIMESERIES TYPE points";
/// Where sealed blocks are cut: the width of the `bucket` scenario's buckets.
const INTERVAL: &str = "5 MINUTES";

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
    async fn sql(&self, endpoint: &str, text: &str, params: Value) -> Res<Vec<Value>> {
        let response = self
            .http
            .post(format!("{}/api/v1/{endpoint}/{DB}", self.base))
            .basic_auth("root", Some(&self.password))
            .json(&json!({"language": "sql", "command": text, "params": params}))
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            return err(format!("{status}: {}", response.text().await?));
        }
        let body: Value = response.json().await?;
        match body.get("result") {
            Some(Value::Array(rows)) => Ok(rows.clone()),
            _ => err(format!("no result: {body}")),
        }
    }

    /// `(count, sum)` of a one-row aggregate; the sum of no point is null.
    async fn count_sum(&self, text: &str, params: Value) -> Res<(u64, f64)> {
        let rows = self.sql("query", text, params).await?;
        let Some(row) = rows.first() else {
            return Ok((0, 0.0));
        };
        Ok((
            row["c"].as_u64().unwrap_or(0),
            row["s"].as_f64().unwrap_or(0.0),
        ))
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
        // The layout, in the order the statement wants its clauses. For a
        // trial: ARCADE_TS_SHARDS=n, ARCADE_TS_INTERVAL="10 MINUTES" or "none".
        let mut create = Q_CREATE.to_string();
        if let Ok(shards) = std::env::var("ARCADE_TS_SHARDS") {
            create.push_str(&format!(" SHARDS {shards}"));
        }
        let interval = std::env::var("ARCADE_TS_INTERVAL").unwrap_or_else(|_| INTERVAL.into());
        if interval != "none" {
            create.push_str(&format!(" COMPACTION_INTERVAL {interval}"));
        }
        self.conn.sql("command", &create, json!({})).await?;
        Ok(())
    }

    async fn connect(&self) -> Res<Conn> {
        Ok(self.conn.clone())
    }

    /// A write is answered once its points are appended; this only checks
    /// that every one of them can be counted before the reads start.
    async fn after_load(&self, points: u64) -> Res<()> {
        for _ in 0..240 {
            let rows = self.conn.sql("query", Q_COUNT, json!({})).await?;
            let seen = rows.first().and_then(|r| r["c"].as_u64()).unwrap_or(0);
            if seen >= points {
                if std::env::var("ARCADE_TS_COMPACT").as_deref() != Ok("0") {
                    let t = std::time::Instant::now();
                    let said = self.conn.sql("command", Q_COMPACT, json!({})).await?;
                    eprintln!(
                        "compacted in {:.1} s: {}",
                        t.elapsed().as_secs_f64(),
                        said.first().map(Value::to_string).unwrap_or_default()
                    );
                }
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        err("not every point could be counted within a minute")
    }

    async fn insert(c: &mut Conn, points: Vec<Point>) -> Res<()> {
        use std::fmt::Write;
        let mut body = String::with_capacity(points.len() * 40);
        for (series, ts, v) in &points {
            // A float field keeps its decimal point: `7` alone is an integer.
            writeln!(body, "points,series={} v={:?} {}", name(*series), v, ts)?;
        }
        let answer = c
            .http
            .post(format!("{}/api/v1/ts/{DB}/write?precision=ms", c.base))
            .basic_auth("root", Some(&c.password))
            .body(body)
            .send()
            .await?;
        if !answer.status().is_success() {
            return err(format!(
                "write: {} {}",
                answer.status(),
                answer.text().await?
            ));
        }
        Ok(())
    }

    async fn range(c: &mut Conn, series: u32, lo: i64, hi: i64) -> Res<(u64, f64)> {
        c.count_sum(Q_RANGE, json!({"series": name(series), "lo": lo, "hi": hi}))
            .await
    }

    async fn bucket(c: &mut Conn, series: u32, lo: i64, hi: i64) -> Res<(u64, f64)> {
        let rows = c
            .sql(
                "query",
                Q_BUCKET,
                json!({"series": name(series), "lo": lo, "hi": hi}),
            )
            .await?;
        Ok((
            rows.len() as u64,
            rows.iter().filter_map(|r| r["a"].as_f64()).sum(),
        ))
    }

    async fn last(c: &mut Conn, series: u32) -> Res<(i64, f64)> {
        let answer: Value = c
            .http
            .get(format!("{}/api/v1/ts/{DB}/latest", c.base))
            .query(&[
                ("type", "points".to_string()),
                ("tag", format!("series:{}", name(series))),
            ])
            .basic_auth("root", Some(&c.password))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        // {"columns": ["ts", "series", "v"], "latest": [<ms>, "<series>", <v>]}
        let at = |column: &str| {
            let i = answer["columns"]
                .as_array()?
                .iter()
                .position(|c| c == column)?;
            answer["latest"].get(i)
        };
        match (
            at("ts").and_then(Value::as_i64),
            at("v").and_then(Value::as_f64),
        ) {
            (Some(ts), Some(v)) => Ok((ts, v)),
            _ => err(format!("no latest point: {answer}")),
        }
    }

    async fn window_all(c: &mut Conn, lo: i64, hi: i64) -> Res<(u64, f64)> {
        c.count_sum(Q_WINDOW, json!({"lo": lo, "hi": hi})).await
    }

    fn queries() -> Vec<(&'static str, String)> {
        vec![
            (
                "create",
                format!("{Q_CREATE} COMPACTION_INTERVAL {INTERVAL}"),
            ),
            ("after the load", Q_COMPACT.into()),
            ("range", Q_RANGE.into()),
            ("bucket", Q_BUCKET.into()),
            (
                "last",
                "GET /api/v1/ts/bench/latest?type=points&tag=series:<s>".into(),
            ),
            ("window_all", Q_WINDOW.into()),
            (
                "insert",
                "POST /api/v1/ts/bench/write?precision=ms  points,series=<s> v=<v> <ms>".into(),
            ),
        ]
    }
}
