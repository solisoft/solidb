//! Shared fixtures for the Lua coverage tests: a storage engine with one
//! database, the script engine in its two shapes (one-shot `Lua::new()` per
//! request, and pooled with a bytecode cache), and helpers that run a snippet
//! as a script and hand back its JSON result.

use serde_json::Value;
use solidb::error::DbError;
use solidb::scripting::engine::{LuaPool, ScriptCache};
use solidb::scripting::{
    Script, ScriptContext, ScriptEngine, ScriptResult, ScriptStats, ScriptUser,
};
use solidb::storage::StorageEngine;
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;

pub const DB: &str = "testdb";

pub struct Env {
    pub storage: Arc<StorageEngine>,
    pub stats: Arc<ScriptStats>,
    /// One-shot engine: a fresh Lua state per request.
    pub plain: ScriptEngine,
    /// Pooled engine: one state reused across requests, bytecode cached.
    pub pooled: ScriptEngine,
    _tmp: TempDir,
}

impl Env {
    pub fn new() -> Self {
        let tmp = TempDir::new().expect("temp dir");
        let storage = Arc::new(StorageEngine::new(tmp.path().to_str().unwrap()).expect("storage"));
        storage.create_database(DB.to_string()).unwrap();
        let stats = Arc::new(ScriptStats::default());
        let plain = ScriptEngine::new(storage.clone(), stats.clone());
        let pooled = ScriptEngine::new(storage.clone(), stats.clone())
            .with_lua_pool(Arc::new(LuaPool::new(1)))
            .with_script_cache(Arc::new(ScriptCache::new(64)));
        Env {
            storage,
            stats,
            plain,
            pooled,
            _tmp: tmp,
        }
    }

    /// Run `code` on the one-shot engine as `user`.
    pub async fn exec_as(&self, code: &str, user: ScriptUser) -> Result<ScriptResult, DbError> {
        self.exec_body(code, user, None).await
    }

    /// Run `code` on the one-shot engine as `user`, with a request body.
    pub async fn exec_body(
        &self,
        code: &str,
        user: ScriptUser,
        body: Option<Value>,
    ) -> Result<ScriptResult, DbError> {
        self.plain
            .execute(&script("adhoc", code), DB, &context(user, body))
            .await
    }

    /// Run `code` anonymously with `body` as `request.body`; its result body.
    pub async fn run_with(&self, code: &str, body: Value) -> Value {
        match self
            .exec_body(code, ScriptUser::anonymous(), Some(body))
            .await
        {
            Ok(r) => r.body,
            Err(e) => panic!("script failed: {e:?}\n--- code ---\n{code}"),
        }
    }

    /// Run `code` on the one-shot engine anonymously and return its body.
    pub async fn run(&self, code: &str) -> Value {
        match self.exec_as(code, ScriptUser::anonymous()).await {
            Ok(r) => r.body,
            Err(e) => panic!("script failed: {e:?}\n--- code ---\n{code}"),
        }
    }

    /// Run `code` anonymously and return the error text it fails with.
    pub async fn run_err(&self, code: &str) -> String {
        match self.exec_as(code, ScriptUser::anonymous()).await {
            Ok(r) => panic!("expected an error, got {:?}\n--- code ---\n{code}", r.body),
            Err(e) => format!("{e:?}"),
        }
    }

    /// Run `code` on the pooled engine under script key `key`.
    pub async fn pooled_exec(
        &self,
        key: &str,
        code: &str,
        user: ScriptUser,
    ) -> Result<ScriptResult, DbError> {
        self.pooled
            .execute(&script(key, code), DB, &context(user, None))
            .await
    }

    /// Run `code` on both engines (the pooled one twice, so the second run
    /// takes the already-bound fast path) and check all three agree.
    pub async fn run_both(&self, key: &str, code: &str) -> Value {
        let plain = self.run(code).await;
        for round in 0..2 {
            let pooled = match self.pooled_exec(key, code, ScriptUser::anonymous()).await {
                Ok(r) => r.body,
                Err(e) => panic!("pooled run {round} failed: {e:?}\n--- code ---\n{code}"),
            };
            assert_eq!(plain, pooled, "pooled run {round} differs for:\n{code}");
        }
        plain
    }
}

/// Run `code` as script `key` in database `db` on `engine`, as `user`.
pub async fn exec_on(
    engine: &ScriptEngine,
    db: &str,
    key: &str,
    code: &str,
    user: ScriptUser,
    body: Option<Value>,
) -> Result<ScriptResult, DbError> {
    let mut s = script(key, code);
    s.database = db.to_string();
    engine.execute(&s, db, &context(user, body)).await
}

pub fn script(key: &str, code: &str) -> Script {
    Script {
        key: key.to_string(),
        name: format!("{key} script"),
        methods: vec!["POST".to_string()],
        path: format!("/{key}"),
        database: DB.to_string(),
        service: "default".to_string(),
        collection: None,
        code: code.to_string(),
        description: None,
        created_at: "2026-01-01".to_string(),
        updated_at: "2026-01-01".to_string(),
    }
}

pub fn context(user: ScriptUser, body: Option<Value>) -> ScriptContext {
    let mut headers = HashMap::new();
    headers.insert("x-test".to_string(), "yes".to_string());
    let mut query_params = HashMap::new();
    query_params.insert("page".to_string(), "2".to_string());
    let mut params = HashMap::new();
    params.insert("id".to_string(), "42".to_string());
    ScriptContext {
        method: "POST".to_string(),
        path: "/adhoc".to_string(),
        query_params,
        params,
        headers,
        body,
        is_websocket: false,
        user,
    }
}

pub fn admin() -> ScriptUser {
    ScriptUser {
        username: "root".to_string(),
        roles: vec!["admin".to_string()],
        authenticated: true,
        scoped_databases: None,
        exp: None,
        admin_of_database: false,
    }
}

pub fn reader(scoped: Option<Vec<String>>) -> ScriptUser {
    ScriptUser {
        username: "alice".to_string(),
        roles: vec!["reader".to_string()],
        authenticated: true,
        scoped_databases: scoped,
        exp: Some(4_102_444_800),
        admin_of_database: false,
    }
}
