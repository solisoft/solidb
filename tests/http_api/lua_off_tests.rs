//! Without the `lua` feature (the default build), the stand-in engine of
//! `scripting/engine_off.rs` answers every entry point the server calls with
//! the one "Lua is not built into this binary" error (card #1186). The build proves the
//! symbols exist; this proves what they do.

#![cfg(not(feature = "lua"))]

use solidb::scripting::engine::ScriptCache;
use solidb::scripting::{lua_disabled_error, ScriptEngine, ScriptStats};
use solidb::scripting::{Script, ScriptContext, ScriptUser};
use solidb::storage::StorageEngine;
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;

#[tokio::test]
async fn every_entry_point_answers_lua_is_disabled() {
    let tmp = TempDir::new().unwrap();
    let storage = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).unwrap());
    let engine = ScriptEngine::new(storage, Arc::new(ScriptStats::default()))
        .with_script_cache(Arc::new(ScriptCache::with_default_size()));
    let script = Script {
        key: "s".into(),
        name: "s".into(),
        methods: vec!["GET".into()],
        path: "s".into(),
        database: "app".into(),
        service: "default".into(),
        collection: None,
        code: "return 1".into(),
        description: None,
        created_at: "2026-01-01".into(),
        updated_at: "2026-01-01".into(),
    };
    let ctx = ScriptContext {
        method: "GET".into(),
        path: "/s".into(),
        query_params: HashMap::new(),
        params: HashMap::new(),
        headers: HashMap::new(),
        body: None,
        is_websocket: false,
        user: ScriptUser::anonymous(),
    };
    let want = lua_disabled_error().to_string();
    assert!(want.contains("Lua"), "{want}");
    let e = engine.execute(&script, "app", &ctx).await.unwrap_err();
    assert_eq!(e.to_string(), want);
    let mut out = Vec::new();
    let e = engine
        .execute_repl(
            "return 1",
            "app",
            ScriptUser::anonymous(),
            &HashMap::new(),
            &[],
            &mut out,
            100,
        )
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), want);
    assert!(!solidb::scripting::lua_runtime_enabled());
    // The error is a 501.
    use axum::response::IntoResponse;
    assert_eq!(lua_disabled_error().into_response().status().as_u16(), 501);
}
