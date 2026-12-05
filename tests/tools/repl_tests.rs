//! `solidb-repl` driven through its stdin: its dot commands, how it prints
//! results, output, errors and refusals, the session it keeps — against a
//! scripted server, and against a real one.

use crate::support::{free_port, run, text, Mock, Req, Resp, Server};
use serde_json::json;
use tempfile::TempDir;

const REPL: &str = env!("CARGO_BIN_EXE_solidb-repl");

fn answer(code: &str, session: &str) -> Resp {
    let ok = |result: serde_json::Value, output: Vec<&str>| {
        Resp::Json(
            200,
            json!({"result": result, "output": output, "execution_time_ms": 1.25, "session_id": session}),
        )
    };
    match code {
        "obj" => ok(
            json!({"a": 1, "list": [1, 2, 3, 4], "nested": {"x": null, "deep": [{"k": "v"}]},
                   "empty": {}, "arr": [], "s": "str", "f": 1.5, "no": false}),
            vec!["printed line", "second"],
        ),
        "small" => ok(json!([true, false, "s"]), vec![]),
        "nil" => ok(json!(null), vec!["only output"]),
        "multi \nline" => ok(json!("joined"), vec![]),
        "err_line" => Resp::Json(
            200,
            json!({"result": null, "output": [], "execution_time_ms": 0.5, "session_id": session,
                   "error": {"message": "boom", "line": 3}}),
        ),
        "err" => Resp::Json(
            200,
            json!({"result": null, "output": [], "execution_time_ms": 0.5, "session_id": session,
                   "error": {"message": "plain"}}),
        ),
        "fail" => Resp::Raw(500, "text/plain", b"kaput".to_vec()),
        _ => Resp::Raw(200, "application/json", b"not json".to_vec()),
    }
}

#[test]
fn repl_commands_and_printing_against_a_scripted_server() {
    let home = TempDir::new().unwrap();
    let mock = Mock::start(|r: &Req| {
        let code = r.json()["code"].as_str().unwrap_or("").to_string();
        answer(&code, "s1")
    });
    let url = format!("http://127.0.0.1:{}", mock.port);
    let script = ".help\n.status\nobj\n.status\nsmall\nnil\nerr_line\nerr\nfail\ngarbage\n\
                  multi \\\nline\n.db\n.db other\n.status\nobj\n.reset\nobj\n.clear\n.bogus\n\n.exit\nnever sent\n";
    let o = run(
        REPL,
        &["-s", &url, "-d", "shop", "-k", "key-123"],
        script,
        &[("HOME", home.path().to_str().unwrap())],
    );
    let (out, err) = text(&o);
    assert!(o.status.success(), "{err}");
    for want in [
        "SoliDB Interactive REPL",
        &format!("Connected to: {url}"),
        "Database: shop",
        "Commands:",
        "Lua API:",
        "Session: (none)",
        "Session: s1",
        "  > printed line",
        "  > second",
        "  a: 1",
        "  list: [\n",
        "  x: nil",
        "  empty: {}",
        "  arr: []",
        "  s: \"str\"",
        "  f: 1.5",
        "  no: false",
        "  k: \"v\"",
        "[ true, false, \"s\" ]",
        "  > only output",
        "Error: boom (line 3)",
        "Error: plain",
        "Error: Server error 500 Internal Server Error: kaput",
        "Error: Parse error",
        "\"joined\"",
        "(1.25ms)",
        "Usage: .db <database_name>",
        "Switched to database: other",
        "Session reset",
        "Unknown command: .bogus",
        "Goodbye!",
    ] {
        assert!(out.contains(want), "no '{want}' in:\n{out}");
    }
    // The null result prints nothing but the output and the timing.
    assert!(!out.contains("\nnil\n"), "{out}");

    let reqs = mock.requests.lock().unwrap().clone();
    let sent: Vec<(String, String, Option<String>)> = reqs
        .iter()
        .map(|r| {
            let b = r.json();
            (
                r.path.clone(),
                b["code"].as_str().unwrap().to_string(),
                b["session_id"].as_str().map(String::from),
            )
        })
        .collect();
    assert!(reqs
        .iter()
        .all(|r| r.header("x-api-key") == Some("key-123")));
    // First call opens the session, the next ones carry it.
    assert_eq!(
        sent[0],
        ("/_api/database/shop/repl".into(), "obj".into(), None)
    );
    assert_eq!(sent[1].2.as_deref(), Some("s1"));
    assert!(sent.iter().any(|s| s.1 == "multi \nline"));
    // `.db other` switches the path and starts a new session; so does `.reset`.
    let other: Vec<_> = sent
        .iter()
        .filter(|s| s.0 == "/_api/database/other/repl")
        .collect();
    assert_eq!(other.len(), 2, "{sent:?}");
    assert_eq!(other[0].2, None);
    assert_eq!(other[1].2, None);
    assert!(!sent.iter().any(|s| s.1 == "never sent"));
    assert!(home.path().join(".solidb_history").exists());
}

#[test]
fn repl_end_of_input_and_unreachable_server() {
    let home = TempDir::new().unwrap();
    let url = format!("http://127.0.0.1:{}", free_port());
    // No .exit: end of input ends the session; a multiline buffer left
    // open is dropped.
    let o = run(
        REPL,
        &["--server", &url],
        "return 1\nopen \\\n",
        &[("HOME", home.path().to_str().unwrap())],
    );
    let (out, _) = text(&o);
    assert!(o.status.success());
    assert!(out.contains("Database: _system"), "{out}");
    assert!(out.contains("Error: Connection error"), "{out}");
    assert!(out.contains("Goodbye!"), "{out}");
}

#[test]
fn repl_against_a_real_server() {
    let tmp = TempDir::new().unwrap();
    let s = Server::start(&tmp.path().join("srv"), true);
    let key = s.call(
        "POST",
        "/_api/auth/api-keys",
        Some(json!({"name": "repl", "roles": ["admin"]})),
    )["key"]
        .as_str()
        .unwrap()
        .to_string();
    let o = run(
        REPL,
        &["-s", &s.url(), "-k", &key],
        "print('hello from lua')\nreturn 6 * 7\nerror('boom here')\n.exit\n",
        &[("HOME", tmp.path().to_str().unwrap())],
    );
    let (out, err) = text(&o);
    assert!(o.status.success(), "{err}");
    if cfg!(feature = "lua") {
        assert!(out.contains("  > hello from lua"), "{out}");
        assert!(out.contains("42"), "{out}");
        assert!(out.contains("boom here"), "{out}");
    } else {
        // A build without Lua refuses the REPL, and says so.
        assert!(out.contains("Error: Server error 501"), "{out}");
    }
    // A wrong key is refused by the server.
    let o = run(
        REPL,
        &["-s", &s.url(), "-k", "not-a-key"],
        "return 1\n",
        &[("HOME", tmp.path().to_str().unwrap())],
    );
    let (out, _) = text(&o);
    assert!(out.contains("Error: Server error 401"), "{out}");
}
