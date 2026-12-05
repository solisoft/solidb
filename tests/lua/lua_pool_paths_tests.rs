//! The pooled engine's other shapes: a fast (no-reset) pool, whose second
//! request on a state takes the already-bound path and must still refresh
//! everything tied to the caller; waiting for a busy state; the read-only
//! shared library tables; and the script route index rebuilt from storage.

use crate::support::{self, admin, exec_on, reader, Env, DB};
use serde_json::json;
use solidb::scripting::engine::{LuaPool, ScriptCache, ScriptIndex};
use solidb::scripting::{ScriptEngine, ScriptUser};
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_pool_rebinds_the_caller_on_every_request() {
    let env = Env::new();
    let db_name = "fastpool_db";
    env.storage.create_database(db_name.to_string()).unwrap();
    let envc = env
        .storage
        .get_database(db_name)
        .unwrap()
        .get_or_create_system_collection("_env")
        .unwrap();
    envc.insert(json!({ "_key": "TOKEN", "value": "t0k" }))
        .unwrap();

    let pool = Arc::new(LuaPool::new_fast(1));
    assert!(pool.skip_reset());
    let engine = ScriptEngine::new(env.storage.clone(), env.stats.clone())
        .with_lua_pool(pool.clone())
        .with_script_cache(Arc::new(ScriptCache::new(8)));

    let code = r#"
        solidb.log("fast " .. request.method)
        return {
            user = solidb.auth.user().username,
            token = solidb.env.TOKEN,
            body = request.body,
            runs = solidb.stats().total_scripts_executed,
        }
    "#;
    let first = exec_on(
        &engine,
        db_name,
        "fast",
        code,
        admin(),
        Some(json!({ "n": 1 })),
    )
    .await
    .unwrap()
    .body;
    assert_eq!(first["user"], "root");
    assert_eq!(first["token"], "t0k");
    assert_eq!(first["body"], json!({ "n": 1 }));

    // Same state, same script: the bound fast path. The caller changed, so
    // auth, env and request must all follow.
    let second = exec_on(
        &engine,
        db_name,
        "fast",
        code,
        reader(None),
        Some(json!({ "n": 2 })),
    )
    .await
    .unwrap()
    .body;
    assert_eq!(second["user"], "alice");
    assert_eq!(
        second.get("token"),
        None,
        "non-admin read a secret: {second}"
    );
    assert_eq!(second["body"], json!({ "n": 2 }));

    let third = exec_on(&engine, db_name, "fast", code, admin(), None)
        .await
        .unwrap()
        .body;
    assert_eq!(third["token"], "t0k");
    assert_eq!(third.get("body"), None);

    let stats = pool.stats();
    assert_eq!(stats.size, 1);
    assert_eq!(stats.in_use, 0);
    assert_eq!(stats.total_uses, 3);
}

#[test]
fn acquire_waits_for_a_busy_state_and_resets_it_lazily() {
    let pool = Arc::new(LuaPool::new(1));
    let guard = pool.acquire();
    guard.with_lua(|lua| {
        lua.globals().set("leftover", 1).unwrap();
    });
    assert!(pool.try_acquire().is_none());
    assert_eq!(pool.stats().in_use, 1);

    let waiter = {
        let pool = pool.clone();
        std::thread::spawn(move || {
            let g = pool.acquire();
            // The previous user's global is gone after the lazy reset.
            g.with_lua_mut(|lua| lua.load("return leftover == nil").eval::<bool>().unwrap())
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(50));
    drop(guard);
    assert!(waiter.join().unwrap());
    assert_eq!(pool.stats().in_use, 0);

    for p in [
        LuaPool::with_default_size_fast(),
        LuaPool::with_default_size(),
    ] {
        assert!(p.stats().size >= 4);
    }
    assert!(LuaPool::with_default_size_fast().skip_reset());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_library_tables_are_read_only_in_pooled_scripts() {
    let env = Env::new();
    for (code, field) in [
        ("string.evil = function() end return 1", "field 'evil'"),
        ("crypto[1] = 'x' return 1", "field 'integer'"),
        ("json.encode = nil return 1", "field 'encode'"),
    ] {
        let err = env
            .pooled_exec("ro", code, ScriptUser::anonymous())
            .await
            .unwrap_err();
        let err = format!("{err:?}");
        assert!(
            err.contains("read-only shared table") && err.contains(field),
            "{code}: {err}"
        );
    }
    // The state is still usable afterwards, with the library intact.
    let ok = env
        .pooled_exec(
            "ro2",
            "return string.upper('ok') .. json.encode({ 1 })",
            ScriptUser::anonymous(),
        )
        .await
        .unwrap();
    assert_eq!(ok.body, json!("OK[1]"));
}

#[tokio::test]
async fn script_index_rebuilds_from_storage() {
    let env = Env::new();
    let db = env.storage.get_database(DB).unwrap();
    db.create_collection("_scripts".to_string(), None).unwrap();
    let scripts = db.get_collection("_scripts").unwrap();
    let mut exact = support::script("hello", "return 1");
    exact.path = "hello".to_string();
    exact.methods = vec!["GET".to_string()];
    let mut pattern = support::script("user", "return 2");
    pattern.path = "users/:id".to_string();
    pattern.methods = vec!["GET".to_string(), "PUT".to_string()];
    for s in [&exact, &pattern] {
        scripts.insert(serde_json::to_value(s).unwrap()).unwrap();
    }
    // Something that is not a script is skipped.
    scripts
        .insert(json!({ "_key": "junk", "not": "a script" }))
        .unwrap();

    let index = ScriptIndex::default();
    index.rebuild(&env.storage);
    assert_eq!(
        index.find(DB, "default", "hello", "GET").map(|s| s.key),
        Some("hello".to_string())
    );
    assert_eq!(
        index.find(DB, "default", "users/7", "PUT").map(|s| s.key),
        Some("user".to_string())
    );
    assert!(index.find(DB, "default", "users/7", "DELETE").is_none());

    index.remove("user", DB, "default");
    assert!(index.find(DB, "default", "users/7", "GET").is_none());

    index.clear();
    assert!(index.find(DB, "default", "hello", "GET").is_none());
    index.rebuild_database(&env.storage, DB);
    assert!(index.find(DB, "default", "hello", "GET").is_some());
    assert!(index.find(DB, "default", "users/7", "GET").is_some());
    // Rebuilding a database with no scripts drops only that database's routes.
    env.storage.create_database("empty_db".to_string()).unwrap();
    index.rebuild_database(&env.storage, "empty_db");
    assert!(index.find(DB, "default", "hello", "GET").is_some());
}
