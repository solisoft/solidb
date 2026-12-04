//! `solidb scripts …` end to end against a real server with Lua (card
//! #1233): every subcommand but `watch`, checked by what the server then
//! does — a pushed script answers its route, a deleted one no longer does —
//! and by the files and exit statuses the CLI leaves.

use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const ADMIN: &str = "scripts-admin-pass-1";
const DB: &str = "cli_scripts";

struct Server {
    child: Child,
    port: u16,
    url: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(dir: &Path) -> Server {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(env!("CARGO_BIN_EXE_solidb"))
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--data-dir",
        ])
        .arg(dir)
        .arg("--dev")
        .env("SOLIDB_ADMIN_PASSWORD", ADMIN)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let url = format!("http://127.0.0.1:{port}");
    let began = Instant::now();
    while token(&url).is_none() {
        assert!(
            began.elapsed() < Duration::from_secs(30),
            "the server did not answer"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    Server { child, port, url }
}

fn token(url: &str) -> Option<String> {
    let r = Client::new()
        .post(format!("{url}/auth/login"))
        .json(&json!({"username": "admin", "password": ADMIN}))
        .send()
        .ok()?;
    r.json::<Value>().ok()?["token"]
        .as_str()
        .map(str::to_string)
}

/// `solidb scripts ARGS` in `dir`. The environment names no server, key or
/// database, so only the directory's configuration counts.
fn scripts(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_solidb"))
        .arg("scripts")
        .args(args)
        .current_dir(dir)
        .env_remove("SOLIDB_API_KEY")
        .env_remove("SOLIDB_HOST")
        .env_remove("SOLIDB_PORT")
        .env_remove("SOLIDB_DATABASE")
        .env_remove("SOLIDB_SERVICE")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let o = scripts(dir, args);
    assert!(o.status.success(), "scripts {args:?} failed: {}", text(&o));
    text(&o)
}

/// GET a script's route, as the admin.
fn call(s: &Server, path: &str) -> (u16, Value) {
    let r = Client::new()
        .get(format!("{}/api/{DB}/default/{path}", s.url))
        .bearer_auth(token(&s.url).unwrap())
        .send()
        .unwrap();
    let status = r.status().as_u16();
    (status, r.json().unwrap_or(Value::Null))
}

/// A directory set up for the server: `init`, then `login`.
fn workspace(s: &Server) -> TempDir {
    let dir = TempDir::new().unwrap();
    let port = s.port.to_string();
    ok(
        dir.path(),
        &["init", "--host", "127.0.0.1", "--port", &port, "--db", DB],
    );
    assert!(dir.path().join("solidb-scripts.toml").exists());
    ok(
        dir.path(),
        &["login", "--username", "admin", "--password", ADMIN],
    );
    dir
}

#[test]
fn every_scripts_subcommand_does_what_it_says() {
    let data = TempDir::new().unwrap();
    let s = start(data.path());
    let r = Client::new()
        .post(format!("{}/_api/database", s.url))
        .bearer_auth(token(&s.url).unwrap())
        .json(&json!({"name": DB}))
        .send()
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().unwrap_or_default());

    let work = workspace(&s);
    let w = work.path();
    std::fs::write(
        w.join("hello.lua"),
        "-- @methods GET\nreturn { message = 'hi ' .. (request.query.name or 'nobody') }\n",
    )
    .unwrap();
    std::fs::create_dir_all(w.join("greet")).unwrap();
    std::fs::write(
        w.join("greet/loud.lua"),
        "-- @methods GET\nreturn { message = 'HELLO' }\n",
    )
    .unwrap();

    // push: both routes answer.
    ok(w, &["push"]);
    assert_eq!(
        call(&s, "hello?name=Ann"),
        (200, json!({"message": "hi Ann"}))
    );
    assert_eq!(call(&s, "greet/loud"), (200, json!({"message": "HELLO"})));

    // list names both.
    let listed = ok(w, &["list"]);
    assert!(
        listed.contains("hello") && listed.contains("greet/loud"),
        "{listed}"
    );

    // diff: nothing, then the local change.
    std::fs::write(
        w.join("hello.lua"),
        "-- @methods GET\nreturn { message = 'hello ' .. (request.query.name or 'nobody') }\n",
    )
    .unwrap();
    let diff = ok(w, &["diff"]);
    assert!(diff.contains("hello"), "{diff}");
    ok(w, &["push", "hello.lua"]);
    assert_eq!(
        call(&s, "hello?name=Ann"),
        (200, json!({"message": "hello Ann"}))
    );

    // pull into another directory: the server's scripts come down.
    let other = workspace(&s);
    ok(other.path(), &["pull", "--force"]);
    let pulled = std::fs::read_to_string(other.path().join("hello.lua")).unwrap();
    assert!(pulled.contains("'hello '"), "{pulled}");
    assert!(other.path().join("greet/loud.lua").exists());

    // test: a passing file passes, a failing one fails the command.
    std::fs::create_dir_all(w.join("tests")).unwrap();
    std::fs::write(
        w.join("tests/hello_test.lua"),
        r#"describe("hello", function()
  it("greets by name", function()
    local res = http.get("/hello?name=Bo")
    expect(res.status):to_equal(200)
    expect(res.body.message):to_equal("hello Bo")
  end)
end)
"#,
    )
    .unwrap();
    let passed = ok(w, &["test"]);
    assert!(passed.contains("greets by name"), "{passed}");
    std::fs::write(
        w.join("tests/wrong_test.lua"),
        r#"describe("wrong", function()
  it("expects another greeting", function()
    local res = http.get("/hello?name=Bo")
    expect(res.body.message):to_equal("bye Bo")
  end)
end)
"#,
    )
    .unwrap();
    let failed = scripts(w, &["test"]);
    assert!(!failed.status.success(), "{}", text(&failed));
    assert!(
        text(&failed).contains("expects another greeting"),
        "{}",
        text(&failed)
    );

    // delete: the route is gone.
    ok(w, &["delete", "greet/loud"]);
    assert_eq!(call(&s, "greet/loud").0, 404);
    assert_eq!(call(&s, "hello?name=Ann").0, 200);

    // logout: the token leaves the configuration, and the server refuses.
    ok(w, &["logout"]);
    let refused = scripts(w, &["list"]);
    assert!(!refused.status.success(), "{}", text(&refused));
}
