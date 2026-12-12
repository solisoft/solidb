//! What a script reaches through `db`, `solidb.*` and `request`: collection
//! handles (filters, upsert by key or filter, bulk insert), `db:query` and
//! `db:query_json` with their result cache, `db:transaction`, `solidb.log`
//! into `_logs`, `solidb.stats`, `solidb.env` (admins only), `solidb.streams`,
//! `solidb.auth`, and the response overrides — on the one-shot engine and on
//! the pooled engine, whose per-request setup is a separate code path.

use crate::support::{admin, exec_on, reader, Env, DB};
use serde_json::{json, Value};
use solidb::scripting::engine::{LuaPool, ScriptCache};
use solidb::scripting::{ScriptEngine, ScriptUser};
use solidb::stream::StreamManager;
use std::sync::Arc;

fn seed(env: &Env, coll: &str, docs: &[Value]) {
    let db = env.storage.get_database(DB).unwrap();
    db.create_collection(coll.to_string(), None).unwrap();
    let c = db.get_collection(coll).unwrap();
    for d in docs {
        c.insert(d.clone()).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_handle_methods() {
    let env = Env::new();
    seed(
        &env,
        "people",
        &[
            json!({ "_key": "ann", "name": "Ann", "age": 30, "team": "red" }),
            json!({ "_key": "bob", "name": "Bob", "age": 25, "team": "blue" }),
        ],
    );
    let out = env
        .run(
            r#"
            local people = db:collection("people")
            local missing = people:get("nobody")
            local ann = people:get("ann")
            local inserted = people:insert({ _key = "cid", name = "Cid", age = 41, team = "red" })
            local updated = people:update("cid", { age = 42 })
            local reds = people:find({ team = "red" })
            local none = people:find({ team = "green" })
            local not_object = people:find("team")
            local one = people:find_one({ name = "Bob" })
            local no_one = people:find_one({ name = "Zed" })
            local count_all = people:count()
            local count_red = people:count({ team = "red" })
            local count_nil = people:count(nil)
            local bulk = people:bulk_insert({ { _key = "d1", team = "x" }, { _key = "d2", team = "x" } })
            local bulk_ok, bulk_err = pcall(people.bulk_insert, people, { a = 1 })
            -- upsert: by an existing key, by a new key, by a filter that
            -- matches, by one that does not, and with neither
            local up_existing = people:upsert("ann", { age = 31 })
            local up_new = people:upsert("eve", { name = "Eve" })
            local up_filter = people:upsert({ name = "Bob" }, { age = 26 })
            local up_nomatch = people:upsert({ name = "Nobody" }, { _key = "nob", name = "Nobody" })
            local up_other = people:upsert(7, { _key = "num", name = "Num" })
            local deleted = people:delete("d1")
            return {
                missing = missing == nil, ann = ann.name, handle = people._name,
                inserted = inserted._key, updated_age = updated.age, updated_name = updated.name,
                reds = #reds, none = #none, not_object = #not_object,
                one = one._key, no_one = no_one == nil,
                count_all = count_all, count_red = count_red, count_nil = count_nil,
                bulk = #bulk, bulk_first = bulk[1]._key, bulk_ok = bulk_ok,
                bulk_err = tostring(bulk_err),
                up_existing = up_existing.age, up_new = up_new._key, up_filter_key = up_filter._key,
                up_filter_age = up_filter.age, up_nomatch = up_nomatch._key, up_other = up_other._key,
                deleted = deleted, after = people:count(),
            }
            "#,
        )
        .await;
    assert_eq!(
        out,
        json!({
            "missing": true, "ann": "Ann", "handle": "people",
            "inserted": "cid", "updated_age": 42, "updated_name": "Cid",
            "reds": 2, "none": 0, "not_object": 0,
            "one": "bob", "no_one": true,
            "count_all": 3, "count_red": 2, "count_nil": 3,
            "bulk": 2, "bulk_first": "d1", "bulk_ok": false,
            "bulk_err": out["bulk_err"].clone(),
            "up_existing": 31, "up_new": "eve", "up_filter_key": "bob", "up_filter_age": 26,
            "up_nomatch": "nob", "up_other": "num",
            "deleted": true, "after": 7,
        })
    );
    assert!(
        out["bulk_err"]
            .as_str()
            .unwrap()
            .contains("bulk_insert expects an array of documents"),
        "{out}"
    );
    // The writes reached storage.
    let c = env
        .storage
        .get_database(DB)
        .unwrap()
        .get_collection("people")
        .unwrap();
    assert_eq!(c.get("ann").unwrap().to_value()["age"], 31);
    assert_eq!(c.get("bob").unwrap().to_value()["age"], 26);
    assert!(c.get("d1").is_err());

    // Missing collection: the error surfaces.
    let err = env.run_err("return db:collection('nope'):get('x')").await;
    assert!(err.contains("nope"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn query_and_query_json_with_their_cache() {
    let env = Env::new();
    seed(
        &env,
        "nums",
        &[
            json!({ "_key": "a", "n": 1 }),
            json!({ "_key": "b", "n": 2 }),
        ],
    );
    let code = r#"
        local q = "FOR d IN nums FILTER d.n >= @min SORT d.n RETURN d.n"
        local first = db:query(q, { min = 1 })
        local cached = db:query(q, { min = 1 })
        local array_binds = db:query("RETURN 7", { 1, 2 })
        local no_binds = db:query("RETURN 8")
        return { first = first, cached = cached, array_binds = array_binds, no_binds = no_binds }
    "#;
    let out = env.run_both("query", code).await;
    assert_eq!(
        out,
        json!({ "first": [1, 2], "cached": [1, 2], "array_binds": [7], "no_binds": [8] })
    );

    // query_json hands back pre-serialised JSON: returned as is it is the
    // raw body, nested it is decoded back into the value.
    let res = env
        .exec_as(
            "return db:query_json('FOR d IN nums SORT d.n RETURN d.n', {})",
            ScriptUser::anonymous(),
        )
        .await
        .unwrap();
    assert_eq!(res.status, 200);
    assert_eq!(res.body, Value::Null);
    let raw: Value = serde_json::from_slice(res.raw_body.as_deref().unwrap()).unwrap();
    assert_eq!(raw, json!([1, 2]));

    let out = env
        .run(
            r#"
            local a = db:query_json("FOR d IN nums FILTER d.n == @n RETURN d._key", { n = 2 })
            local b = db:query_json("FOR d IN nums FILTER d.n == @n RETURN d._key", { n = 2 })
            local c = db:query_json("RETURN 1", "ignored")
            return { a = a, b = b, c = c }
            "#,
        )
        .await;
    assert_eq!(out, json!({ "a": ["b"], "b": ["b"], "c": [1] }));

    // A status override applies to a raw query_json body too.
    let res = env
        .exec_as(
            "solidb.status(203) solidb.header('x-raw', 'yes') return db:query_json('RETURN 3')",
            ScriptUser::anonymous(),
        )
        .await
        .unwrap();
    assert_eq!(res.status, 203);
    assert_eq!(res.headers.get("x-raw").map(String::as_str), Some("yes"));
    assert_eq!(res.raw_body.as_deref(), Some(&b"[3]"[..]));

    // More distinct queries than the caches hold: they are cleared, and
    // queries keep answering.
    let out = env
        .run("local last for i = 1, 4200 do last = db:query('RETURN ' .. i .. ' + 0')[1] end return last")
        .await;
    assert_eq!(out, json!(4200));

    let err = env.run_err("return db:query('FOR FOR')").await;
    assert!(!err.is_empty());
    let err = env.run_err("return db:query_json('FOR FOR')").await;
    assert!(!err.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transactions_commit_and_roll_back() {
    let env = Env::new();
    seed(
        &env,
        "acct",
        &[
            json!({ "_key": "a", "bal": 10 }),
            json!({ "_key": "gone", "bal": 0 }),
        ],
    );
    let out = env
        .run(
            r#"
            return db:transaction(function(tx)
                local acct = tx:collection("acct")
                local seen = acct:get("a")
                local none = acct:get("nobody")
                acct:insert({ _key = "b", bal = 5 })
                local upd = acct:update("a", { bal = 7 })
                acct:delete("gone")
                assert(acct:get("b").bal == 5)
                assert(acct:get("a").bal == 7)
                assert(acct:get("gone") == nil)
                return { seen = seen.bal, none = none == nil, upd = upd ~= nil, tx_db = tx._db }
            end)
            "#,
        )
        .await;
    assert_eq!(out["seen"], 10);
    assert_eq!(out["none"], true);
    assert_eq!(out["tx_db"], DB);
    let c = env
        .storage
        .get_database(DB)
        .unwrap()
        .get_collection("acct")
        .unwrap();
    assert_eq!(c.get("a").unwrap().to_value()["bal"], 7);
    assert_eq!(c.get("b").unwrap().to_value()["bal"], 5);
    assert!(c.get("gone").is_err());

    // An error inside the callback rolls everything back.
    let err = env
        .run_err(
            r#"
            return db:transaction(function(tx)
                tx:collection("acct"):insert({ _key = "never", bal = 1 })
                error("abort the transfer")
            end)
            "#,
        )
        .await;
    assert!(err.contains("abort the transfer"), "{err}");
    assert!(c.get("never").is_err());

    // Writes to a missing collection fail inside the transaction.
    for op in [
        "tx:collection('nope'):insert({ a = 1 })",
        "tx:collection('nope'):update('k', { a = 1 })",
        "tx:collection('nope'):delete('k')",
        "tx:collection('nope'):get('k')",
    ] {
        let err = env
            .run_err(&format!(
                "return db:transaction(function(tx) return {op} end)"
            ))
            .await;
        assert!(err.contains("nope"), "{op}: {err}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn log_stats_and_request_on_both_engines() {
    let env = Env::new();
    let code = r#"
        solidb.log("plain message")
        solidb.log({ structured = true })
        local s = solidb.stats()
        return {
            method = request.method, path = request.path, page = request.query.page,
            page2 = request.query_params.page, id = request.params.id,
            header = request.headers["x-test"], ws = request.is_websocket,
            ctx = context.method,
            stats_ok = s.total_scripts_executed >= 1 and s.active_scripts >= 1,
            ws_conns = s.total_ws_connections,
        }
    "#;
    let out = env.run_both("logger", code).await;
    assert_eq!(
        out,
        json!({
            "method": "POST", "path": "/adhoc", "page": "2", "page2": "2", "id": "42",
            "header": "yes", "ws": false, "ctx": "POST", "stats_ok": true, "ws_conns": 0
        })
    );
    // 3 runs x 2 messages, each attributed to its script.
    let logs = env
        .storage
        .get_database(DB)
        .unwrap()
        .get_collection("_logs")
        .unwrap();
    let entries: Vec<Value> = logs.scan(None).into_iter().map(|d| d.to_value()).collect();
    assert_eq!(entries.len(), 6, "{entries:?}");
    assert!(entries.iter().all(|e| e["level"] == "INFO"));
    let pooled: Vec<&Value> = entries
        .iter()
        .filter(|e| e["script_id"] == "logger")
        .collect();
    assert_eq!(pooled.len(), 4);
    assert!(pooled.iter().all(|e| e["script_name"] == "logger script"));
    assert!(entries
        .iter()
        .any(|e| e["message"] == "{\"structured\":true}"));

    // The request body reaches both engines.
    let body = json!({ "items": [1, 2], "name": "n" });
    let plain = env
        .exec_body(
            "return request.body",
            ScriptUser::anonymous(),
            Some(body.clone()),
        )
        .await
        .unwrap();
    assert_eq!(plain.body, body);
    let pooled = exec_on(
        &env.pooled,
        DB,
        "body",
        "return request.body",
        ScriptUser::anonymous(),
        Some(body.clone()),
    )
    .await
    .unwrap();
    assert_eq!(pooled.body, body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn env_secrets_are_for_admins_only() {
    let env = Env::new();
    // A database of its own: the pooled engine caches `_env` per database name.
    let db_name = "envsecrets_db";
    env.storage.create_database(db_name.to_string()).unwrap();
    let db = env.storage.get_database(db_name).unwrap();
    let coll = db.get_or_create_system_collection("_env").unwrap();
    coll.insert(json!({ "_key": "API_KEY", "value": "s3cr3t" }))
        .unwrap();
    coll.insert(json!({ "_key": "NOT_A_STRING", "value": 5 }))
        .unwrap();

    let code = "return { key = solidb.env.API_KEY, other = solidb.env.NOT_A_STRING, n = solidb.auth.user().username }";
    for engine in [&env.plain, &env.pooled] {
        // admin, then admin again (pooled: cached env on the fast path),
        // then anonymous (pooled: the same bound state must drop the secrets)
        let a = exec_on(engine, db_name, "envscript", code, admin(), None)
            .await
            .unwrap();
        assert_eq!(a.body["key"], "s3cr3t");
        assert_eq!(a.body.get("other"), None);
        let a2 = exec_on(engine, db_name, "envscript", code, admin(), None)
            .await
            .unwrap();
        assert_eq!(a2.body["key"], "s3cr3t");
        let anon = exec_on(
            engine,
            db_name,
            "envscript",
            code,
            ScriptUser::anonymous(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            anon.body.get("key"),
            None,
            "anonymous read a secret: {:?}",
            anon.body
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_table_for_each_kind_of_user() {
    let env = Env::new();
    let code = r#"
        local u = solidb.auth.user()
        local rr_ok, rr_err = pcall(solidb.auth.require_role, "editor")
        local ra_ok, ra_err = pcall(solidb.auth.require_auth)
        return {
            user = u,
            has_reader = solidb.auth.has_role("reader"),
            has_editor = solidb.auth.has_role("editor"),
            require_reader = pcall(solidb.auth.require_role, "reader"),
            require_editor = rr_ok, require_editor_err = tostring(rr_err),
            require_auth = ra_ok, require_auth_err = tostring(ra_err),
            authenticated = solidb.auth.is_authenticated(),
            access_testdb = solidb.auth.has_database_access("testdb"),
            access_other = solidb.auth.has_database_access("other"),
        }
    "#;
    for engine in [&env.plain, &env.pooled] {
        let scoped = exec_on(
            engine,
            DB,
            "auth",
            code,
            reader(Some(vec![DB.to_string()])),
            None,
        )
        .await
        .unwrap()
        .body;
        assert_eq!(scoped["user"]["username"], "alice");
        assert_eq!(scoped["user"]["scoped_databases"], json!([DB]));
        assert_eq!(scoped["has_reader"], true);
        assert_eq!(scoped["has_editor"], false);
        assert_eq!(scoped["require_reader"], true);
        assert_eq!(scoped["require_editor"], false);
        assert!(scoped["require_editor_err"]
            .as_str()
            .unwrap()
            .contains("FORBIDDEN:403"));
        assert_eq!(scoped["require_auth"], true);
        assert_eq!(scoped["authenticated"], true);
        assert_eq!(scoped["access_testdb"], true);
        assert_eq!(scoped["access_other"], false);

        let unscoped = exec_on(engine, DB, "auth", code, reader(None), None)
            .await
            .unwrap()
            .body;
        assert_eq!(unscoped["access_other"], true);

        let root = exec_on(engine, DB, "auth", code, admin(), None)
            .await
            .unwrap()
            .body;
        assert_eq!(root["has_editor"], true);
        assert_eq!(root["require_editor"], true);
        assert_eq!(root["access_other"], true);

        let anon = exec_on(engine, DB, "auth", code, ScriptUser::anonymous(), None)
            .await
            .unwrap()
            .body;
        assert_eq!(anon["authenticated"], false);
        assert_eq!(anon["require_auth"], false);
        assert!(anon["require_auth_err"]
            .as_str()
            .unwrap()
            .contains("UNAUTHORIZED:401"));
        assert!(anon["require_editor_err"]
            .as_str()
            .unwrap()
            .contains("UNAUTHORIZED:401"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streams_are_listed_and_stopped_per_database() {
    let env = Env::new();
    seed(&env, "orders", &[]);
    let manager = Arc::new(StreamManager::new(env.storage.clone()));
    let q = solidb::sdbql::parse(
        "CREATE STREAM big_orders AS FOR d IN orders WINDOW TUMBLING (SIZE \"1m\") RETURN d",
    )
    .unwrap();
    manager.create_stream(DB, q).unwrap();

    let plain = ScriptEngine::new(env.storage.clone(), env.stats.clone())
        .with_stream_manager(manager.clone());
    let pooled = ScriptEngine::new(env.storage.clone(), env.stats.clone())
        .with_stream_manager(manager.clone())
        .with_lua_pool(Arc::new(LuaPool::new(1)))
        .with_script_cache(Arc::new(ScriptCache::new(8)));

    let list = "local l = solidb.streams.list() return { n = #l, name = l[1] and l[1].name, has_ts = l[1] ~= nil and l[1].created_at > 0 }";
    for engine in [&plain, &pooled] {
        let out = exec_on(engine, DB, "streams", list, ScriptUser::anonymous(), None)
            .await
            .unwrap()
            .body;
        assert_eq!(out, json!({ "n": 1, "name": "big_orders", "has_ts": true }));
    }
    let out = exec_on(
        &pooled,
        DB,
        "streams_stop",
        "solidb.streams.stop('big_orders') return #solidb.streams.list()",
        ScriptUser::anonymous(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.body, json!(0));
    assert!(manager.list_streams(DB).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn response_overrides_and_builders() {
    let env = Env::new();
    let res = env
        .exec_as(
            "solidb.status(201) solidb.header('x-a', 'b') return { ok = true }",
            ScriptUser::anonymous(),
        )
        .await
        .unwrap();
    assert_eq!(res.status, 201);
    assert_eq!(res.headers.get("x-a").map(String::as_str), Some("b"));
    assert_eq!(res.body, json!({ "ok": true }));

    let res = env
        .exec_as(
            "return response.json({ a = 1 }, 202, { ['x-num'] = 5, ['x-str'] = 's' })",
            ScriptUser::anonymous(),
        )
        .await
        .unwrap();
    assert_eq!(res.status, 202);
    assert_eq!(res.headers.get("x-num").map(String::as_str), Some("5"));
    assert_eq!(res.headers.get("x-str").map(String::as_str), Some("s"));

    let res = env
        .exec_as(
            "return response.cors({ a = 1 }, { origin = 'https://x.test', methods = 'GET', headers = { 'a', 'b' }, credentials = true, max_age = 600 })",
            ScriptUser::anonymous(),
        )
        .await
        .unwrap();
    let h = |k: &str| res.headers.get(k).cloned();
    assert_eq!(
        h("Access-Control-Allow-Origin").as_deref(),
        Some("https://x.test")
    );
    assert_eq!(h("Access-Control-Allow-Methods").as_deref(), Some("GET"));
    assert_eq!(
        h("Access-Control-Allow-Headers").as_deref(),
        Some("[\"a\",\"b\"]")
    );
    assert_eq!(
        h("Access-Control-Allow-Credentials").as_deref(),
        Some("true")
    );
    assert_eq!(h("Access-Control-Max-Age").as_deref(), Some("600"));

    let res = env
        .exec_as("return response.cors('x')", ScriptUser::anonymous())
        .await
        .unwrap();
    assert_eq!(
        res.headers
            .get("Access-Control-Allow-Origin")
            .map(String::as_str),
        Some("*")
    );
    assert!(!res.headers.contains_key("Access-Control-Allow-Credentials"));

    let res = env
        .exec_as(
            "return response.html('<p>x</p>', 404)",
            ScriptUser::anonymous(),
        )
        .await
        .unwrap();
    assert_eq!(res.status, 404);
    assert_eq!(res.raw_body.as_deref(), Some(&b"<p>x</p>"[..]));
    let res = env
        .exec_as("return response.redirect('/next')", ScriptUser::anonymous())
        .await
        .unwrap();
    assert_eq!(res.status, 302);
    assert_eq!(
        res.headers.get("Location").map(String::as_str),
        Some("/next")
    );

    for (code, want) in [
        ("solidb.status(99) return 1", "invalid HTTP status 99"),
        ("return response.json({}, 600)", "invalid HTTP status 600"),
        (
            "return response.json({}, 200, 'not a table')",
            "headers must be a table",
        ),
    ] {
        let err = env.run_err(code).await;
        assert!(err.contains(want), "{code}: {err}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pooled_engine_compile_errors_with_and_without_a_bytecode_cache() {
    let env = Env::new();
    let uncached = ScriptEngine::new(env.storage.clone(), env.stats.clone())
        .with_lua_pool(Arc::new(LuaPool::new(1)));
    let err = exec_on(
        &uncached,
        DB,
        "broken",
        "return (",
        ScriptUser::anonymous(),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err:?}").contains("Script compilation error"),
        "{err:?}"
    );
    let err = exec_on(
        &env.pooled,
        DB,
        "broken",
        "return (",
        ScriptUser::anonymous(),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err:?}").contains("Bytecode compilation error"),
        "{err:?}"
    );
    // The uncached pooled engine still runs a good script after that.
    let ok = exec_on(
        &uncached,
        DB,
        "fine",
        "return 1 + 1",
        ScriptUser::anonymous(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ok.body, json!(2));
}
