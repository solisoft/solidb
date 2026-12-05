//! Smaller edges of the scripting runtime: value kinds the converters and
//! dev tools meet less often, sanitising and validation corner cases, odd
//! `_files` metadata, the bytecode cache's eviction, serde defaults of the
//! stored script and service records, and channel error texts.

use crate::lua_websocket_tests::{connect, next_text, outcome, serve};
use crate::support::{Env, DB};
use serde_json::{json, Value};
use solidb::scripting::channel_manager::ChannelError;
use solidb::scripting::engine::ScriptCache;
use solidb::scripting::{ChannelManager, Script, Service};
use std::collections::HashMap;
use std::sync::Arc;

#[tokio::test]
async fn dev_tools_validation_and_response_edges() {
    let env = Env::new();
    let cases: &[(&str, Value)] = &[
        ("solidb.dump(response.json({}))", json!("<userdata>")),
        ("solidb.inspect(response.json({})).type", json!("userdata")),
        ("solidb.dump('\\xff\\xfe')", json!("\"<invalid utf8>\"")),
        // 60 failing items: the error list stops at 50.
        (
            "(function() local items = {} for i = 1, 60 do items[i] = 'x' end local r = solidb.validate_detailed(items, { type = 'array', items = { type = 'integer' } }) return { r.valid, r.error_count, #r.errors } end)()",
            json!([false, 50, 50]),
        ),
        // Field lists do not apply to bare strings (no field name).
        (
            "solidb.sanitize({ 'MiXed' }, { lowercase = { 'x' }, uppercase = { 'x' } })",
            json!(["MiXed"]),
        ),
        (
            "solidb.sanitize({ on = true, ratio = 1.5, n = 2 }, { trim = true })",
            json!({ "on": true, "ratio": 1.5, "n": 2 }),
        ),
        (
            "(function() local r = response.cors({}, { origin = 'https://o.test' }) return solidb.typeof(r) end)()",
            json!("unknown"),
        ),
        ("solidb.now() > 1700000000", json!(true)),
        (
            "tostring(select(2, pcall(crypto.jwt_decode, 'eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.e30.sig', 'k'))):find('Unsupported JWT algorithm', 1, true) ~= nil",
            json!(true),
        ),
    ];
    for (expr, want) in cases {
        assert_eq!(&env.run(&format!("return {expr}")).await, want, "{expr}");
    }
    // A cors option left out falls back to its default.
    let res = env
        .exec_as(
            "return response.cors({}, { origin = 'https://o.test' })",
            solidb::scripting::ScriptUser::anonymous(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.headers
            .get("Access-Control-Allow-Methods")
            .map(String::as_str),
        Some("GET, POST, PUT, DELETE, OPTIONS")
    );
    // solidb.now() also exists on the pooled engine (a static global there).
    let pooled = env
        .pooled_exec(
            "now",
            "return solidb.now() > 1700000000",
            solidb::scripting::ScriptUser::anonymous(),
        )
        .await
        .unwrap();
    assert_eq!(pooled.body, json!(true));
}

#[tokio::test]
async fn repl_output_of_every_value_kind() {
    let env = Env::new();
    let mut out = Vec::new();
    let (v, _) = env
        .plain
        .execute_repl(
            r#"
            print({ 1.5, true, "s", { 2 } })
            print({ [2] = "two", [1.5] = "x", [true] = "skipped", f = print })
            solidb.log({ n = 0.25 })
            return f()
            "#,
            DB,
            crate::support::admin(),
            &HashMap::new(),
            // A function stored under a non-string key is not replayed.
            &["rawset(_ENV, 1, function() end) function f() return 'kept' end".to_string()],
            &mut out,
            5_000,
        )
        .await
        .unwrap();
    assert_eq!(v, json!("kept"));
    assert_eq!(out[0], "[1.5,true,\"s\",[2]]");
    let second: Value = serde_json::from_str(&out[1]).unwrap();
    assert_eq!(second, json!({ "2": "two", "1.5": "x", "f": null }));
    assert_eq!(out[2], "{\"n\":0.25}");
}

#[tokio::test]
async fn file_metadata_with_flags_and_short_or_zip_uploads() {
    let env = Env::new();
    let out = env
        .run(
            r#"
            local tiny = solidb.upload({ 1, 2 })
            local zip = solidb.upload({ 0x50, 0x4B, 0x03, 0x04, 0, 0 })
            return { tiny = tiny.mime_type, zip = zip.mime_type, zip_ext = zip.filename:sub(-4) }
            "#,
        )
        .await;
    assert_eq!(
        out,
        json!({ "tiny": "application/octet-stream", "zip": "application/zip", "zip_ext": ".zip" })
    );
    // Metadata written by something else, with a flag and a fraction.
    let files = env
        .storage
        .get_database(DB)
        .unwrap()
        .get_collection("_files")
        .unwrap();
    files
        .insert(
            json!({ "_key": "manual", "pinned": true, "ratio": 0.5, "tags": ["a"], "size": -1 }),
        )
        .unwrap();
    let out = env
        .run(
            r#"
            local i = solidb.file_info("manual")
            local found
            for _, f in ipairs(solidb.file_list()) do if f._key == "manual" then found = f end end
            return { i.pinned, i.ratio, i.size, i.tags == nil, found.pinned, found.ratio, found.size }
            "#,
        )
        .await;
    assert_eq!(out, json!([true, 0.5, -1.0, true, true, 0.5, -1.0]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn websocket_broadcast_carries_every_lua_value_kind() {
    let env = Env::new();
    let cm = Arc::new(ChannelManager::new());
    let (url, mut done) = serve(
        env.plain.clone().with_channel_manager(cm),
        r#"
        local ws = solidb.ws
        ws.channel.subscribe("kinds")
        ws.channel.broadcast("kinds", {
            int = 1, float = 2.5, yes = true, text = "t", list = { 1, 2 },
            nested = { [3] = "three", [1.5] = "f", [false] = "dropped" }, fn = print,
        })
        local ev = ws.recv_any(2000)
        ws.channel.broadcast("kinds", 7)
        local ev2 = ws.recv_any(2000)
        ws.channel.broadcast("kinds", nil)
        local ev3 = ws.recv_any(2000)
        ws.presence.join("kinds", "plain string info")
        local ev4 = ws.recv_any(2000)
        ws.send(json.encode({ a = ev[1].data, b = ev2[1].data, c = ev3[1].data == nil, d = ev4[1].user_info }))
        ws.recv()
        "#,
    )
    .await;
    let mut c = connect(&url).await;
    let got: Value = serde_json::from_str(&next_text(&mut c).await).unwrap();
    assert_eq!(got["a"]["int"], 1);
    assert_eq!(got["a"]["float"], 2.5);
    assert_eq!(got["a"]["yes"], true);
    assert_eq!(got["a"]["text"], "t");
    assert_eq!(got["a"]["list"], json!([1, 2]));
    assert_eq!(got["a"]["nested"], json!({ "3": "three", "1.5": "f" }));
    assert_eq!(got["a"].get("fn"), None);
    assert_eq!(got["b"], 7);
    assert_eq!(got["c"], true);
    assert_eq!(got["d"], "plain string info");
    c.close(None).await.unwrap();
    assert_eq!(outcome(&mut done).await, Ok(()));
}

#[test]
fn bytecode_cache_evicts_and_records_and_errors() {
    let cache = ScriptCache::new(2);
    for (key, code) in [("a", "return 1"), ("b", "return 2"), ("c", "return 3")] {
        cache.insert(key, code, code.as_bytes().to_vec());
    }
    let present = ["a", "b", "c"]
        .iter()
        .zip(["return 1", "return 2", "return 3"])
        .filter(|(k, c)| cache.get(k, c).is_some())
        .count();
    assert_eq!(present, 2, "one entry evicted at capacity 2");
    assert!(ScriptCache::with_default_size()
        .get("a", "return 1")
        .is_none());

    // Records stored by older servers lack the defaulted fields.
    let service: Service = serde_json::from_value(json!({
        "_key": "svc", "name": "Svc", "description": null, "version": null,
        "database": DB, "created_at": "", "updated_at": ""
    }))
    .unwrap();
    assert!(service.enabled);
    assert!(service.require_auth);
    let script: Script = serde_json::from_value(json!({
        "_key": "s", "name": "S", "methods": ["GET"], "path": "p", "collection": null,
        "code": "return 1", "description": null, "created_at": "", "updated_at": ""
    }))
    .unwrap();
    assert_eq!(script.database, "_system");
    assert_eq!(script.service, "default");

    assert_eq!(
        ChannelError::NoSubscribers.to_string(),
        "No subscribers to receive message"
    );
    assert_eq!(
        ChannelError::SendError("full".into()).to_string(),
        "Send error: full"
    );
}

/// `recv_any` answers nil for a heartbeat frame and for a close, without a
/// channel manager in the way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recv_any_returns_nil_for_pings_and_close() {
    use futures::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    let env = Env::new();
    let (url, mut done) = serve(
        env.plain.clone(),
        r#"
        local ws = solidb.ws
        ws.send("ready")
        local ping = ws.recv_any(5000)
        ws.send("ping:" .. tostring(ping))
        local closed = ws.recv_any(5000)
        if closed ~= nil then error("expected nil on close") end
        "#,
    )
    .await;
    let mut c = connect(&url).await;
    assert_eq!(next_text(&mut c).await, "ready");
    c.send(Message::Ping(vec![7].into())).await.unwrap();
    assert_eq!(next_text(&mut c).await, "ping:nil");
    c.close(None).await.unwrap();
    assert_eq!(outcome(&mut done).await, Ok(()));
}
