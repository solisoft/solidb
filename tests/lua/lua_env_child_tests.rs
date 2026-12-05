//! Behaviour behind process-wide settings read once per process
//! (`SOLIDB_NO_LUA`, `SOLIDB_LUA_TIMEOUT_SECS`) or read from the environment
//! on every call (`SOLIDB_LUA_POOL_SIZE`, `SOLIDB_LUA_FAST_MODE`,
//! `SOLIDB_ALLOWED_REDIRECT_ORIGINS`). Each case runs in a child process:
//! the parent test re-runs this test binary on one `#[ignore]`d child test
//! with the variables set, so the rest of the suite never sees them.

use crate::lua_websocket_tests::{connect, next_text, outcome, serve};
use crate::support::{admin, exec_on, Env, DB};
use serde_json::json;
use solidb::scripting::engine::{LuaPool, ScriptCache};
use solidb::scripting::{ScriptEngine, ScriptUser};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const VARS: &[&str] = &[
    "SOLIDB_NO_LUA",
    "SOLIDB_LUA_TIMEOUT_SECS",
    "SOLIDB_LUA_POOL_SIZE",
    "SOLIDB_LUA_FAST_MODE",
    "SOLIDB_LUA_FAST_MODE_UNSAFE",
    "SOLIDB_ALLOWED_REDIRECT_ORIGINS",
];

fn run_child(test: &str, vars: &[(&str, &str)]) {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = std::process::Command::new(exe);
    cmd.args([
        "--exact",
        &format!("lua_env_child_tests::{test}"),
        "--ignored",
        "--test-threads=1",
    ]);
    for v in VARS {
        cmd.env_remove(v);
    }
    for (k, v) in vars {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child {test} failed:\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("1 passed"),
        "child {test} did not run:\n{stdout}"
    );
}

fn is_set(var: &str, value: &str) -> bool {
    std::env::var(var).as_deref() == Ok(value)
}

#[test]
fn lua_disabled_in_a_child_process() {
    run_child("child_lua_disabled", &[("SOLIDB_NO_LUA", "1")]);
}

#[test]
fn one_second_timeout_in_a_child_process() {
    run_child(
        "child_one_second_timeout",
        &[("SOLIDB_LUA_TIMEOUT_SECS", "1")],
    );
}

#[test]
fn no_timeout_and_per_call_settings_in_a_child_process() {
    run_child(
        "child_no_timeout",
        &[
            ("SOLIDB_LUA_TIMEOUT_SECS", "0"),
            ("SOLIDB_LUA_POOL_SIZE", "5"),
            ("SOLIDB_LUA_FAST_MODE", "1"),
            (
                "SOLIDB_ALLOWED_REDIRECT_ORIGINS",
                "https://good.test, trusted.test:8443",
            ),
        ],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run by lua_disabled_in_a_child_process"]
async fn child_lua_disabled() {
    if !is_set("SOLIDB_NO_LUA", "1") {
        return;
    }
    assert!(!solidb::scripting::lua_runtime_enabled());
    let env = Env::new();
    let refused = |e: String| assert!(e.contains("Lua is disabled"), "{e}");

    refused(format!(
        "{:?}",
        env.exec_as("return 1", admin()).await.unwrap_err()
    ));
    refused(format!(
        "{:?}",
        env.pooled_exec("off", "return 1", admin())
            .await
            .unwrap_err()
    ));
    let mut out = Vec::new();
    let err = env
        .plain
        .execute_repl(
            "return 1",
            DB,
            admin(),
            &HashMap::new(),
            &[],
            &mut out,
            1000,
        )
        .await
        .unwrap_err();
    refused(format!("{err:?}"));

    let (url, mut done) = serve(env.plain.clone(), "solidb.ws.send('never')").await;
    let _client = connect(&url).await;
    refused(outcome(&mut done).await.unwrap_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run by one_second_timeout_in_a_child_process"]
async fn child_one_second_timeout() {
    if !is_set("SOLIDB_LUA_TIMEOUT_SECS", "1") {
        return;
    }
    let env = Env::new();

    // Parked in an async binding: the instruction hook cannot fire, the
    // await itself is bounded.
    let started = Instant::now();
    let err = env.run_err("time.sleep(5000) return 1").await;
    assert!(
        err.contains("script exceeded execution time limit (1000ms)"),
        "{err}"
    );
    assert!(started.elapsed() < Duration::from_secs(4));

    // Every pooled state busy for longer than the timeout: refused.
    let pool = Arc::new(LuaPool::new(1));
    let engine = ScriptEngine::new(env.storage.clone(), env.stats.clone())
        .with_lua_pool(pool.clone())
        .with_script_cache(Arc::new(ScriptCache::new(4)));
    let held = pool.acquire();
    let err = exec_on(
        &engine,
        DB,
        "busy",
        "return 1",
        ScriptUser::anonymous(),
        None,
    )
    .await
    .unwrap_err();
    assert!(format!("{err:?}").contains("Script engine busy"), "{err:?}");
    drop(held);
    let ok = exec_on(
        &engine,
        DB,
        "busy",
        "return 1",
        ScriptUser::anonymous(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ok.body, json!(1));

    // The REPL's budget is capped by the script timeout.
    for timeout_ms in [0, 60_000] {
        let mut out = Vec::new();
        let err = env
            .plain
            .execute_repl(
                "while true do end",
                DB,
                admin(),
                &HashMap::new(),
                &[],
                &mut out,
                timeout_ms,
            )
            .await
            .unwrap_err();
        assert!(
            format!("{err:?}").contains("(1000ms)"),
            "{timeout_ms}: {err:?}"
        );
    }

    // A WebSocket script that never yields is stopped by the busy-loop hook.
    let (url, mut done) = serve(
        env.plain.clone(),
        "solidb.ws.send('spinning') while true do end",
    )
    .await;
    let mut c = connect(&url).await;
    assert_eq!(next_text(&mut c).await, "spinning");
    let frame = next_text(&mut c).await;
    assert!(frame.contains("without yielding"), "{frame}");
    let err = outcome(&mut done).await.unwrap_err();
    assert!(err.contains("without yielding"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run by no_timeout_and_per_call_settings_in_a_child_process"]
async fn child_no_timeout() {
    if !is_set("SOLIDB_LUA_TIMEOUT_SECS", "0") {
        return;
    }
    let env = Env::new();
    // No deadline anywhere, scripts still run.
    assert_eq!(env.run("return 1 + 1").await, json!(2));
    assert_eq!(
        env.pooled_exec("nt", "return 3", ScriptUser::anonymous())
            .await
            .unwrap()
            .body,
        json!(3)
    );
    let mut out = Vec::new();
    let (v, _) = env
        .plain
        .execute_repl("return 4", DB, admin(), &HashMap::new(), &[], &mut out, 0)
        .await
        .unwrap();
    assert_eq!(v, json!(4));
    // Only the caller's own budget applies.
    let err = env
        .plain
        .execute_repl(
            "while true do end",
            DB,
            admin(),
            &HashMap::new(),
            &[],
            &mut out,
            200,
        )
        .await
        .unwrap_err();
    assert!(format!("{err:?}").contains("(200ms)"), "{err:?}");
    // The busy-loop hook is off too: a long loop on a WebSocket completes.
    let (url, mut done) = serve(
        env.plain.clone(),
        "local s = 0 for i = 1, 300000 do s = s + 1 end solidb.ws.send('done ' .. s)",
    )
    .await;
    let mut c = connect(&url).await;
    assert_eq!(next_text(&mut c).await, "done 300000");
    assert_eq!(outcome(&mut done).await, Ok(()));

    // Pool sizing and fast mode come from the environment; fast mode needs
    // the explicit UNSAFE acknowledgement.
    let pool = LuaPool::with_default_size();
    assert_eq!(pool.stats().size, 5);
    assert!(!pool.skip_reset(), "fast mode without the UNSAFE flag");
    std::env::set_var("SOLIDB_LUA_FAST_MODE_UNSAFE", "1");
    assert!(LuaPool::with_default_size().skip_reset());
    std::env::set_var("SOLIDB_LUA_FAST_MODE", "true");
    std::env::set_var("SOLIDB_LUA_FAST_MODE_UNSAFE", "TRUE");
    assert!(LuaPool::with_default_size().skip_reset());

    // Redirect allowlist: absolute URLs must match it, relative ones pass.
    for (url, want) in [
        ("https://good.test/next", "REDIRECT:https://good.test/next"),
        (
            "https://trusted.test:8443/x",
            "REDIRECT:https://trusted.test:8443/x",
        ),
        ("/relative", "REDIRECT:/relative"),
        ("https://evil.test/", "redirect to untrusted domain"),
        ("http://good.test/", "redirect to untrusted domain"),
    ] {
        let err = env.run_err(&format!("solidb.redirect('{url}')")).await;
        assert!(err.contains(want), "{url}: {err}");
    }
}
