//! The helper libraries a script gets for free: `string.*` / `table.*`
//! extensions, the `solidb.*` developer tools (dump, inspect, profile,
//! benchmark, mock, assert_eq), the error-handling helpers (validate_condition,
//! check_permissions, validate_input, rate_limit, timeout, retry, fallback,
//! try), schema validation and sanitising, cookies, the per-database cache,
//! and `fetch`'s SSRF refusals. Each case states the value a script gets.

use crate::support::Env;
use serde_json::{json, Value};

/// Evaluate each `expr` as `return <expr>` and compare with `want`.
async fn check(env: &Env, cases: &[(&str, Value)]) {
    for (expr, want) in cases {
        let got = env.run(&format!("return {expr}")).await;
        assert_eq!(&got, want, "return {expr}");
    }
}

/// Each `code` must fail with an error containing `want`.
async fn check_err(env: &Env, cases: &[(&str, &str)]) {
    for (code, want) in cases {
        let err = env.run_err(code).await;
        assert!(err.contains(want), "{code}\n  wanted {want:?}\n  got {err}");
    }
}

#[tokio::test]
async fn string_extensions() {
    let env = Env::new();
    check(
        &env,
        &[
            (
                "string.slugify('Héllo Wörld, Ça Va? Ñandú ßtraße')",
                json!("hello-world-ca-va-nandu-strase"),
            ),
            (
                "string.slugify('Àlïçé Ôtõ Ûrì ã')",
                json!("alice-oto-uri-a"),
            ),
            ("string.slugify('--Already-Slug--')", json!("already-slug")),
            ("string.truncate('hello', 10)", json!("hello")),
            ("string.truncate('hello world', 2)", json!("..")),
            (
                "string.truncate('hello wonderful world', 15)",
                json!("hello wonder..."),
            ),
            (
                "string.truncate('the quick brown fox', 15)",
                json!("the quick..."),
            ),
            ("string.truncate('abcdefghij', 6, '~')", json!("abcde~")),
            (
                "string.template('{{a}}-{{b}}-{{c}}-{{d}}', { a = 'x', b = 2, c = 1.5, d = true })",
                json!("x-2-1.5-true"),
            ),
            (
                "string.template('[{{t}}]', { t = {} }):find('{{t}}', 1, true) == nil",
                json!(true),
            ),
            ("string.template('{{a}}', 'not a table')", json!("{{a}}")),
            ("string.split('a,b,,c', ',')", json!(["a", "b", "", "c"])),
            ("string.split('a b c')", json!(["a", "b", "c"])),
            ("string.trim('  padded  ')", json!("padded")),
            ("string.pad_left('7', 3, '0')", json!("007")),
            ("string.pad_left('1234', 3, '0')", json!("1234")),
            ("string.pad_left('ab', 4)", json!("  ab")),
            ("string.pad_right('ab', 4, '-')", json!("ab--")),
            ("string.pad_right('abcd', 2)", json!("abcd")),
            ("string.pad_right('a', 3)", json!("a  ")),
            ("string.capitalize('')", json!("")),
            ("string.capitalize('élan vital')", json!("Élan vital")),
            (
                "string.title_case('hello   big world')",
                json!("Hello Big World"),
            ),
            ("string.regex('abc123', '\\\\d+')", json!(true)),
            ("string.regex('abc', '^\\\\d+$')", json!(false)),
            (
                "string.regex_replace('a1b22', '\\\\d+', '#')",
                json!("a#b#"),
            ),
        ],
    )
    .await;
    check_err(
        &env,
        &[
            (
                "return string.regex('x', string.rep('a', 1001))",
                "Pattern too long",
            ),
            ("return string.regex('x', '(')", "regex"),
            ("return string.regex_replace('x', '[', 'y')", "regex"),
        ],
    )
    .await;
}

#[tokio::test]
async fn table_extensions() {
    let env = Env::new();
    check(
        &env,
        &[
            (
                "table.deep_merge({ a = 1, n = { x = 1, y = 2 } }, { b = 2, n = { y = 3, z = 4 } })",
                json!({ "a": 1, "b": 2, "n": { "x": 1, "y": 3, "z": 4 } }),
            ),
            ("table.deep_merge({ n = { x = 1 } }, { n = 5 })", json!({ "n": 5 })),
            ("table.keys({ only = 1 })", json!(["only"])),
            ("#table.keys({ a = 1, b = 2, c = 3 })", json!(3)),
            ("table.values({ only = 'v' })", json!(["v"])),
            ("table.contains({ 1, 'x', true, 2.5 }, 'x')", json!(true)),
            ("table.contains({ 1, 2 }, 2.0)", json!(true)),
            ("table.contains({ 1.5 }, 1.5)", json!(true)),
            ("table.contains({ 2.0 }, 2)", json!(true)),
            ("table.contains({ true }, true)", json!(true)),
            ("table.contains({ 1 }, '1')", json!(false)),
            ("table.contains({}, 1)", json!(false)),
            (
                "table.filter({ 1, 2, 3, 4 }, function(v) return v % 2 == 0 end)",
                json!([2, 4]),
            ),
            ("table.map({ 1, 2, 3 }, function(v, k) return v * k end)", json!([1, 4, 9])),
        ],
    )
    .await;
}

#[tokio::test]
async fn dump_debug_and_inspect() {
    let env = Env::new();
    check(
        &env,
        &[
            ("solidb.dump(nil)", json!("nil")),
            ("solidb.dump(1.5)", json!("1.5")),
            ("solidb.dump(7)", json!("7")),
            ("solidb.dump(false)", json!("false")),
            ("solidb.dump('a\"b')", json!("\"a\\\"b\"")),
            ("solidb.dump({})", json!("[]")),
            ("solidb.dump({ 1, 2, 3 })", json!("[1, 2, 3]")),
            (
                "solidb.dump({ 1, 2, 3, 4 })",
                json!("[\n  1,\n  2,\n  3,\n  4\n]"),
            ),
            ("solidb.dump({ a = 1 })", json!("{ a: 1 }")),
            ("solidb.dump({ 1, x = 2 })", json!("{ [1]: 1, x: 2 }")),
            ("solidb.dump({ [true] = 1 })", json!("{ [true]: 1 }")),
            ("solidb.dump(print)", json!("<function>")),
            (
                "solidb.dump(coroutine.create(function() end))",
                json!("<thread>"),
            ),
            (
                "solidb.dump({ list = { 1, 2, 3, 4 } }):find('\\n', 1, true) ~= nil",
                json!(true),
            ),
            (
                "select(2, solidb.dump({ a = 1, b = 2, c = 3 }):gsub('\\n', '')) == 4",
                json!(true),
            ),
            ("solidb.debug({ a = 1 })", json!("{ a: 1 }")),
            (
                "solidb.inspect('abc')",
                json!({ "type": "string", "length": 3, "value": "abc" }),
            ),
            (
                "solidb.inspect(5)",
                json!({ "type": "integer", "value": 5 }),
            ),
            (
                "solidb.inspect(1.5)",
                json!({ "type": "number", "value": 1.5 }),
            ),
            (
                "solidb.inspect(true)",
                json!({ "type": "boolean", "value": true }),
            ),
            ("solidb.inspect(nil)", json!({ "type": "nil" })),
            ("solidb.inspect(print)", json!({ "type": "function" })),
            (
                "solidb.inspect(coroutine.create(function() end))",
                json!({ "type": "thread" }),
            ),
            (
                "solidb.inspect({ 10, 20, 30 })",
                json!({ "type": "table", "count": 3, "is_array": true, "keys": ["1", "2", "3"] }),
            ),
            (
                "solidb.inspect({ k = 'v' })",
                json!({ "type": "table", "count": 1, "is_array": false, "keys": ["\"k\""] }),
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn profile_benchmark_and_assertions() {
    let env = Env::new();
    let out = env
        .run(
            r#"
            local p = solidb.profile(function(x) return x * 2 end, 21)
            local q = solidb.profile(function() return "ok" end)
            local b = solidb.benchmark(function() local s = 0 for i = 1, 10 do s = s + i end end, 5)
            local d = solidb.benchmark(function() end)
            return {
                p_result = p.result, p_ms_ok = p.duration_ms >= 0 and p.duration_us >= 0,
                q_result = q.result,
                b_iter = b.iterations, b_order = b.min_ms <= b.avg_ms and b.avg_ms <= b.max_ms,
                b_total_ok = b.total_ms >= b.max_ms, b_std_ok = b.std_dev_ms >= 0,
                d_iter = d.iterations,
            }
            "#,
        )
        .await;
    assert_eq!(
        out,
        json!({
            "p_result": 42, "p_ms_ok": true, "q_result": "ok", "b_iter": 5,
            "b_order": true, "b_total_ok": true, "b_std_ok": true, "d_iter": 100
        })
    );

    check(
        &env,
        &[
            ("solidb.assert(true)", json!(true)),
            ("solidb.assert_eq(1, 1.0)", json!(true)),
            ("solidb.assert_eq(2.0, 2)", json!(true)),
            ("solidb.assert_eq(1.5, 1.5)", json!(true)),
            ("solidb.assert_eq('a', 'a')", json!(true)),
            ("solidb.assert_eq(nil, nil)", json!(true)),
            ("solidb.assert_eq(true, true)", json!(true)),
            (
                "solidb.assert_eq({ a = { 1, 2 } }, { a = { 1, 2 } })",
                json!(true),
            ),
            (
                "pcall(solidb.assert_eq, { a = 1 }, { a = 1, b = 2 })",
                json!(false),
            ),
            (
                "pcall(solidb.assert_eq, { a = 1 }, { a = 2 })",
                json!(false),
            ),
            (
                "pcall(solidb.assert_eq, { x = 1 }, { y = 1 })",
                json!(false),
            ),
            ("pcall(solidb.assert_eq, 'a', 1)", json!(false)),
        ],
    )
    .await;
    check_err(
        &env,
        &[
            ("solidb.assert(false)", "ASSERT:Assertion failed"),
            ("solidb.assert(false, 'nope')", "ASSERT:nope"),
            ("solidb.assert_eq(1, 2)", "Assertion failed: 1 != 2"),
            ("solidb.assert_eq(1, 2, 'custom message')", "custom message"),
        ],
    )
    .await;
}

#[tokio::test]
async fn mock_collection() {
    let env = Env::new();
    let out = env
        .run(
            r#"
            local m = solidb.mock("users", { a = { name = "A" } })
            local got = m:get("a").name
            m:insert({ _key = "b", name = "B" })
            local c = m:insert({ name = "C" })
            local count3 = m:count()
            local upd = m:update("a", { age = 3 })
            local upd_ok, upd_err = pcall(m.update, m, "zz", { age = 1 })
            local del1 = m:delete("b")
            local del2 = m:delete("b")
            local all = #m:all()
            m:reset()
            return {
                name = m._name, got = got, generated_key_len = #c._key, c_name = c.name,
                count3 = count3, upd_age = upd.age, upd_name = upd.name,
                upd_ok = upd_ok, upd_err = tostring(upd_err),
                del1 = del1, del2 = del2, all = all, after_reset = m:count(),
            }
            "#,
        )
        .await;
    assert_eq!(out["name"], "users");
    assert_eq!(out["got"], "A");
    assert_eq!(out["generated_key_len"], 36);
    assert_eq!(out["c_name"], "C");
    assert_eq!(out["count3"], 3);
    assert_eq!(out["upd_age"], 3);
    assert_eq!(out["upd_name"], "A");
    assert_eq!(out["upd_ok"], false);
    assert!(out["upd_err"]
        .as_str()
        .unwrap()
        .contains("Document not found: zz"));
    assert_eq!(out["del1"], true);
    assert_eq!(out["del2"], false);
    assert_eq!(out["all"], 2);
    assert_eq!(out["after_reset"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn error_handling_helpers() {
    let env = Env::new();
    check(
        &env,
        &[
            ("solidb.validate_condition(true, 'fine')", json!(true)),
            (
                "solidb.check_permissions({ permissions = { 'read', 'write' } }, { 'read', 'write' })",
                json!(true),
            ),
            ("solidb.timeout(1000, function() return 5 end)", json!(5)),
            (
                "(function() local n = 0 return solidb.retry(3, 1, function() n = n + 1 if n < 3 then error('boom') end return n end) end)()",
                json!(3),
            ),
            (
                "solidb.fallback(function() error('primary down') end, function() return 'fb' end)",
                json!("fb"),
            ),
            ("solidb.fallback(function() return 'p' end, function() return 'fb' end)", json!("p")),
            (
                "solidb.try(function() error('oops') end, function(e) return 'caught: ' .. e end):sub(1, 7)",
                json!("caught:"),
            ),
            ("solidb.try(function() return 9 end)", json!(9)),
            (
                "solidb.validate_input({ name = 'a', age = 5, tags = { 'x' }, meta = { k = 1 }, on = true }, { name = { required = true, type = 'string' }, age = { type = 'number', min = 1, max = 10 }, tags = { type = 'array' }, meta = { type = 'object' }, on = { type = 'boolean' } })",
                json!(true),
            ),
            ("solidb.validate_input({ a = 1 }, 'not rules')", json!(true)),
        ],
    )
    .await;
    check_err(
        &env,
        &[
            (
                "solidb.validate_condition(false, 'bad thing', 422)",
                "VALIDATION:422:bad thing",
            ),
            (
                "solidb.validate_condition(false, 'bad default')",
                "VALIDATION:400:bad default",
            ),
            (
                "solidb.check_permissions({ permissions = { 'read' } }, { 'write' })",
                "PERMISSION_DENIED:Missing permission: write",
            ),
            (
                "solidb.check_permissions({ name = 'no perms' }, { 'read' })",
                "PERMISSION_DENIED:Missing permission: read",
            ),
            (
                "solidb.check_permissions('x', { 'read' })",
                "Invalid user or permissions format",
            ),
            (
                "solidb.timeout(10, function() time.sleep(500) return 1 end)",
                "TIMEOUT:Operation timed out after 10ms",
            ),
            (
                "solidb.retry(2, 1, function() error('always') end)",
                "RETRY_FAILED:All 2 attempts failed",
            ),
            ("solidb.try(function() error('uncaught') end)", "uncaught"),
            (
                "solidb.try(function() error('first') end, function() error('second') end)",
                "Catch function failed",
            ),
            (
                "solidb.validate_input({}, { email = { required = true } })",
                "Required field missing: email",
            ),
            (
                "solidb.validate_input({ n = 'x' }, { n = { type = 'number' } })",
                "Field n must be of type number",
            ),
            (
                "solidb.validate_input({ n = 1 }, { n = { type = 'string' } })",
                "Field n must be of type string",
            ),
            (
                "solidb.validate_input({ n = 1 }, { n = { type = 'boolean' } })",
                "Field n must be of type boolean",
            ),
            (
                "solidb.validate_input({ n = 1 }, { n = { type = 'array' } })",
                "Field n must be of type array",
            ),
            (
                "solidb.validate_input({ n = 1 }, { n = { type = 'object' } })",
                "Field n must be of type object",
            ),
            (
                "solidb.validate_input({ n = 1 }, { n = { type = 'date' } })",
                "Field n must be of type date",
            ),
            (
                "solidb.validate_input({ n = 0 }, { n = { min = 1 } })",
                "Field n must be at least 1",
            ),
            (
                "solidb.validate_input({ n = 11 }, { n = { max = 10 } })",
                "Field n must be at most 10",
            ),
        ],
    )
    .await;

    // rate_limit: a fresh identifier gets `max` calls per window, then 429.
    let out = env
        .run(
            r#"
            local id = "rl-" .. crypto.uuid()
            local a = solidb.rate_limit(id, 2, 60)
            local b = solidb.rate_limit(id, 2, 60)
            local ok, err = pcall(solidb.rate_limit, id, 2, 60)
            return { a = a, b = b, third_ok = ok, err = tostring(err) }
            "#,
        )
        .await;
    assert_eq!(out["a"], true);
    assert_eq!(out["b"], true);
    assert_eq!(out["third_ok"], false);
    assert!(out["err"]
        .as_str()
        .unwrap()
        .contains("RATE_LIMIT:429:Too many requests"));
}

#[tokio::test]
async fn schema_validation_sanitize_and_typeof() {
    let env = Env::new();
    check(
        &env,
        &[
            ("solidb.validate({ a = 1 }, { type = 'object' })", json!(true)),
            ("solidb.validate('x', { type = 'number' })", json!(false)),
            (
                "solidb.validate_detailed({ a = 1 }, { type = 'object' }).valid",
                json!(true),
            ),
            (
                "(function() local r = solidb.validate_detailed({ age = 'old' }, { type = 'object', properties = { age = { type = 'integer' } } }) return { r.valid, r.error_count, r.errors[1].path } end)()",
                json!([false, 1, "/age"]),
            ),
            (
                "solidb.sanitize({ Name = '  Bob   <b>X</b> ', tags = { ' A ', 'b' }, n = 5 }, { trim = true, strip_html = true })",
                json!({ "Name": "Bob X", "tags": ["A", "b"], "n": 5 }),
            ),
            (
                "solidb.sanitize({ a = ' A  a ', b = 'MiXed', c = 'up', d = ' keep ' }, { trim = { 'a' }, lowercase = { 'b' }, uppercase = { 'c' } })",
                json!({ "a": "A a", "b": "mixed", "c": "UP", "d": " keep " }),
            ),
            (
                "solidb.sanitize({ x = 'MiX  ed' }, { lowercase = true, normalize_whitespace = true })",
                json!({ "x": "mix ed" }),
            ),
            ("solidb.sanitize({ x = 'up' }, { uppercase = true })", json!({ "x": "UP" })),
            ("solidb.sanitize({ [' K '] = 'v' }, { trim_keys = true })", json!({ "K": "v" })),
            ("solidb.sanitize({ KeY = 'VaL' }, { lowercase_keys = true })", json!({ "key": "val" })),
            (
                "solidb.sanitize({ Key = 'v', Other = 'w' }, { sanitize_keys = { 'Key' }, uppercase = true })",
                json!({ "KEY": "V", "Other": "W" }),
            ),
            ("solidb.sanitize({ x = 'a' }, { trim = { 'y' }, lowercase = { 'y' }, uppercase = { 'y' } })", json!({ "x": "a" })),
            ("solidb.sanitize({ ' a ' }, { trim = { 'y' } })", json!([" a "])),
            ("solidb.typeof('s')", json!("string")),
            ("solidb.typeof(1)", json!("number")),
            ("solidb.typeof(1.5)", json!("number")),
            ("solidb.typeof(true)", json!("boolean")),
            ("solidb.typeof({})", json!("table")),
            ("solidb.typeof(print)", json!("function")),
            ("solidb.typeof(nil)", json!("nil")),
            ("solidb.typeof(coroutine.create(function() end))", json!("unknown")),
        ],
    )
    .await;
    check_err(
        &env,
        &[
            (
                "solidb.validate({}, { type = 'no-such-type' })",
                "Invalid schema",
            ),
            (
                "solidb.validate_detailed({}, { type = 'no-such-type' })",
                "Invalid schema",
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn cookies_redirects_and_cache() {
    let env = Env::new();
    check(
        &env,
        &[
            ("solidb.set_cookie('sid', 'v')", json!(true)),
            (
                "solidb.set_cookie('sid', 'v', { expires = '1700000000', path = '/', domain = 'example.com', secure = true, httpOnly = true, sameSite = 'Lax' })",
                json!(true),
            ),
            (
                "solidb.set_cookie('sid', 'v', { expires = '2030-01-01T00:00:00Z', sameSite = 'None' })",
                json!(true),
            ),
            ("solidb.set_cookie('sid', 'v', { expires = 'whenever', sameSite = 'Strict' })", json!(true)),
            ("solidb.set_cookie('sid', 'v', { sameSite = 'Bogus' })", json!(true)),
            (
                "(function() solidb.cache('cfg', { a = { 1, 2 }, b = true, c = 1.5, d = 's', e = 3 }, 60) return solidb.cache_get('cfg') end)()",
                json!({ "a": [1, 2], "b": true, "c": 1.5, "d": "s", "e": 3 }),
            ),
            ("solidb.cache_get('never-set') == nil", json!(true)),
            // ttl 0: expired as soon as it is stored, and evicted on read.
            ("(function() solidb.cache('gone', 1, 0) return solidb.cache_get('gone') == nil end)()", json!(true)),
            ("(function() solidb.cache('dflt', 'x') return solidb.cache_get('dflt') end)()", json!("x")),
        ],
    )
    .await;
    check_err(&env, &[("solidb.redirect('/login')", "REDIRECT:/login")]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_refuses_internal_and_malformed_targets() {
    let env = Env::new();
    check_err(
        &env,
        &[
            ("return solidb.fetch('ftp://example.com/x')", "only http and https schemes are allowed"),
            ("return solidb.fetch('http://')", "SSRF protection"),
            ("return solidb.fetch('http://127.0.0.1:1/')", "SSRF protection"),
            ("return solidb.fetch('http://10.0.0.1/')", "SSRF protection"),
            ("return solidb.fetch('http://[::1]:8080/')", "SSRF protection"),
            ("return solidb.fetch('http://localhost:6745/')", "localhost not allowed"),
            (
                "return solidb.fetch('http://169.254.169.254/latest', { method = 'POST', headers = { a = 'b' }, body = 'x' })",
                "SSRF protection",
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn time_namespace() {
    let env = Env::new();
    check(
        &env,
        &[
            ("time.format(0, '%Y-%m-%d')", json!("1970-01-01")),
            ("time.iso(86400)", json!("1970-01-02T00:00:00+00:00")),
            ("time.iso(1.5):sub(1, 21)", json!("1970-01-01T00:00:01.5")),
            ("time.parse('1970-01-01T00:01:00Z')", json!(60.0)),
            ("time.add(0, 1500, 'ms')", json!(1.5)),
            ("time.add(0, 2, 's')", json!(2.0)),
            ("time.add(0, 2, 'm')", json!(120.0)),
            ("time.add(0, 1, 'h')", json!(3600.0)),
            ("time.add(0, 1, 'd')", json!(86400.0)),
            ("time.subtract(100, 500, 'ms')", json!(99.5)),
            ("time.subtract(100, 1, 's')", json!(99.0)),
            ("time.subtract(200, 1, 'm')", json!(140.0)),
            ("time.subtract(7200, 1, 'h')", json!(3600.0)),
            ("time.subtract(86400, 1, 'd')", json!(0.0)),
            (
                "time.now() > 1.7e9 and time.now_ms() > 1.7e12 and time.now_ns() > 0",
                json!(true),
            ),
            ("type(time.iso())", json!("string")),
            // The calendar functions of `setup_time_globals` stay in the
            // table `time_ext` extends (it used to replace it: all nil).
            (
                "time.year(0) .. '-' .. time.month(0) .. '-' .. time.day(0) .. ' ' .. time.weekday(0)",
                json!("1970-1-1 4"),
            ),
            ("time.diff(100, 40)", json!(60)),
            ("type(time.date()) == 'string' and time.millis() > 1.7e12", json!(true)),
        ],
    )
    .await;
    let both = env
        .run_both(
            "time_calendar",
            "return {time.year(86400 * 365), time.hour(3600), time.minute(60), time.second(1)}",
        )
        .await;
    assert_eq!(both, json!([1971, 1, 1, 1]));
    check_err(
        &env,
        &[
            ("return time.add(0, 1, 'weeks')", "Unknown unit: weeks"),
            ("return time.subtract(0, 1, 'y')", "Unknown unit: y"),
            ("return time.parse('yesterday')", "Parse error"),
            ("return time.format(1e300, '%Y')", "Invalid timestamp"),
            ("return time.iso(1e300)", "Invalid timestamp"),
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_helpers_on_both_engines() {
    let env = Env::new();
    let code = r#"
        local doc = json.decode('{"a":[1,2],"b":{"c":null,"d":1.5}}')
        return {
            enc = json.encode({ k = { 1, 2 } }),
            a2 = doc.a[2], d = doc.b.d,
            senc = solidb.json_encode({ 3 }),
            sdec = solidb.json_decode('[4, "x"]'),
            bad = pcall(json.decode, "{nope"),
            sbad = pcall(solidb.json_decode, "[1,"),
            zero = json.decode(json.encode({ [0] = "z", [1] = "a" })),
        }
    "#;
    let out = env.run_both("json", code).await;
    assert_eq!(
        out,
        json!({ "enc": "{\"k\":[1,2]}", "a2": 2, "d": 1.5, "senc": "[3]", "sdec": [4, "x"], "bad": false, "sbad": false, "zero": { "0": "z", "1": "a" } })
    );
}

#[tokio::test]
async fn crypto_edges() {
    let env = Env::new();
    check(
        &env,
        &[
            ("#crypto.random_bytes(16)", json!(16)),
            ("#crypto.random_string(24)", json!(24)),
            ("crypto.random_string(40):match('^[A-Za-z0-9]+$') ~= nil", json!(true)),
            ("#crypto.curve25519(string.rep('k', 32), '')", json!(32)),
            (
                "(function() local a, b = string.rep('a', 32), string.rep('b', 32) local pa, pb = crypto.curve25519(a, ''), crypto.curve25519(b, '') return crypto.curve25519(a, pb) == crypto.curve25519(b, pa) end)()",
                json!(true),
            ),
        ],
    )
    .await;
    check_err(
        &env,
        &[
            (
                "return crypto.random_bytes(70000)",
                "random_bytes: n must be <= 65536",
            ),
            (
                "return crypto.random_string(70000)",
                "random_string: n must be <= 65536",
            ),
            (
                "return crypto.curve25519('short', '')",
                "Secret key must be exactly 32 bytes",
            ),
            (
                "return crypto.curve25519(string.rep('k', 32), 'short')",
                "Peer public key must be exactly 32 bytes",
            ),
            ("return crypto.base64_decode('***')", "Invalid"),
            ("return crypto.base32_decode('!!!')", "Invalid base32"),
            ("return crypto.hex_decode('zz')", "Invalid"),
            (
                "return crypto.jwt_decode('not.a.jwt', 'secret')",
                "JWT decode error",
            ),
        ],
    )
    .await;
}
