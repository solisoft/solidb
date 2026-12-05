//! `solidb scripts test`'s runner (`scripts::test_runner`) and the `http`
//! module it gives test files (`scripts::test_http`), run on Lua test files
//! against a local echo server: which tests pass, which fail and with what
//! message, and what each `http` call sent.
//!
//! Built with the `lua` feature only. Also mounted by the root package's
//! `tests/lua` harness (`#[path]`), the one the coverage job runs with Lua.
#![cfg(feature = "lua")]

use solidb_cli::scripts::config::Config;
use solidb_cli::scripts::test_http::TestHttpClient;
use solidb_cli::scripts::test_runner::{
    TestResult, TestRunner, TestRunnerConfig, TestStatus, TestSummary,
};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A server answering every request with what it received, as JSON:
/// `/text…` answers plain text, `/status/N…` answers status N.
fn echo_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap_or(0);
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let mut headers = HashMap::new();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.trim_end().split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let len: usize = headers
                    .get("content-length")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                let (status, reply) = if path.contains("/text") {
                    (200, "plain text".to_string())
                } else {
                    let status = path
                        .split("/status/")
                        .nth(1)
                        .and_then(|s| s.get(..3))
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(200);
                    let body: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                    let reply = serde_json::json!({
                        "method": method,
                        "path": path,
                        "auth": headers.get("authorization"),
                        "custom": headers.get("x-custom"),
                        "content_type": headers.get("content-type"),
                        "body": body,
                    });
                    (status, reply.to_string())
                };
                let mut stream = reader.into_inner();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nX-Echo: yes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            });
        }
    });
    url
}

fn dead_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}")
}

fn config(url: &str, token: &str) -> Config {
    let (host, port) = url.trim_start_matches("http://").split_once(':').unwrap();
    let mut config = Config::new(host.into(), port.parse().unwrap(), "shop".into());
    config.service = "svc".into();
    config.auth_token = token.into();
    config
}

/// A scripts directory whose `tests/` holds `files`.
fn scripts_dir(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, code) in files {
        let path = dir.path().join("tests").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, code).unwrap();
    }
    dir
}

fn run(dir: &Path, config: Config, runner: TestRunnerConfig) -> TestSummary {
    TestRunner::new(config, dir.to_path_buf(), runner)
        .run()
        .unwrap()
}

/// Each test's outcome by name: `Ok(())` or the failure message.
fn outcomes(summary: &TestSummary) -> HashMap<String, Result<(), String>> {
    summary
        .results
        .iter()
        .map(|r| {
            let outcome = match &r.status {
                TestStatus::Passed => Ok(()),
                TestStatus::Failed(m) => Err(m.clone()),
                TestStatus::Skipped => Err("skipped".into()),
            };
            (r.name.clone(), outcome)
        })
        .collect()
}

/// The matchers: `(name, body, None)` passes, `(name, body, Some(text))`
/// fails with a message holding `text`.
const MATCHERS: &[(&str, &str, Option<&str>)] = &[
    ("int equals int", "expect(1):to_equal(1)", None),
    ("int equals float", "expect(1):to_equal(1.0)", None),
    ("float equals int", "expect(2.0):to_equal(2)", None),
    ("float equals float", "expect(1.5):to_equal(1.5)", None),
    ("strings equal", "expect('a'):to_equal('a')", None),
    ("nil equals nil", "expect(nil):to_equal(nil)", None),
    ("booleans equal", "expect(true):to_equal(true)", None),
    ("tables equal deeply", "expect({a=1, b={2, 3}}):to_equal({a=1, b={2, 3}})", None),
    ("exists", "expect(0):to_exist()", None),
    ("is nil", "expect(nil):to_be_nil()", None),
    ("contains", "expect('hello'):to_contain('ell')", None),
    ("matches", "expect('abc123'):to_match('^[a-z]+\\\\d+$')", None),
    ("greater int", "expect(5):to_be_greater_than(4)", None),
    ("greater float", "expect(4.5):to_be_greater_than(4)", None),
    ("less int", "expect(3):to_be_less_than(4)", None),
    ("less float", "expect(3.5):to_be_less_than(4)", None),
    ("throws", "expect(function() error('x') end):to_throw()", None),
    ("is true", "expect(true):to_be_true()", None),
    ("is false", "expect(false):to_be_false()", None),
    ("unsafe globals are gone", "expect(os):to_be_nil(); expect(io):to_be_nil(); expect(debug):to_be_nil(); expect(loadfile):to_be_nil(); expect(dofile):to_be_nil()", None),
    ("print takes anything", "print('s', 1, 1.5, true, nil, {}, print)", None),
    ("ints differ", "expect(1):to_equal(2)", Some("Expected 1 to equal 2")),
    ("floats differ", "expect(1.5):to_equal(2.5)", Some("Expected 1.5 to equal 2.5")),
    ("string is no number", "expect('a'):to_equal(1)", Some("Expected \"a\" to equal 1")),
    ("booleans differ", "expect(true):to_equal(false)", Some("Expected true to equal false")),
    ("tables differ in size", "expect({a=1}):to_equal({a=1, b=2})", Some("Expected {\"a\":1} to equal")),
    ("tables differ in a value", "expect({a=1}):to_equal({a=2})", Some("Expected {\"a\":1} to equal {\"a\":2}")),
    ("tables differ in a key", "expect({a=1}):to_equal({b=1})", Some("to equal {\"b\":1}")),
    ("functions are shown as such", "expect(nil):to_equal(print)", Some("Expected nil to equal [function]")),
    ("nil does not exist", "expect(nil):to_exist()", Some("Expected value to exist, got nil")),
    ("a number is not nil", "expect(3):to_be_nil()", Some("Expected nil, got 3")),
    ("a float is not nil", "expect(2.5):to_be_nil()", Some("Expected nil, got 2.5")),
    ("a table is not nil", "expect({1, 2}):to_be_nil()", Some("Expected nil, got [1,2]")),
    ("a thread is not nil", "expect(coroutine.create(function() end)):to_be_nil()", Some("Expected nil, got ")),
    ("NaN cannot be shown", "expect({0/0}):to_be_nil()", Some("Invalid number")),
    ("missing substring", "expect('abc'):to_contain('z')", Some("Expected 'abc' to contain 'z'")),
    ("contain needs a string", "expect(1):to_contain('z')", Some("to_contain can only be used with strings")),
    ("no match", "expect('abc'):to_match('^z')", Some("Expected 'abc' to match pattern '^z'")),
    ("bad pattern", "expect('abc'):to_match('(')", Some("Invalid regex")),
    ("match needs a string", "expect(1):to_match('x')", Some("to_match can only be used with strings")),
    ("not greater", "expect(1):to_be_greater_than(1)", Some("Expected 1 to be greater than 1")),
    ("greater needs a number", "expect('x'):to_be_greater_than(1)", Some("to_be_greater_than can only be used with numbers")),
    ("not less", "expect(2):to_be_less_than(1)", Some("Expected 2 to be less than 1")),
    ("less needs a number", "expect('x'):to_be_less_than(1)", Some("to_be_less_than can only be used with numbers")),
    ("does not throw", "expect(function() end):to_throw()", Some("Expected function to throw, but it did not")),
    ("throw needs a function", "expect(1):to_throw()", Some("to_throw can only be used with functions")),
    ("false is not true", "expect(false):to_be_true()", Some("Expected true, got false")),
    ("one is not true", "expect(1):to_be_true()", Some("Expected true, got non-boolean")),
    ("true is not false", "expect(true):to_be_false()", Some("Expected false, got true")),
    ("nil is not false", "expect(nil):to_be_false()", Some("Expected false, got non-boolean")),
    // The message names the test file, not the runner's Rust source.
    ("an error fails the test", "error('plain failure')", Some("a_matchers.lua:")),
];

const JSON_AND_HOOKS: &str = r#"
calls = {}
describe("json module", function()
  it("round-trips values", function()
    local s = json.encode({a = 1, f = 1.5, t = true, list = {1, 2, 3}, nested = {x = "y"}})
    local d = json.decode(s)
    expect(d.a):to_equal(1)
    expect(d.f):to_equal(1.5)
    expect(d.t):to_be_true()
    expect(d.list[3]):to_equal(3)
    expect(d.nested.x):to_equal("y")
    expect(json.encode({[5] = "x"})):to_equal('{"5":"x"}')
    expect(json.encode({[true] = 1})):to_equal("{}")
    expect(json.encode("s")):to_equal('"s"')
    expect(json.encode(nil)):to_equal("null")
    expect(json.encode(print)):to_equal("null")
    local n = json.decode('{"a": null, "big": 1.5e300, "neg": -3, "arr": [], "s": "x"}')
    expect(n.a):to_be_nil()
    expect(n.big):to_be_greater_than(1e299)
    expect(n.neg):to_equal(-3)
    expect(#n.arr):to_equal(0)
    expect(json.decode("18446744073709551615")):to_be_greater_than(1e19)
  end)
  it("refuses what is not JSON", function()
    expect(function() json.decode("{") end):to_throw()
    expect(function() json.encode({0/0}) end):to_throw()
  end)
end)

describe("hooks", function()
  before_all(function() table.insert(calls, "before_all") end)
  before(function() table.insert(calls, "before") end)
  after(function() table.insert(calls, "after") end)
  after_all(function() table.insert(calls, "after_all") end)
  it("first", function() table.insert(calls, "first") end)
  it("second", function()
    table.insert(calls, "second")
    expect(table.concat(calls, ",")):to_equal("before_all,before,first,after,before,second")
  end)
end)

-- Outside a describe: hooks have nowhere to go, tests still run.
before(function() error("never run") end)
after(function() error("never run") end)
after_all(function() end)
it("outside any describe", function()
  expect(calls[#calls]):to_equal("after")
end)
"#;

/// The matchers, json, hooks: each outcome as expected, counted right.
#[test]
fn matchers_json_and_hooks_report_each_outcome() {
    let mut matchers = String::from("describe(\"matchers\", function()\n");
    for (name, body, _) in MATCHERS {
        matchers.push_str(&format!("  it({name:?}, function() {body} end)\n"));
    }
    matchers.push_str("end)\n");
    let dir = scripts_dir(&[
        ("a_matchers.lua", &matchers),
        ("b_json_hooks.lua", JSON_AND_HOOKS),
        // A file that does not load is reported and skipped.
        ("c_broken.lua", "describe('broken', function( end"),
        ("notes.txt", "it('not a test file', function() end)"),
    ]);
    let summary = run(
        dir.path(),
        config(&dead_url(), ""),
        TestRunnerConfig::default(),
    );
    let got = outcomes(&summary);

    for (name, _, want) in MATCHERS {
        match (got.get(*name), want) {
            (Some(Ok(())), None) => {}
            (Some(Err(msg)), Some(text)) => {
                assert!(msg.contains(text), "{name}: {msg:?} lacks {text:?}")
            }
            (other, _) => panic!("{name}: got {other:?}, wanted {want:?}"),
        }
    }
    for name in [
        "round-trips values",
        "refuses what is not JSON",
        "first",
        "second",
        "outside any describe",
    ] {
        assert_eq!(got.get(name), Some(&Ok(())), "{name}");
    }
    let failing = MATCHERS.iter().filter(|m| m.2.is_some()).count();
    assert_eq!(summary.failed, failing);
    assert_eq!(summary.passed, MATCHERS.len() - failing + 5);
    assert_eq!(summary.skipped, 0);
    assert_eq!(summary.results.len(), summary.passed + summary.failed);
    // Each result keeps its describe.
    let first = summary.results.iter().find(|r| r.name == "first").unwrap();
    assert_eq!(first.describe, "hooks");
    let total: Duration = summary.results.iter().map(|r| r.duration).sum();
    assert_eq!(summary.total_duration, total);
}

/// `filter` keeps the describes whose name holds it, in any case; `file`
/// runs one file, relative to `tests/` or absolute.
#[test]
fn filter_and_file_choose_what_runs() {
    let one = "describe('Users API', function() it('u', function() end) end)\n\
               describe('orders', function() it('o', function() end) end)";
    let two = "describe('users again', function() it('u2', function() end) end)";
    let dir = scripts_dir(&[("one.lua", one), ("sub/two.lua", two)]);
    let cfg = || config(&dead_url(), "");

    let runner = TestRunner::new(cfg(), dir.path().to_path_buf(), TestRunnerConfig::default());
    let found = runner.discover_tests();
    assert_eq!(
        found,
        [
            dir.path().join("tests/one.lua"),
            dir.path().join("tests/sub/two.lua")
        ]
    );

    let names = |s: &TestSummary| {
        let mut n: Vec<String> = s.results.iter().map(|r| r.name.clone()).collect();
        n.sort();
        n
    };
    let filtered = run(
        dir.path(),
        cfg(),
        TestRunnerConfig {
            filter: Some("USERS".into()),
            ..Default::default()
        },
    );
    assert_eq!(names(&filtered), ["u", "u2"]);

    let only = run(
        dir.path(),
        cfg(),
        TestRunnerConfig {
            file: Some(PathBuf::from("sub/two.lua")),
            verbose: true,
            ..Default::default()
        },
    );
    assert_eq!(names(&only), ["u2"]);
    let absolute = run(
        dir.path(),
        cfg(),
        TestRunnerConfig {
            file: Some(dir.path().join("tests/one.lua")),
            ..Default::default()
        },
    );
    assert_eq!(names(&absolute), ["o", "u"]);
    let missing = run(
        dir.path(),
        cfg(),
        TestRunnerConfig {
            file: Some(PathBuf::from("none.lua")),
            ..Default::default()
        },
    );
    assert!(missing.results.is_empty());

    // No tests directory: nothing to run, no error.
    let empty = tempfile::tempdir().unwrap();
    let runner = TestRunner::new(
        cfg(),
        empty.path().to_path_buf(),
        TestRunnerConfig::default(),
    );
    assert!(runner.discover_tests().is_empty());
    let summary = runner.run().unwrap();
    assert_eq!((summary.passed, summary.failed), (0, 0));
}

#[test]
fn a_summary_counts_each_status() {
    let mut summary = TestSummary::default();
    for (status, ms) in [
        (TestStatus::Passed, 3),
        (TestStatus::Failed("x".into()), 4),
        (TestStatus::Skipped, 5),
    ] {
        summary.add(TestResult {
            name: "t".into(),
            describe: "d".into(),
            status,
            duration: Duration::from_millis(ms),
        });
    }
    assert_eq!((summary.passed, summary.failed, summary.skipped), (1, 1, 1));
    assert_eq!(summary.total_duration, Duration::from_millis(12));
}

const HTTP_TESTS: &str = r#"
describe("http", function()
  it("gets with headers", function()
    local r = http.get("/echo/1", {["X-Custom"] = "v", ["bad header"] = "dropped"})
    expect(r.status):to_equal(200)
    expect(r.ok):to_be_true()
    expect(r.body.method):to_equal("GET")
    expect(r.body.path):to_equal("/api/shop/svc/echo/1")
    expect(r.body.auth):to_equal("Bearer tok")
    expect(r.body.custom):to_equal("v")
    expect(r.body.content_type):to_be_nil()
    expect(r.headers["x-echo"]):to_equal("yes")
  end)
  it("posts a JSON body", function()
    local r = http.post("echo", {name = "x", n = 1, f = 2.5, ok = false, list = {1, "two", {3}}, obj = {k = "v"}, [7] = "seven"})
    expect(r.body.method):to_equal("POST")
    expect(r.body.content_type):to_equal("application/json")
    expect(r.body.body.name):to_equal("x")
    expect(r.body.body.f):to_equal(2.5)
    expect(r.body.body.ok):to_be_false()
    expect(r.body.body.list[2]):to_equal("two")
    expect(r.body.body.list[3][1]):to_equal(3)
    expect(r.body.body.obj.k):to_equal("v")
    expect(r.body.body["7"]):to_equal("seven")
  end)
  it("posts an array body", function()
    local r = http.post("echo", {1, 2, 3})
    expect(r.body.body[3]):to_equal(3)
  end)
  it("posts without a body", function()
    local r = http.post("echo")
    expect(r.body.body):to_be_nil()
    r = http.post("echo", "not a table", {["X-Custom"] = "p"})
    expect(r.body.body):to_be_nil()
    expect(r.body.custom):to_equal("p")
  end)
  it("puts, patches and deletes", function()
    local r = http.put("/items/1", {v = 1}, {["X-Custom"] = "u"})
    expect(r.body.method):to_equal("PUT")
    expect(r.body.body.v):to_equal(1)
    expect(r.body.custom):to_equal("u")
    r = http.put("/items/1")
    expect(r.body.body):to_be_nil()
    r = http.patch("/items/1", {v = 2})
    expect(r.body.method):to_equal("PATCH")
    expect(r.body.body.v):to_equal(2)
    r = http.patch("/items/1", nil, {["X-Custom"] = "pa"})
    expect(r.body.custom):to_equal("pa")
    r = http.delete("/items/1", {["X-Custom"] = "d"})
    expect(r.body.method):to_equal("DELETE")
    expect(r.body.path):to_equal("/api/shop/svc/items/1")
    expect(r.body.custom):to_equal("d")
  end)
  it("reads a text body and a failing status", function()
    local r = http.get("/text")
    expect(r.body):to_equal("plain text")
    r = http.get("/status/404")
    expect(r.status):to_equal(404)
    expect(r.ok):to_be_false()
  end)
  it("calls an absolute URL as it is", function()
    local r = http.get("BASE/elsewhere")
    expect(r.body.path):to_equal("/elsewhere")
  end)
  it("needs a path", function()
    expect(function() http.get() end):to_throw()
    expect(function() http.post(1) end):to_throw()
    expect(function() http.put({}) end):to_throw()
    expect(function() http.delete(nil) end):to_throw()
    expect(function() http.patch(true) end):to_throw()
  end)
  it("refuses a header that is no string", function()
    http.get("/echo", {["X-Custom"] = {}})
  end)
  it("refuses a body it cannot encode", function()
    http.post("/echo", {bad = 0/0})
  end)
end)
"#;

#[test]
fn the_http_module_sends_what_tests_ask() {
    let url = echo_server();
    let code = HTTP_TESTS.replace("BASE", &url);
    let dir = scripts_dir(&[("http.lua", &code)]);
    let summary = run(dir.path(), config(&url, "tok"), TestRunnerConfig::default());
    let got = outcomes(&summary);
    for name in [
        "gets with headers",
        "posts a JSON body",
        "posts an array body",
        "posts without a body",
        "puts, patches and deletes",
        "reads a text body and a failing status",
        "calls an absolute URL as it is",
        "needs a path",
    ] {
        assert_eq!(got.get(name), Some(&Ok(())), "{name}");
    }
    let header = got["refuses a header that is no string"]
        .clone()
        .unwrap_err();
    assert!(!header.is_empty());
    let body = got["refuses a body it cannot encode"].clone().unwrap_err();
    assert!(body.contains("Invalid number"), "{body}");
    assert_eq!((summary.passed, summary.failed), (8, 2));
}

/// Without a server every call fails, saying so; without a token no
/// Authorization header is sent.
#[test]
fn http_calls_to_no_server_fail_the_test() {
    let dir = scripts_dir(&[(
        "down.lua",
        "describe('down', function()\n\
         it('get', function() http.get('/x') end)\n\
         it('post', function() http.post('/x', {}) end)\n\
         it('put', function() http.put('/x') end)\n\
         it('delete', function() http.delete('/x') end)\n\
         it('patch', function() http.patch('/x') end)\n\
         end)",
    )]);
    let summary = run(
        dir.path(),
        config(&dead_url(), ""),
        TestRunnerConfig::default(),
    );
    assert_eq!(summary.failed, 5);
    for r in &summary.results {
        match &r.status {
            TestStatus::Failed(m) => assert!(m.contains("HTTP request failed"), "{}: {m}", r.name),
            other => panic!("{}: {other:?}", r.name),
        }
    }

    // Called from Rust, the client says the same.
    let client = TestHttpClient::new(&dead_url(), "shop", "svc", String::new());
    assert!(client.get("/x", None).is_err());
    assert!(client.post("/x", None, None).is_err());
    assert!(client.put("/x", None, None).is_err());
    assert!(client.delete("/x", None).is_err());
    assert!(client.patch("/x", None, None).is_err());

    let url = echo_server();
    let client = TestHttpClient::new(&format!("{url}/"), "shop", "svc", String::new());
    let r = client
        .post("/a", Some(serde_json::json!({"k": 1})), None)
        .unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(r.body["path"], "/api/shop/svc/a");
    assert_eq!(r.body["auth"], serde_json::Value::Null);
    assert_eq!(r.body["body"], serde_json::json!({"k": 1}));
    assert_eq!(r.headers.get("x-echo").map(String::as_str), Some("yes"));
}
