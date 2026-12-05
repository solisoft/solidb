//! The Lua REPL (`ScriptEngine::execute_repl`): captured `print` and
//! `solidb.log` output, session variables carried between evals (collection
//! handles included), functions replayed from history, the time budget, and
//! errors.

use crate::support::{admin, Env, DB};
use serde_json::{json, Value};
use solidb::scripting::ScriptUser;
use std::collections::HashMap;

struct Eval {
    result: Result<Value, String>,
    vars: HashMap<String, Value>,
    output: Vec<String>,
}

async fn eval(
    env: &Env,
    code: &str,
    vars: &HashMap<String, Value>,
    history: &[&str],
    timeout_ms: u64,
) -> Eval {
    let history: Vec<String> = history.iter().map(|s| s.to_string()).collect();
    let mut output = vec!["earlier line".to_string()];
    let r = env
        .plain
        .execute_repl(code, DB, admin(), vars, &history, &mut output, timeout_ms)
        .await;
    match r {
        Ok((v, vars)) => Eval {
            result: Ok(v),
            vars,
            output,
        },
        Err(e) => Eval {
            result: Err(format!("{e:?}")),
            vars: HashMap::new(),
            output,
        },
    }
}

#[tokio::test]
async fn print_and_log_are_captured() {
    let env = Env::new();
    let e = eval(
        &env,
        r#"
        print(nil, true, 1, 1.5, "s", { 1, 2 }, { a = 1 }, {}, print)
        solidb.log(nil)
        solidb.log(false)
        solidb.log(3)
        solidb.log(2.5)
        solidb.log("text")
        solidb.log({ x = { 1, 2 } })
        solidb.log(print)
        return { 1, 2, 3 }
        "#,
        &HashMap::new(),
        &[],
        5_000,
    )
    .await;
    assert_eq!(e.result, Ok(json!([1, 2, 3])));
    assert_eq!(
        e.output,
        vec![
            "earlier line",
            "nil\ttrue\t1\t1.5\ts\t[1,2]\t{\"a\":1}\t{}\t[unsupported type]",
            "nil",
            "false",
            "3",
            "2.5",
            "text",
            "{\"x\":[1,2]}",
            "[unsupported type]",
        ]
    );
}

#[tokio::test]
async fn variables_and_collection_handles_persist() {
    let env = Env::new();
    let db = env.storage.get_database(DB).unwrap();
    db.create_collection("people".to_string(), None).unwrap();
    db.get_collection("people")
        .unwrap()
        .insert(json!({ "_key": "a" }))
        .unwrap();

    let mut vars = HashMap::new();
    vars.insert("count".to_string(), json!(5));
    vars.insert("cfg".to_string(), json!({ "deep": { "list": [1, 2] } }));
    let e = eval(
        &env,
        r#"
        count = count + 1
        name = "repl"
        nested = { cfg.deep.list[2], f = 1.25 }
        users = db:collection("people")
        helper = function() return 1 end
        return count
        "#,
        &vars,
        &[],
        0,
    )
    .await;
    assert_eq!(e.result, Ok(json!(6)));
    assert_eq!(e.vars["count"], json!(6));
    assert_eq!(e.vars["name"], json!("repl"));
    assert_eq!(e.vars["nested"], json!({ "1": 2, "f": 1.25 }));
    assert_eq!(e.vars["cfg"], json!({ "deep": { "list": [1, 2] } }));
    assert_eq!(
        e.vars["users"],
        json!({ "_solidb_handle": true, "_db": DB, "_name": "people" })
    );
    // Functions are not carried as variables (they are replayed from history).
    assert!(!e.vars.contains_key("helper"));
    assert!(!e.vars.contains_key("solidb"));

    // The saved handle is a working collection handle in the next eval.
    let e2 = eval(&env, "return users:count()", &e.vars, &[], 5_000).await;
    assert_eq!(e2.result, Ok(json!(1)));
    // A handle record without a name is injected as a plain table.
    let mut odd = HashMap::new();
    odd.insert("h".to_string(), json!({ "_solidb_handle": true }));
    let e3 = eval(&env, "return h._solidb_handle", &odd, &[], 5_000).await;
    assert_eq!(e3.result, Ok(json!(true)));
}

#[tokio::test]
async fn functions_are_replayed_from_history_without_side_effects() {
    let env = Env::new();
    let db = env.storage.get_database(DB).unwrap();
    db.create_collection("log".to_string(), None).unwrap();
    let history = [
        "function double(x) return x * 2 end",
        // The insert must not run again on replay: `db` is not there.
        "function triple(x) return x * 3 end db:collection('log'):insert({ replayed = true })",
        "local n = 1 -- no function here",
        "string = 'shadow' function quad(x) return x * 4 end",
    ];
    let e = eval(
        &env,
        "return { double(21), triple(2), quad(1) }",
        &HashMap::new(),
        &history,
        5_000,
    )
    .await;
    assert_eq!(e.result, Ok(json!([42, 6, 4])));
    assert_eq!(db.get_collection("log").unwrap().count(), 0);
}

#[tokio::test]
async fn errors_and_the_time_budget() {
    let env = Env::new();
    let e = eval(&env, "error('repl failure')", &HashMap::new(), &[], 5_000).await;
    let err = e.result.unwrap_err();
    assert!(err.contains("repl failure"), "{err}");
    // Output captured before the error is still handed back.
    let e = eval(
        &env,
        "print('first') error('then fail')",
        &HashMap::new(),
        &[],
        5_000,
    )
    .await;
    assert!(e.result.is_err());
    assert_eq!(e.output, vec!["earlier line", "first"]);

    let started = std::time::Instant::now();
    let e = eval(&env, "while true do end", &HashMap::new(), &[], 300).await;
    let err = e.result.unwrap_err();
    assert!(err.contains("execution time limit"), "{err}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));

    // An anonymous REPL user is refused the admin-only env table.
    let mut out = Vec::new();
    let (v, _) = env
        .plain
        .execute_repl(
            "return solidb.env.ANY == nil",
            DB,
            ScriptUser::anonymous(),
            &HashMap::new(),
            &[],
            &mut out,
            1_000,
        )
        .await
        .unwrap();
    assert_eq!(v, json!(true));
}
