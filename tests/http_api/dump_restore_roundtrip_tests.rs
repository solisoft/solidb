//! `solidb-dump` then `solidb-restore` into an empty server gives the same
//! database (card #1185): every document with its key and fields, edges,
//! indexes with their kind and uniqueness, a vector index, and a columnar
//! collection's rows. Two real servers, the binaries of this build.

use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const PASSWORD: &str = "roundtrip-pass-1";

struct Server {
    child: Child,
    port: u16,
    token: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn start(dir: &std::path::Path) -> Server {
    let port = free_port();
    let child = Command::new(env!("CARGO_BIN_EXE_solidb"))
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--data-dir",
        ])
        .arg(dir)
        .args(["--no-lua", "--dev"])
        .env("SOLIDB_ADMIN_PASSWORD", PASSWORD)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the server starts");
    let client = Client::new();
    let began = Instant::now();
    let token = loop {
        if let Ok(r) = client
            .post(format!("http://127.0.0.1:{port}/auth/login"))
            .json(&json!({"username": "admin", "password": PASSWORD}))
            .send()
        {
            if let Ok(body) = r.json::<Value>() {
                if let Some(t) = body["token"].as_str() {
                    break t.to_string();
                }
            }
        }
        assert!(
            began.elapsed() < Duration::from_secs(30),
            "the server did not answer"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    Server { child, port, token }
}

impl Server {
    fn call(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let url = format!("http://127.0.0.1:{}{path}", self.port);
        let client = Client::new();
        let req = match method {
            "GET" => client.get(&url),
            _ => client.post(&url),
        }
        .bearer_auth(&self.token);
        let req = match body {
            Some(b) => req.json(&b),
            None => req,
        };
        let r = req.send().unwrap();
        let status = r.status();
        let v: Value = r.json().unwrap_or(Value::Null);
        assert!(status.is_success(), "{method} {path}: {status} {v}");
        v
    }

    fn query(&self, q: &str) -> Vec<Value> {
        let v = self.call(
            "POST",
            "/_api/database/app/cursor",
            Some(json!({"query": q, "batchSize": 100000})),
        );
        v["result"].as_array().cloned().unwrap_or_default()
    }
}

fn populate(s: &Server) {
    s.call("POST", "/_api/database", Some(json!({"name": "app"})));
    for (name, kind) in [
        ("people", "document"),
        ("knows", "edge"),
        ("emb", "document"),
    ] {
        s.call(
            "POST",
            "/_api/database/app/collection",
            Some(json!({"name": name, "type": kind})),
        );
    }
    s.query(
        "FOR i IN 0..199 INSERT {_key: CONCAT('p', i), email: CONCAT('u', i, '@x.org'), \
         age: i % 70, name: i % 3 == 0 ? 'Zoë' : CONCAT('n', i), score: i / 7, \
         big: 9007199254740993, tags: i % 2 == 0 ? ['a', 'b'] : [], \
         addr: {city: i % 5 == 0 ? null : 'Lyon', zip: i}} INTO people",
    );
    s.query(
        "FOR i IN 0..149 INSERT {_from: CONCAT('people/p', i), _to: CONCAT('people/p', (i * 7) % 200), \
         since: 2000 + i % 20} INTO knows",
    );
    s.query("FOR i IN 0..59 INSERT {_key: CONCAT('e', i), v: [i % 7, i % 5, i % 3, 1]} INTO emb");
    s.call(
        "POST",
        "/_api/database/app/index/people",
        Some(json!({"name": "by_email", "fields": ["email"], "unique": true})),
    );
    s.call(
        "POST",
        "/_api/database/app/index/people",
        Some(json!({"name": "by_age", "fields": ["age", "name"]})),
    );
    s.call(
        "POST",
        "/_api/database/app/index/people",
        Some(json!({"name": "by_name_hash", "fields": ["name"], "type": "hash"})),
    );
    s.call(
        "POST",
        "/_api/database/app/index/knows",
        Some(json!({"name": "by_since", "fields": ["since"]})),
    );
    s.call(
        "POST",
        "/_api/database/app/vector/emb",
        Some(json!({"name": "emb_v", "field": "v", "dimension": 4, "metric": "cosine"})),
    );
    s.call(
        "POST",
        "/_api/database/app/columnar",
        Some(json!({"name": "metrics", "columns": [
            {"name": "host", "type": "string"}, {"name": "cpu", "type": "float64", "nullable": true},
            {"name": "n", "type": "int64"}]})),
    );
    let rows: Vec<Value> = (0..300)
        .map(|i| json!({"host": format!("h{}", i % 4), "cpu": if i % 9 == 0 { Value::Null } else { json!(i as f64 / 8.0) }, "n": i}))
        .collect();
    s.call(
        "POST",
        "/_api/database/app/columnar/metrics/insert",
        Some(json!({"rows": rows})),
    );
}

/// What must come back the same: documents without their revision,
/// indexes by name, the vector index, the columnar rows.
fn snapshot(s: &Server) -> Value {
    let docs = |c: &str| s.query(&format!("FOR d IN {c} SORT d._key RETURN UNSET(d, '_rev')"));
    let mut indexes = Vec::new();
    for c in ["people", "knows"] {
        let v = s.call("GET", &format!("/_api/database/app/index/{c}"), None);
        let mut list: Vec<Value> = v["indexes"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|i| {
                json!([
                    c,
                    i["name"],
                    i["fields"],
                    i["index_type"],
                    i["unique"],
                    i["indexed_documents"]
                ])
            })
            .collect();
        list.sort_by_key(|v| v.to_string());
        indexes.extend(list);
    }
    let vectors = s.call("GET", "/_api/database/app/vector/emb", None)["indexes"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|i| json!([i["name"], i["field"], i["dimension"], i["metric"]]))
        .collect::<Vec<_>>();
    let search = s.call(
        "POST",
        "/_api/database/app/vector/emb/emb_v/search",
        Some(json!({"vector": [3, 2, 1, 1], "limit": 3})),
    )["results"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|r| r["doc_key"].clone())
        .collect::<Vec<_>>();
    json!({
        "people": docs("people"),
        "knows": s.query("FOR e IN knows SORT e._from, e._to, e.since RETURN [e._from, e._to, e.since]"),
        "emb": docs("emb"),
        "indexes": indexes,
        "vectors": vectors,
        "search": search,
        "metrics": s.query("FOR m IN metrics SORT m.n RETURN [m.host, m.cpu, m.n]"),
    })
}

#[test]
fn dump_then_restore_gives_the_same_database() {
    let tmp = TempDir::new().unwrap();
    let a = start(&tmp.path().join("a"));
    populate(&a);
    let before = snapshot(&a);
    assert_eq!(before["people"].as_array().unwrap().len(), 200);
    assert_eq!(before["metrics"].as_array().unwrap().len(), 300);

    let file = tmp.path().join("app.dump");
    let out = Command::new(env!("CARGO_BIN_EXE_solidb-dump"))
        .args([
            "-H",
            "127.0.0.1",
            "-P",
            &a.port.to_string(),
            "-d",
            "app",
            "-u",
            "admin",
            "-p",
            PASSWORD,
            "-o",
        ])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "dump: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    drop(a);

    let b = start(&tmp.path().join("b"));
    let out = Command::new(env!("CARGO_BIN_EXE_solidb-restore"))
        .args([
            "-H",
            "127.0.0.1",
            "-P",
            &b.port.to_string(),
            "-u",
            "admin",
            "-p",
            PASSWORD,
            "--create-database",
            "-i",
        ])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "restore: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = snapshot(&b);

    let mut wrong = Vec::new();
    for part in [
        "people", "knows", "emb", "indexes", "vectors", "search", "metrics",
    ] {
        if before[part] != after[part] {
            let cut = |v: &Value| v.to_string().chars().take(600).collect::<String>();
            wrong.push(format!(
                "{part}:\n  before {}\n  after  {}",
                cut(&before[part]),
                cut(&after[part])
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
