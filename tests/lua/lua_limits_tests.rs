//! A script that allocates without end fails on the state's memory cap
//! (64 MB by default) instead of taking the server's memory, says why, and
//! leaves the pooled state usable by the next script (card #1186).

// Runs Lua: built only with the `lua` feature.
use serde_json::json;
use solidb::scripting::engine::LuaPool;
use solidb::scripting::{Script, ScriptContext, ScriptEngine, ScriptStats, ScriptUser};
use solidb::storage::StorageEngine;
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;

fn script(code: &str) -> Script {
    Script {
        key: "s".to_string(),
        name: "s".to_string(),
        methods: vec!["GET".to_string()],
        path: "s".to_string(),
        database: "app".to_string(),
        service: "default".to_string(),
        collection: None,
        code: code.to_string(),
        description: None,
        created_at: "2026-01-01".to_string(),
        updated_at: "2026-01-01".to_string(),
    }
}

fn ctx() -> ScriptContext {
    ScriptContext {
        method: "GET".to_string(),
        path: "/s".to_string(),
        query_params: HashMap::new(),
        params: HashMap::new(),
        headers: HashMap::new(),
        body: None,
        is_websocket: false,
        user: ScriptUser::anonymous(),
    }
}

#[tokio::test]
async fn an_allocation_loop_fails_on_the_cap_and_the_state_goes_on() {
    let tmp = TempDir::new().unwrap();
    let storage = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
    storage.create_database("app".to_string()).unwrap();
    // One state: the next script runs where the bomb went off.
    let engine = ScriptEngine::new(storage, Arc::new(ScriptStats::default()))
        .with_lua_pool(Arc::new(LuaPool::new(1)));

    let started = std::time::Instant::now();
    let bomb = script(
        r#"
        local t = {}
        for i = 1, 100000000 do t[i] = string.rep("x", 1024) .. i end
        return #t
        "#,
    );
    let err = engine
        .execute(&bomb, "app", &ctx())
        .await
        .expect_err("an allocation loop answered");
    assert!(
        err.to_string().to_lowercase().contains("memory"),
        "the error does not say memory: {err}"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(20));

    let next = script("local t = {} for i = 1, 1000 do t[i] = i end return #t");
    let r = engine.execute(&next, "app", &ctx()).await.unwrap();
    assert_eq!(r.body, json!(1000));
}
