//! What the tool tests share: a throwaway server stopped with SIGTERM (so
//! the coverage profile of every process is written), a scripted HTTP
//! server standing in for SoliDB where a real one cannot be made to fail,
//! and a runner for the binaries of this build.

use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const PASSWORD: &str = "tools-pass-1";

/// One real server at a time: each holds a storage engine and a few hundred
/// MB, and the harness runs its tests in parallel.
static SERVER_SLOT: Mutex<()> = Mutex::new(());

pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub struct Server {
    child: Child,
    pub port: u16,
    pub token: String,
    _slot: MutexGuard<'static, ()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        // SIGTERM, not SIGKILL: the server shuts down and writes its profile.
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        let began = Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if began.elapsed() < Duration::from_secs(20) => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }
}

impl Server {
    /// A server on a free port; `lua` runs it with its Lua runtime when the
    /// build has one.
    pub fn start(dir: &std::path::Path, lua: bool) -> Server {
        let slot = SERVER_SLOT.lock().unwrap_or_else(|e| e.into_inner());
        let port = free_port();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_solidb"));
        cmd.args([
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--data-dir",
        ])
        .arg(dir)
        .arg("--dev");
        if !(lua && cfg!(feature = "lua")) {
            cmd.arg("--no-lua");
        }
        let child = cmd
            .env("SOLIDB_ADMIN_PASSWORD", PASSWORD)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the server starts");
        let began = Instant::now();
        let client = Client::new();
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
                began.elapsed() < Duration::from_secs(60),
                "the server did not answer"
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        Server {
            child,
            port,
            token,
            _slot: slot,
        }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// `(status, body)` of a request as admin.
    pub fn send(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let url = format!("{}{path}", self.url());
        let client = Client::new();
        let req = match method {
            "GET" => client.get(&url),
            "PUT" => client.put(&url),
            "DELETE" => client.delete(&url),
            _ => client.post(&url),
        }
        .bearer_auth(&self.token);
        let req = match body {
            Some(b) => req.json(&b),
            None => req,
        };
        let r = req.send().unwrap();
        let status = r.status().as_u16();
        (status, r.json().unwrap_or(Value::Null))
    }

    /// A request that must succeed.
    pub fn call(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, v) = self.send(method, path, body);
        assert!(
            (200..300).contains(&status),
            "{method} {path}: {status} {v}"
        );
        v
    }

    pub fn query(&self, db: &str, q: &str) -> Vec<Value> {
        let v = self.call(
            "POST",
            &format!("/_api/database/{db}/cursor"),
            Some(json!({"query": q, "batchSize": 100000, "cache": false})),
        );
        v["result"].as_array().cloned().unwrap_or_default()
    }

    /// How many documents `coll` holds.
    pub fn count(&self, db: &str, coll: &str) -> u64 {
        self.call(
            "GET",
            &format!("/_api/database/{db}/collection/{coll}/count"),
            None,
        )["count"]
            .as_u64()
            .unwrap()
    }

    /// Upload `data` into the blob collection `coll`; the key it got.
    pub fn upload_blob(&self, db: &str, coll: &str, name: &str, data: Vec<u8>) -> String {
        let part = reqwest::blocking::multipart::Part::bytes(data)
            .file_name(name.to_string())
            .mime_str("application/octet-stream")
            .unwrap();
        let form = reqwest::blocking::multipart::Form::new().part("file", part);
        let r = Client::new()
            .post(format!("{}/_api/blob/{db}/{coll}", self.url()))
            .bearer_auth(&self.token)
            .multipart(form)
            .send()
            .unwrap();
        assert!(r.status().is_success(), "blob upload: {}", r.status());
        let v: Value = r.json().unwrap();
        v["_key"]
            .as_str()
            .or(v["key"].as_str())
            .unwrap_or_else(|| panic!("no key in {v}"))
            .to_string()
    }

    pub fn download_blob(&self, db: &str, coll: &str, key: &str) -> Vec<u8> {
        let r = Client::new()
            .get(format!("{}/_api/blob/{db}/{coll}/{key}", self.url()))
            .bearer_auth(&self.token)
            .send()
            .unwrap();
        assert!(r.status().is_success(), "blob download: {}", r.status());
        r.bytes().unwrap().to_vec()
    }
}

/// Run a binary of this build with `args`, `stdin` fed to it, no inherited
/// password and no colours, to completion.
pub fn run(bin: &str, args: &[&str], stdin: &str, env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env_remove("SOLIDB_PASSWORD")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    {
        let mut input = child.stdin.take().unwrap();
        let _ = input.write_all(stdin.as_bytes());
    }
    child.wait_with_output().unwrap()
}

pub fn text(o: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&o.stdout).to_string(),
        String::from_utf8_lossy(&o.stderr).to_string(),
    )
}

/// Every JSON line of a dump (binary blob payloads are skipped).
pub fn records(dump: &[u8]) -> Vec<Value> {
    dump.split(|b| *b == b'\n')
        .filter_map(|l| serde_json::from_slice::<Value>(l).ok())
        .collect()
}

// ---------------------------------------------------------------------------
// Scripted HTTP server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Req {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Req {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The path without its query string.
    pub fn route(&self) -> &str {
        self.path.split('?').next().unwrap_or("")
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

#[derive(Clone)]
pub enum Resp {
    /// Status and JSON body.
    Json(u16, Value),
    /// Status, content type, raw body.
    Raw(u16, &'static str, Vec<u8>),
    /// Close the connection without answering.
    Hangup,
}

type Handler = dyn Fn(&Req) -> Resp + Send + Sync;

pub struct Mock {
    pub port: u16,
    pub requests: Arc<Mutex<Vec<Req>>>,
}

impl Mock {
    pub fn start(handler: impl Fn(&Req) -> Resp + Send + Sync + 'static) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let seen = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let handler = handler.clone();
                let seen = seen.clone();
                std::thread::spawn(move || serve(stream, &*handler, &seen));
            }
        });
        Mock { port, requests }
    }

    /// Requests to exactly `path` (query string left out).
    pub fn exact(&self, method: &str, path: &str) -> Vec<Req> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == method && r.route() == path)
            .cloned()
            .collect()
    }

    pub fn find(&self, method: &str, path_prefix: &str) -> Vec<Req> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == method && r.path.starts_with(path_prefix))
            .cloned()
            .collect()
    }
}

fn serve(stream: TcpStream, handler: &Handler, seen: &Mutex<Vec<Req>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut stream = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        let mut length = 0usize;
        let mut chunked = false;
        let mut headers = Vec::new();
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h).unwrap_or(0) == 0 {
                return;
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
            let lower = h.to_ascii_lowercase();
            if let Some(v) = lower.strip_prefix("content-length:") {
                length = v.trim().parse().unwrap_or(0);
            }
            if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
                chunked = true;
            }
        }
        let mut body = Vec::new();
        if chunked {
            loop {
                let mut size = String::new();
                reader.read_line(&mut size).unwrap();
                let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
                let mut chunk = vec![0u8; n + 2];
                reader.read_exact(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
            }
        } else {
            body.resize(length, 0);
            if reader.read_exact(&mut body).is_err() {
                return;
            }
        }
        let req = Req {
            method,
            path,
            headers,
            body,
        };
        seen.lock().unwrap().push(req.clone());
        let (status, ctype, payload) = match handler(&req) {
            Resp::Json(s, v) => (s, "application/json", v.to_string().into_bytes()),
            Resp::Raw(s, c, b) => (s, c, b),
            Resp::Hangup => return,
        };
        let head = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n",
            payload.len()
        );
        if stream.write_all(head.as_bytes()).is_err() || stream.write_all(&payload).is_err() {
            return;
        }
    }
}
