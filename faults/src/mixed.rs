//! The other kinds of write `faults crash` kills mid-way (card #1179):
//! SDBQL statements that insert, update and remove many documents,
//! columnar inserts, a counter, a TTL index, and an index built while
//! writes run.
//!
//! One mixed writer a cycle, sequential:
//!
//! - **bulk**: `FOR i IN 0..49 INSERT … INTO bulk`, one statement a batch.
//!   A statement is all or nothing: after the restart each batch is there
//!   whole or not at all, and every acknowledged one is there.
//! - **bulk update and remove**: a statement sets `u: 1` on the previous
//!   bulk batch, whole or not at all; another inserts a batch into `gone`
//!   and one removes the batch before it, whole or not at all.
//! - **columnar**: 20 rows a call into the columnar collection `col`, each
//!   row naming its batch. The same rule: a batch whole or absent, every
//!   acknowledged one whole.
//! - **an index**, half way through the run, on `bulk` (a field per cycle),
//!   built while the batches go on. Acknowledged, it must be there after
//!   the restart; either way the index checker must find `bulk` whole, so
//!   a build the kill cut leaves nothing behind.
//!
//! None of these writes is a transaction, so under a power loss they are
//! held to what single inserts are: where those are not fsynced before
//! their answer (`--singles-may-be-lost`), the newest acknowledged writes of each
//! kind may be gone: counted, not a violation. One gone before one kept
//! still is, and every batch present must still be whole.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use solidb_client::SoliDBClient;

use crate::crash::DB;
use crate::server::PASSWORD;
use crate::Res;

const BULK: u64 = 50;
const ROWS: u64 = 20;

#[derive(Default, Clone, Debug)]
pub struct Mixed {
    pub id: String,
    pub bulk_acked: Vec<u64>,
    pub bulk_unknown: Option<u64>,
    /// Batches of `bulk` a statement updated (`u: 1` on all 50).
    pub updated_acked: Vec<u64>,
    pub update_unknown: Option<u64>,
    /// Batches of `gone` inserted, and those a statement removed.
    pub gone_acked: Vec<u64>,
    pub gone_unknown: Option<u64>,
    pub removed_acked: Vec<u64>,
    pub remove_unknown: Option<u64>,
    pub rows_acked: Vec<u64>,
    pub rows_unknown: Option<u64>,
    /// Binary blobs uploaded to the `blobs` collection: `(key, seq)`.
    pub blobs_acked: Vec<(String, u64)>,
    pub blobs_unknown: Option<u64>,
    /// Time-series batches inserted into `ts` (with column blocks).
    pub ts_acked: Vec<u64>,
    pub ts_unknown: Option<u64>,
    /// The index built this cycle, and whether its creation was answered.
    pub index: Option<(String, bool)>,
    pub stopped_before_kill: Option<String>,
}

async fn connect(addr: &str) -> Res<SoliDBClient> {
    let mut c = SoliDBClient::connect_with_pool(addr, 1).await?;
    c.auth("_system", "admin", PASSWORD).await?;
    Ok(c)
}

/// The collections the mixed writer writes to.
pub async fn setup(addr: &str, http: &reqwest::Client, url: &str, token: &str) -> Res<()> {
    let mut c = connect(addr).await?;
    c.create_collection(DB, "bulk", None).await?;
    c.create_collection(DB, "gone", None).await?;
    c.create_index(DB, "gone", "idx_gone_i", vec!["i".into()], false, false)
        .await?;
    // A TTL index that expires nothing within a run, and a gapless counter.
    for (path, body) in [
        (
            format!("ttl/bulk"),
            json!({"name": "ttl_at", "field": "at", "expire_after_seconds": 315_360_000}),
        ),
        (format!("collection/bulk/counters"), json!({"field": "no"})),
    ] {
        let r = http
            .post(format!("{url}/_api/database/{DB}/{path}"))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await?;
        if !r.status().is_success() {
            return Err(format!("{path}: {}", r.text().await.unwrap_or_default()).into());
        }
    }
    let r = http
        .post(format!("{url}/_api/database/{DB}/columnar"))
        .bearer_auth(token)
        .json(&json!({"name": "col", "columns": [
            {"name": "w", "type": "string"},
            {"name": "b", "type": "int64"},
            {"name": "i", "type": "int64"},
        ]}))
        .send()
        .await?;
    if !r.status().is_success() {
        return Err(format!("columnar create: {}", r.text().await.unwrap_or_default()).into());
    }
    let r = http
        .post(format!("{url}/_api/database/{DB}/collection"))
        .bearer_auth(token)
        .json(&json!({"name": "blobs", "type": "blob"}))
        .send()
        .await?;
    if !r.status().is_success() {
        return Err(format!("blob create: {}", r.text().await.unwrap_or_default()).into());
    }
    let r = http
        .post(format!("{url}/_api/database/{DB}/collection"))
        .bearer_auth(token)
        .json(&json!({"name": "ts", "type": "timeseries"}))
        .send()
        .await?;
    if !r.status().is_success() {
        return Err(format!("ts create: {}", r.text().await.unwrap_or_default()).into());
    }
    let r = http
        .put(format!("{url}/_api/database/{DB}/collection/ts/blocks"))
        .bearer_auth(token)
        .json(&json!({"time": "ts", "fields": ["sensor", "value"]}))
        .send()
        .await?;
    if !r.status().is_success() {
        return Err(format!(
            "column blocks setup: {}",
            r.text().await.unwrap_or_default()
        )
        .into());
    }
    Ok(())
}

/// Deterministic 16 KiB payload for `(writer_id, seq)` so truncation or
/// flipped/swapped bytes are caught immediately on download.
fn blob_bytes(id: &str, seq: u64) -> Vec<u8> {
    let seed = format!("{id}:{seq}:");
    let mut out = Vec::with_capacity(16 * 1024);
    let mut i = 0u64;
    while out.len() < 16 * 1024 {
        let b = seed.as_bytes()[i as usize % seed.len()];
        out.push(b.wrapping_add((i.wrapping_mul(31) ^ seq) as u8));
        i += 1;
    }
    out
}

pub async fn writer(
    addr: String,
    http: reqwest::Client,
    url: String,
    token: String,
    id: String,
    cycle: u32,
    index_after: Duration,
    killed: Arc<std::sync::OnceLock<Instant>>,
) -> Mixed {
    let mut w = Mixed {
        id: id.clone(),
        ..Default::default()
    };
    let Ok(mut c) = connect(&addr).await else {
        w.stopped_before_kill = killed.get().is_none().then(|| "connect".to_string());
        return w;
    };
    // The index, built on its own connection while the batches go on.
    let index_name = format!("idx_c{cycle}");
    let index_task = {
        let (addr, name) = (addr.clone(), index_name.clone());
        tokio::spawn(async move {
            tokio::time::sleep(index_after).await;
            let mut c = connect(&addr).await.ok()?;
            Some(
                c.create_index(DB, "bulk", &name, vec![format!("f{cycle}")], false, false)
                    .await
                    .is_ok(),
            )
        })
    };
    let started = Instant::now();
    let mut seq = 0u64;
    loop {
        let q = format!(
            "FOR i IN 0..{} INSERT {{_key: CONCAT(@w, \"-\", @b, \"-\", i), w: @w, b: @b, i, f{cycle}: i % 7, at: DATE_NOW()}} INTO bulk",
            BULK - 1
        );
        let vars = [("w".to_string(), json!(id)), ("b".to_string(), json!(seq))]
            .into_iter()
            .collect();
        match c.query_with_cache(DB, &q, Some(vars), false).await {
            Ok(_) => w.bulk_acked.push(seq),
            Err(e) => {
                w.bulk_unknown = Some(seq);
                if killed.get().is_none() {
                    w.stopped_before_kill = Some(format!("bulk {seq}: {e}"));
                }
                break;
            }
        }
        // A statement updates the previous batch whole; another inserts a
        // batch into `gone` and one removes the batch before it.
        let steps: Vec<(&str, String, Option<u64>)> = {
            let mut steps = Vec::new();
            if seq > 0 {
                steps.push((
                    "update",
                    "FOR d IN bulk FILTER d.w == @w AND d.b == @b UPDATE d WITH {u: 1} IN bulk"
                        .to_string(),
                    Some(seq - 1),
                ));
            }
            steps.push((
                "gone",
                format!(
                    "FOR i IN 0..{} INSERT {{_key: CONCAT(@w, \"-\", @b, \"-\", i), w: @w, b: @b, i}} INTO gone",
                    BULK - 1
                ),
                Some(seq),
            ));
            if seq > 0 {
                steps.push((
                    "remove",
                    "FOR d IN gone FILTER d.w == @w AND d.b == @b REMOVE d IN gone".to_string(),
                    Some(seq - 1),
                ));
            }
            steps
        };
        let mut stopped = false;
        for (what, q, b) in steps {
            let b = b.unwrap_or(seq);
            let vars = [("w".to_string(), json!(id)), ("b".to_string(), json!(b))]
                .into_iter()
                .collect();
            let (acked, unknown) = match what {
                "update" => (&mut w.updated_acked, &mut w.update_unknown),
                "gone" => (&mut w.gone_acked, &mut w.gone_unknown),
                _ => (&mut w.removed_acked, &mut w.remove_unknown),
            };
            match c.query_with_cache(DB, &q, Some(vars), false).await {
                Ok(_) => acked.push(b),
                Err(e) => {
                    *unknown = Some(b);
                    if killed.get().is_none() {
                        w.stopped_before_kill = Some(format!("{what} {b}: {e}"));
                    }
                    stopped = true;
                    break;
                }
            }
        }
        if stopped {
            break;
        }
        let rows: Vec<Value> = (0..ROWS)
            .map(|i| json!({"w": id, "b": seq, "i": i}))
            .collect();
        let sent = http
            .post(format!("{url}/_api/database/{DB}/columnar/col/insert"))
            .bearer_auth(&token)
            .json(&json!({"rows": rows}))
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => w.rows_acked.push(seq),
            Ok(r) => {
                w.stopped_before_kill = killed
                    .get()
                    .is_none()
                    .then(|| format!("columnar {seq}: HTTP {}", r.status()));
                break;
            }
            Err(e) => {
                w.rows_unknown = Some(seq);
                if killed.get().is_none() {
                    w.stopped_before_kill = Some(format!("columnar {seq}: {e}"));
                }
                break;
            }
        }
        // Upload a deterministic 16 KiB binary blob.
        let part = reqwest::multipart::Part::bytes(blob_bytes(&id, seq))
            .file_name(format!("{id}-{seq}.bin"))
            .mime_str("application/octet-stream")
            .unwrap();
        let form = reqwest::multipart::Form::new().part("file", part);
        let sent = http
            .post(format!("{url}/_api/blob/{DB}/blobs"))
            .bearer_auth(&token)
            .multipart(form)
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => {
                if let Ok(body) = r.json::<Value>().await {
                    if let Some(key) = body["_key"].as_str() {
                        w.blobs_acked.push((key.to_string(), seq));
                    }
                }
            }
            Ok(r) => {
                w.stopped_before_kill = killed
                    .get()
                    .is_none()
                    .then(|| format!("blob {seq}: HTTP {}", r.status()));
                break;
            }
            Err(e) => {
                w.blobs_unknown = Some(seq);
                if killed.get().is_none() {
                    w.stopped_before_kill = Some(format!("blob {seq}: {e}"));
                }
                break;
            }
        }
        // Insert a batch of 20 time-series points into `ts` and seal
        // periodically so kills also land around column-block sealing.
        let ts_base = 1_700_000_000_000i64 + (seq as i64) * 1_000;
        let ts_q = "FOR i IN 0..19 INSERT {_key: CONCAT(@w, '-', @b, '-', i), \
                    w: @w, b: @b, ts: @ts + i, sensor: @sensor, value: @b * 100 + i} INTO ts";
        let ts_vars = std::collections::HashMap::from([
            ("w".into(), json!(id)),
            ("b".into(), json!(seq)),
            ("ts".into(), json!(ts_base)),
            ("sensor".into(), json!(format!("s{}", seq % 4))),
        ]);
        match c.query_with_cache(DB, ts_q, Some(ts_vars), false).await {
            Ok(_) => w.ts_acked.push(seq),
            Err(e) => {
                w.ts_unknown = Some(seq);
                if killed.get().is_none() {
                    w.stopped_before_kill = Some(format!("ts {seq}: {e}"));
                }
                break;
            }
        }
        if seq % 4 == 3 {
            let _ = http
                .post(format!(
                    "{url}/_api/database/{DB}/collection/ts/blocks/seal"
                ))
                .bearer_auth(&token)
                .send()
                .await;
        }
        seq += 1;
        // A bounded pace, so a long run stays checkable.
        if started.elapsed() < Duration::from_secs(3600) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    let answered = match tokio::time::timeout(Duration::from_secs(5), index_task).await {
        Ok(Ok(Some(ok))) => ok,
        _ => false,
    };
    w.index = Some((index_name, answered));
    w
}

/// The acknowledged writes of one kind that are not kept: reported, or,
/// when commits are not fsynced before their answer (`may_be_lost`),
/// counted in `lost`, as long as they are the newest of their kind. A
/// power loss takes what was not yet on disk: never a write sent before
/// one that is kept.
fn judge(
    v: &mut Vec<String>,
    lost: &mut u64,
    may_be_lost: bool,
    acked: &[u64],
    kept: impl Fn(u64) -> bool,
    say: impl Fn(u64) -> String,
) {
    let gone: Vec<u64> = acked.iter().copied().filter(|b| !kept(*b)).collect();
    let newest = acked.iter().skip_while(|b| kept(**b)).all(|b| !kept(*b));
    if may_be_lost && newest {
        *lost += gone.len() as u64;
        return;
    }
    for b in gone {
        let mut said = say(b);
        if may_be_lost {
            said.push_str(", and a later one is kept");
        }
        v.push(said);
    }
}

/// Everything every mixed writer wrote, after the restart. With
/// `may_be_lost` the newest acknowledged writes of each kind may be gone
/// (a power loss under a durability that answers before its fsync).
pub async fn check(
    addr: &str,
    http: &reqwest::Client,
    url: &str,
    token: &str,
    history: &[Mixed],
    stats: &mut Value,
    may_be_lost: bool,
) -> Res<Vec<String>> {
    let mut v = Vec::new();
    let mut lost = 0u64;
    let mut c = connect(addr).await?;
    let (mut bulk_batches, mut row_batches) = (0usize, 0usize);
    for w in history {
        // Documents per batch.
        let rows = c
            .query_with_cache(
                DB,
                "FOR d IN bulk FILTER d.w == @w COLLECT b = d.b AGGREGATE n = COUNT(1), up = SUM(d.u == 1 ? 1 : 0) RETURN [b, n, up]",
                Some([("w".to_string(), json!(w.id))].into_iter().collect()),
                false,
            )
            .await?;
        let mut present = std::collections::BTreeMap::new();
        let mut updated = std::collections::BTreeSet::new();
        for r in rows {
            let b = r[0].as_u64().unwrap_or(u64::MAX);
            let up = r[2].as_u64().unwrap_or(0);
            // An UPDATE statement is all or nothing too.
            if up != 0 && up != BULK {
                v.push(format!(
                    "{}: bulk batch {b} has {up} of its {BULK} documents updated",
                    w.id
                ));
            }
            if up == BULK {
                updated.insert(b);
            }
            if up == BULK && !w.updated_acked.contains(&b) && w.update_unknown != Some(b) {
                v.push(format!(
                    "{}: bulk batch {b} is updated but no update was sent",
                    w.id
                ));
            }
            present.insert(b, r[1].as_u64().unwrap_or(0));
        }
        for (b, n) in &present {
            if *n != BULK {
                v.push(format!(
                    "{}: bulk batch {b} holds {n} of its {BULK} documents",
                    w.id
                ));
            }
            if !w.bulk_acked.contains(b) && w.bulk_unknown != Some(*b) {
                v.push(format!(
                    "{}: bulk batch {b} is there but was never sent",
                    w.id
                ));
            }
        }
        judge(
            &mut v,
            &mut lost,
            may_be_lost,
            &w.bulk_acked,
            |b| present.contains_key(&b),
            |b| format!("{}: acknowledged bulk batch {b} is gone", w.id),
        );
        // An update of a batch that is itself gone is judged with it.
        judge(
            &mut v,
            &mut lost,
            may_be_lost,
            &w.updated_acked,
            |b| updated.contains(&b) || !present.contains_key(&b),
            |b| {
                format!(
                    "{}: the acknowledged update of bulk batch {b} is gone",
                    w.id
                )
            },
        );
        bulk_batches += present.len();

        // `gone`: inserted batches whole, removed ones absent whole.
        let rows = c
            .query_with_cache(
                DB,
                "FOR d IN gone FILTER d.w == @w COLLECT b = d.b WITH COUNT INTO n RETURN [b, n]",
                Some([("w".to_string(), json!(w.id))].into_iter().collect()),
                false,
            )
            .await?;
        let mut gone = std::collections::BTreeMap::new();
        for r in rows {
            gone.insert(
                r[0].as_u64().unwrap_or(u64::MAX),
                r[1].as_u64().unwrap_or(0),
            );
        }
        for (b, n) in &gone {
            if *n != BULK {
                v.push(format!(
                    "{}: gone batch {b} holds {n} of its {BULK} documents",
                    w.id
                ));
            }
            if !w.gone_acked.contains(b) && w.gone_unknown != Some(*b) {
                v.push(format!(
                    "{}: gone batch {b} is there but was never sent",
                    w.id
                ));
            }
        }
        judge(
            &mut v,
            &mut lost,
            may_be_lost,
            &w.removed_acked,
            |b| !gone.contains_key(&b),
            |b| {
                format!(
                    "{}: gone batch {b} was removed, acknowledged, and is back",
                    w.id
                )
            },
        );
        judge(
            &mut v,
            &mut lost,
            may_be_lost,
            &w.gone_acked,
            |b| {
                gone.contains_key(&b) || w.removed_acked.contains(&b) || w.remove_unknown == Some(b)
            },
            |b| format!("{}: acknowledged gone batch {b} is missing", w.id),
        );

        // Columnar rows per batch.
        let r = http
            .post(format!("{url}/_api/database/{DB}/cursor"))
            .bearer_auth(token)
            .json(&json!({
                "query": "FOR r IN col FILTER r.w == @w COLLECT b = r.b WITH COUNT INTO n RETURN [b, n]",
                "bindVars": {"w": w.id},
                "batchSize": 100000,
                "cache": false,
            }))
            .send()
            .await?;
        let body: Value = r.json().await?;
        let mut present = std::collections::BTreeMap::new();
        for r in body["result"].as_array().into_iter().flatten() {
            present.insert(
                r[0].as_u64().unwrap_or(u64::MAX),
                r[1].as_u64().unwrap_or(0),
            );
        }
        if body["result"].is_null() {
            v.push(format!(
                "{}: the columnar rows could not be read: {body}",
                w.id
            ));
        }
        for (b, n) in &present {
            if *n != ROWS {
                v.push(format!(
                    "{}: columnar batch {b} holds {n} of its {ROWS} rows",
                    w.id
                ));
            }
            if !w.rows_acked.contains(b) && w.rows_unknown != Some(*b) {
                v.push(format!(
                    "{}: columnar batch {b} is there but was never sent",
                    w.id
                ));
            }
        }
        judge(
            &mut v,
            &mut lost,
            may_be_lost,
            &w.rows_acked,
            |b| present.contains_key(&b),
            |b| format!("{}: acknowledged columnar batch {b} is gone", w.id),
        );
        row_batches += present.len();
    }

    // The counter: every document numbered once, with no gap, and the
    // next number past them all.
    let numbers = c
        .query_with_cache(DB, "FOR d IN bulk SORT d.no RETURN d.no", None, false)
        .await?;
    let numbers: Vec<i64> = numbers.iter().filter_map(Value::as_i64).collect();
    if let Some(at) = numbers
        .iter()
        .enumerate()
        .find(|(at, n)| **n != *at as i64 + 1)
    {
        v.push(format!(
            "bulk: the counter gave {} where {} was due (numbers {}..{}, {} documents)",
            at.1,
            at.0 + 1,
            numbers.first().unwrap_or(&0),
            numbers.last().unwrap_or(&0),
            numbers.len()
        ));
    }
    let next = c
        .insert(DB, "bulk", None, json!({"w": "probe", "at": 0}))
        .await?;
    let max = numbers.last().copied().unwrap_or(0);
    if next["no"].as_i64().is_none_or(|n| n <= max) {
        v.push(format!(
            "bulk: after the restart the counter gave {} again (highest present {max})",
            next["no"]
        ));
    }
    // The probe stays: removed, its number would be a gap the next check
    // reports.
    stats["counter_highest"] = json!(max);

    // The indexes built mid-write: there if acknowledged, and whole.
    let report = c.check_indexes(DB, "bulk").await?;
    let names: Vec<String> = report["indexes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["name"].as_str().map(str::to_string))
        .collect();
    for w in history {
        if let Some((name, true)) = &w.index {
            if !names.contains(name) {
                v.push(format!("{}: acknowledged index {name} is gone", w.id));
            }
        }
    }
    if report["consistent"] != json!(true) {
        v.push(format!("bulk: the index checker finds {report}"));
    }
    stats["mixed_acknowledged_lost"] = json!(lost);
    stats["bulk_batches_present"] = json!(bulk_batches);
    stats["columnar_batches_present"] = json!(row_batches);
    stats["bulk_indexes"] = json!(names.len());

    // Blobs: every acknowledged blob must download with exact bytes.
    let mut blobs_present = 0u64;
    for w in history {
        let mut present = std::collections::HashSet::new();
        for (key, seq) in &w.blobs_acked {
            let r = http
                .get(format!("{url}/_api/blob/{DB}/blobs/{key}"))
                .bearer_auth(token)
                .send()
                .await;
            if let Ok(resp) = r {
                if resp.status().is_success() {
                    let bytes = resp.bytes().await.unwrap_or_default();
                    let expected = blob_bytes(&w.id, *seq);
                    if bytes.as_ref() != expected.as_slice() {
                        v.push(format!(
                            "{}: blob {seq} ({key}) bytes mismatch ({} vs {} bytes)",
                            w.id,
                            bytes.len(),
                            expected.len()
                        ));
                    } else {
                        present.insert(*seq);
                        blobs_present += 1;
                    }
                }
            }
        }
        let seqs: Vec<u64> = w.blobs_acked.iter().map(|(_, s)| *s).collect();
        judge(
            &mut v,
            &mut lost,
            may_be_lost,
            &seqs,
            |s| present.contains(&s),
            |s| format!("{}: acknowledged blob {s} is gone", w.id),
        );
    }
    stats["blobs_present"] = json!(blobs_present);

    // Time-series collection (`column_blocks`): every batch whole or absent.
    let mut ts_batches = 0u64;
    for w in history {
        let rows = c
            .query_with_cache(
                DB,
                "FOR d IN ts FILTER d.w == @w COLLECT b = d.b WITH COUNT INTO n RETURN [b, n]",
                Some(std::collections::HashMap::from([("w".into(), json!(w.id))])),
                false,
            )
            .await?;
        let mut present = std::collections::BTreeMap::new();
        for r in rows {
            if let (Some(b), Some(n)) = (r[0].as_u64(), r[1].as_u64()) {
                if n != ROWS {
                    v.push(format!(
                        "{}: timeseries batch {b} holds {n} of its {ROWS} points",
                        w.id
                    ));
                }
                if !w.ts_acked.contains(&b) && w.ts_unknown != Some(b) {
                    v.push(format!(
                        "{}: timeseries batch {b} is there but was never sent",
                        w.id
                    ));
                }
                present.insert(b, n);
            }
        }
        ts_batches += present.len() as u64;
        judge(
            &mut v,
            &mut lost,
            may_be_lost,
            &w.ts_acked,
            |b| present.contains_key(&b),
            |b| format!("{}: acknowledged timeseries batch {b} is gone", w.id),
        );
    }
    let blocks_r = http
        .get(format!("{url}/_api/database/{DB}/collection/ts/blocks"))
        .bearer_auth(token)
        .send()
        .await;
    match blocks_r {
        Ok(r) if r.status().is_success() => {
            if let Ok(status) = r.json::<Value>().await {
                stats["ts_blocks_sealed"] = status["blocks"].clone();
            }
        }
        Ok(r) => v.push(format!(
            "ts: column blocks status returned HTTP {}",
            r.status()
        )),
        Err(e) => v.push(format!("ts: column blocks status failed: {e}")),
    }
    stats["ts_batches_present"] = json!(ts_batches);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::judge;

    fn run(may_be_lost: bool, acked: &[u64], kept: &[u64]) -> (Vec<String>, u64) {
        let (mut v, mut lost) = (Vec::new(), 0);
        judge(
            &mut v,
            &mut lost,
            may_be_lost,
            acked,
            |b| kept.contains(&b),
            |b| format!("batch {b} is gone"),
        );
        (v, lost)
    }

    #[test]
    fn the_newest_writes_may_be_lost_when_commits_are_not_fsynced() {
        assert_eq!(run(true, &[1, 2, 3, 4], &[1, 2]), (vec![], 2));
        assert_eq!(run(true, &[1, 2], &[1, 2]), (vec![], 0));
    }

    #[test]
    fn a_write_gone_before_one_kept_is_a_violation() {
        let (v, lost) = run(true, &[1, 2, 3], &[1, 3]);
        assert_eq!(v, vec!["batch 2 is gone, and a later one is kept"]);
        assert_eq!(lost, 0);
    }

    #[test]
    fn without_the_allowance_every_loss_is_a_violation() {
        assert_eq!(
            run(false, &[1, 2, 3], &[1]),
            (vec!["batch 2 is gone".into(), "batch 3 is gone".into()], 0)
        );
    }
}
