//! The `solidb user …` binary end to end against a real server (card #1187;
//! cli_user_tests drives its library, UserClient): every
//! subcommand, checked by what the server then does — the new user logs
//! in, a role shows and goes, a password changes, a deleted user is
//! refused — and the exit status of a refusal.

use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const ADMIN: &str = "cli-admin-pass-1";

struct Server {
    child: Child,
    url: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(dir: &std::path::Path) -> Server {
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
        .args(["--no-lua", "--dev"])
        .env("SOLIDB_ADMIN_PASSWORD", ADMIN)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let url = format!("http://127.0.0.1:{port}");
    let began = Instant::now();
    while login(&url, "admin", ADMIN).is_none() {
        assert!(
            began.elapsed() < Duration::from_secs(30),
            "the server did not answer"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    Server { child, url }
}

fn login(url: &str, user: &str, password: &str) -> Option<String> {
    let r = Client::new()
        .post(format!("{url}/auth/login"))
        .json(&json!({"username": user, "password": password}))
        .send()
        .ok()?;
    r.json::<Value>().ok()?["token"]
        .as_str()
        .map(str::to_string)
}

/// `solidb user ARGS` as admin, `stdin` fed to it.
fn cli(s: &Server, args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_solidb"))
        .arg("user")
        .args(args)
        .args(["--server", &s.url])
        .env("SOLIDB_PASSWORD", ADMIN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn ok_cli(s: &Server, args: &[&str], stdin: &str) -> String {
    let o = cli(s, args, stdin);
    assert!(
        o.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).to_string()
}

fn roles(s: &Server, user: &str) -> Vec<(String, Option<String>)> {
    let v: Value = serde_json::from_str(&ok_cli(s, &["roles", user, "--json"], "")).unwrap();
    let list = v
        .as_array()
        .cloned()
        .or_else(|| v["roles"].as_array().cloned())
        .unwrap_or_default();
    let mut out: Vec<_> = list
        .iter()
        .map(|r| {
            (
                r["role"]
                    .as_str()
                    .or(r["role_name"].as_str())
                    .unwrap_or("")
                    .to_string(),
                r["database"].as_str().map(str::to_string),
            )
        })
        .collect();
    out.sort();
    out
}

#[test]
fn every_user_subcommand_does_what_it_says() {
    let tmp = TempDir::new().unwrap();
    let s = start(tmp.path());

    ok_cli(
        &s,
        &["create", "ana", "--role", "viewer", "--password-stdin"],
        "ana-password-one\n",
    );
    assert!(
        login(&s.url, "ana", "ana-password-one").is_some(),
        "the new user logs in"
    );
    assert!(ok_cli(&s, &["list"], "").contains("ana"));
    let listed: Value = serde_json::from_str(&ok_cli(&s, &["list", "--json"], "")).unwrap();
    assert!(listed.to_string().contains("\"ana\""), "{listed}");
    assert_eq!(roles(&s, "ana"), vec![("viewer".to_string(), None)]);

    // A role limited to a database needs the database.
    let token = login(&s.url, "admin", ADMIN).unwrap();
    let made = Client::new()
        .post(format!("{}/_api/database", s.url))
        .bearer_auth(token)
        .json(&json!({"name": "shop"}))
        .send()
        .unwrap();
    assert!(made.status().is_success());
    ok_cli(&s, &["grant", "ana", "editor", "--database", "shop"], "");
    assert!(roles(&s, "ana").contains(&("editor".to_string(), Some("shop".to_string()))));
    ok_cli(&s, &["revoke", "ana", "editor", "--database", "shop"], "");
    assert_eq!(roles(&s, "ana"), vec![("viewer".to_string(), None)]);

    ok_cli(
        &s,
        &["passwd", "ana", "--password-stdin"],
        "ana-password-two\n",
    );
    assert!(
        login(&s.url, "ana", "ana-password-one").is_none(),
        "the old password still works"
    );
    assert!(
        login(&s.url, "ana", "ana-password-two").is_some(),
        "the new password does not"
    );

    ok_cli(&s, &["delete", "ana"], "");
    assert!(
        login(&s.url, "ana", "ana-password-two").is_none(),
        "a deleted user logs in"
    );
    assert!(!ok_cli(&s, &["list"], "").contains("ana"));

    // Refusals end with a failing status: a user that is not there, and a
    // wrong admin password.
    let gone = cli(&s, &["delete", "nobody"], "");
    assert!(!gone.status.success(), "deleting nobody succeeded");
    let wrong = Command::new(env!("CARGO_BIN_EXE_solidb"))
        .args(["user", "list", "--server", &s.url])
        .env("SOLIDB_PASSWORD", "not-the-password")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        !wrong.status.success(),
        "a wrong admin password listed users"
    );
}
