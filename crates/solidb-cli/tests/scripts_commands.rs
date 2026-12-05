//! `solidb scripts …` commands run in-process (`scripts::execute`) against a
//! mock script API that keeps what it is sent: what each command leaves on
//! the server and in the scripts directory. The commands work in the current
//! directory and read environment variables, both process-wide: this file
//! holds a single test, alone in its own process.

#[path = "../src/mock_http.rs"]
#[allow(dead_code)]
mod mock_http;

use mock_http::{Mock, Req};
use serde_json::{json, Value};
use solidb_cli::scripts::config::{
    Config, ENV_API_KEY, ENV_DATABASE, ENV_HOST, ENV_PORT, ENV_SERVICE,
};
use solidb_cli::scripts::{execute, ScriptsArgs, ScriptsCommand};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Store {
    /// id → script document
    scripts: BTreeMap<String, Value>,
    services: Vec<String>,
    next: u32,
}

fn api(store: Arc<Mutex<Store>>) -> impl Fn(&Req) -> (u16, String) + Send + Sync + 'static {
    move |req| {
        let mut st = store.lock().unwrap();
        let ok = |v: Value| (200, v.to_string());
        let p = req.path.clone();
        let base = "/_api/database/app";
        match (req.method.as_str(), p.as_str()) {
            ("GET", "/_api/health") => ok(json!({"status": "ok"})),
            ("POST", "/auth/login") => {
                if req.json()["password"] == "pw" {
                    ok(json!({"token": "TOKEN"}))
                } else {
                    (400, "bad".into())
                }
            }
            ("POST", p) if p == format!("{base}/services") => {
                st.services
                    .push(req.json()["key"].as_str().unwrap().to_string());
                ok(json!({}))
            }
            ("GET", p) if p.starts_with(&format!("{base}/services/")) => {
                let key = p.rsplit('/').next().unwrap();
                if st.services.iter().any(|s| s == key) {
                    ok(json!({}))
                } else {
                    (404, String::new())
                }
            }
            ("GET", p) if p == format!("{base}/scripts") => {
                let list: Vec<Value> = st
                    .scripts
                    .iter()
                    .map(|(id, s)| {
                        json!({"id": id, "name": s["name"], "path": s["path"], "methods": s["methods"],
                               "description": s["description"], "database": "app",
                               "created_at": "t", "updated_at": "t"})
                    })
                    .collect();
                ok(json!({ "scripts": list }))
            }
            ("POST", p) if p == format!("{base}/scripts") => {
                st.next += 1;
                let id = format!("id{}", st.next);
                let mut doc = req.json();
                doc["_key"] = json!(id);
                st.scripts.insert(id.clone(), doc.clone());
                ok(json!({"id": id, "name": doc["name"], "path": doc["path"],
                          "methods": doc["methods"], "created_at": "t"}))
            }
            (m, p) if p.starts_with(&format!("{base}/scripts/")) => {
                let id = p.rsplit('/').next().unwrap().to_string();
                if !st.scripts.contains_key(&id) || id == "broken" {
                    return (404, "no such script".into());
                }
                match m {
                    "GET" => {
                        let mut s = st.scripts[&id].clone();
                        s["database"] = json!("app");
                        s["created_at"] = json!("t");
                        s["updated_at"] = json!("t");
                        ok(s)
                    }
                    "PUT" => {
                        let mut doc = req.json();
                        doc["_key"] = json!(id);
                        doc["database"] = json!("app");
                        doc["created_at"] = json!("t");
                        doc["updated_at"] = json!("t");
                        st.scripts.insert(id, doc.clone());
                        ok(doc)
                    }
                    "DELETE" => {
                        st.scripts.remove(&id);
                        ok(json!({}))
                    }
                    _ => (405, String::new()),
                }
            }
            _ => (404, "no route".into()),
        }
    }
}

fn run(command: ScriptsCommand) -> anyhow::Result<()> {
    execute(ScriptsArgs { command })
}

/// The stored scripts as `path → code`.
fn stored(store: &Arc<Mutex<Store>>) -> BTreeMap<String, String> {
    store
        .lock()
        .unwrap()
        .scripts
        .values()
        .map(|s| {
            (
                s["path"].as_str().unwrap().to_string(),
                s["code"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn write(dir: &Path, rel: &str, code: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, code).unwrap();
}

#[test]
fn scripts_commands_sync_a_directory_with_the_server() {
    // Only the directory's configuration counts (a test host may set these).
    for var in [ENV_API_KEY, ENV_HOST, ENV_PORT, ENV_DATABASE, ENV_SERVICE] {
        std::env::remove_var(var);
    }
    let store = Arc::new(Mutex::new(Store::default()));
    let mock = Mock::start(api(Arc::clone(&store)));
    let (host, port) = mock
        .url
        .trim_start_matches("http://")
        .split_once(':')
        .unwrap();
    let port: u16 = port.parse().unwrap();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("proj");
    std::fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();

    // Every command but init needs a configuration.
    for command in [
        ScriptsCommand::List,
        ScriptsCommand::Logout,
        ScriptsCommand::Push { path: None },
        ScriptsCommand::Diff { path: None },
        ScriptsCommand::Delete { path: "x".into() },
    ] {
        let err = run(command).unwrap_err().to_string();
        assert!(err.contains("Configuration file not found"), "{err}");
    }

    // init writes it, once.
    let init = || ScriptsCommand::Init {
        host: host.into(),
        port,
        db: "app".into(),
        auth_token: None,
    };
    run(init()).unwrap();
    let err = run(init()).unwrap_err().to_string();
    assert!(err.contains("Configuration file already exists"), "{err}");
    let config = Config::load(&dir).unwrap();
    assert_eq!((config.database.as_str(), config.port), ("app", port));
    assert!(config.auth_token.is_empty());

    // login keeps the token; logout drops it; logging out twice is fine.
    run(ScriptsCommand::Logout).unwrap();
    for (user, pass, want) in [
        ("", "pw", "Username cannot be empty"),
        ("admin", "", "Password cannot be empty"),
        ("admin", "nope", "Invalid credentials"),
    ] {
        let err = run(ScriptsCommand::Login {
            username: Some(user.into()),
            password: Some(pass.into()),
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains(want), "{user}/{pass}: {err}");
    }
    assert!(Config::load(&dir).unwrap().auth_token.is_empty());
    run(ScriptsCommand::Login {
        username: Some("admin".into()),
        password: Some("pw".into()),
    })
    .unwrap();
    assert_eq!(Config::load(&dir).unwrap().auth_token, "TOKEN");
    run(ScriptsCommand::Logout).unwrap();
    assert!(Config::load(&dir).unwrap().auth_token.is_empty());
    run(ScriptsCommand::Login {
        username: Some("admin".into()),
        password: Some("pw".into()),
    })
    .unwrap();

    // Nothing to push yet.
    run(ScriptsCommand::Push { path: None }).unwrap();
    assert!(stored(&store).is_empty());
    assert!(store.lock().unwrap().services.is_empty());

    // Push: the service is created, the Lua files below the directory are
    // created, `tests/` and other files are not.
    write(
        &dir,
        "hello.lua",
        "-- @methods GET, POST\n-- @description Hello\nreturn 'hi'\n",
    );
    write(&dir, "users/_id.lua", "return 'user'\n");
    write(&dir, "tests/spec.lua", "describe('x', function() end)\n");
    write(&dir, "notes.txt", "not lua");
    run(ScriptsCommand::Push { path: None }).unwrap();
    assert_eq!(store.lock().unwrap().services, ["default"]);
    let s = stored(&store);
    assert_eq!(s.keys().collect::<Vec<_>>(), ["hello", "users/:id"]);
    assert_eq!(s["users/:id"], "return 'user'\n");
    let hello = store
        .lock()
        .unwrap()
        .scripts
        .values()
        .find(|v| v["path"] == "hello")
        .cloned()
        .unwrap();
    assert_eq!(hello["methods"], json!(["GET", "POST"]));
    assert_eq!(hello["description"], "Hello");
    assert_eq!(hello["service"], "default");

    // Push one file, by relative then absolute path: updated in place.
    write(&dir, "hello.lua", "-- @methods GET\nreturn 'hi again'\n");
    run(ScriptsCommand::Push {
        path: Some("hello.lua".into()),
    })
    .unwrap();
    write(&dir, "users/_id.lua", "return 'user v2'\n");
    run(ScriptsCommand::Push {
        path: Some(dir.join("users/_id.lua")),
    })
    .unwrap();
    let s = stored(&store);
    assert_eq!(s.len(), 2);
    assert_eq!(s["hello"], "-- @methods GET\nreturn 'hi again'\n");
    assert_eq!(s["users/:id"], "return 'user v2'\n");
    // A file that is no Lua pushes nothing.
    run(ScriptsCommand::Push {
        path: Some("notes.txt".into()),
    })
    .unwrap();

    run(ScriptsCommand::List).unwrap();
    // In sync: no difference (output only), and diff changes nothing.
    run(ScriptsCommand::Diff { path: None }).unwrap();
    // Differences: a local change, a local-only file, a server-only script.
    write(&dir, "users/_id.lua", "return 'local edit'\n");
    write(&dir, "fresh.lua", "return 'new'\n");
    {
        let mut st = store.lock().unwrap();
        st.scripts.insert(
            "orphan".into(),
            json!({"_key": "orphan", "name": "orphan", "path": "orphan", "methods": ["GET", "WS"],
                   "code": "return 'server only'", "description": "Only here", "collection": "logs"}),
        );
    }
    run(ScriptsCommand::Diff { path: None }).unwrap();
    run(ScriptsCommand::Diff {
        path: Some("users".into()),
    })
    .unwrap();
    run(ScriptsCommand::Diff {
        path: Some(dir.join("fresh.lua")),
    })
    .unwrap();
    assert_eq!(stored(&store).len(), 3, "diff changed the server");

    // Pull: the server-only script is written with a header; the local
    // edit is a conflict and kept; an unchanged file is left.
    run(ScriptsCommand::Pull {
        path: None,
        force: false,
    })
    .unwrap();
    let orphan = std::fs::read_to_string(dir.join("orphan.lua")).unwrap();
    assert_eq!(
        orphan,
        "-- @methods GET, WS\n-- @description Only here\n-- @collection logs\n\nreturn 'server only'"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("users/_id.lua")).unwrap(),
        "return 'local edit'\n"
    );
    // A prefix matching nothing pulls nothing; with --force the conflict
    // is overwritten by the server's code, with a header.
    run(ScriptsCommand::Pull {
        path: Some("/nothing".into()),
        force: false,
    })
    .unwrap();
    run(ScriptsCommand::Pull {
        path: Some("/users".into()),
        force: true,
    })
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("users/_id.lua")).unwrap(),
        "-- @methods GET\n\nreturn 'user v2'\n"
    );
    // A script whose code cannot be fetched is counted, the rest pulled.
    {
        let mut st = store.lock().unwrap();
        st.scripts.insert(
            "broken".into(),
            json!({"_key": "broken", "name": "b", "path": "broken", "methods": ["GET"], "code": ""}),
        );
    }
    std::fs::remove_file(dir.join("orphan.lua")).unwrap();
    run(ScriptsCommand::Pull {
        path: None,
        force: false,
    })
    .unwrap();
    assert!(dir.join("orphan.lua").exists());
    assert!(!dir.join("broken.lua").exists());

    // Delete by API path; an unknown path deletes nothing.
    run(ScriptsCommand::Delete {
        path: "/hello".into(),
    })
    .unwrap();
    run(ScriptsCommand::Delete {
        path: "missing/path".into(),
    })
    .unwrap();
    let s = stored(&store);
    assert!(!s.contains_key("hello"));
    assert_eq!(s.len(), 3);

    // An API key from the environment wins over the saved token.
    std::env::set_var(ENV_API_KEY, "sk_env");
    let before = mock.requests().len();
    run(ScriptsCommand::List).unwrap();
    let list = &mock.requests()[before..];
    assert!(list
        .iter()
        .filter(|r| r.path.ends_with("/scripts"))
        .all(|r| r.headers["authorization"] == "Bearer sk_env"));
    run(ScriptsCommand::Login {
        username: Some("admin".into()),
        password: Some("pw".into()),
    })
    .unwrap();
    std::env::remove_var(ENV_API_KEY);

    // Without any credential the commands still run, unauthenticated.
    let mut config = Config::load(&dir).unwrap();
    config.auth_token = String::new();
    config.save(&dir).unwrap();
    let before = mock.requests().len();
    run(ScriptsCommand::List).unwrap();
    assert!(mock.requests()[before..]
        .iter()
        .all(|r| !r.headers.contains_key("authorization")));

    // An empty server lists nothing.
    store.lock().unwrap().scripts.clear();
    run(ScriptsCommand::List).unwrap();
    run(ScriptsCommand::Pull {
        path: None,
        force: false,
    })
    .unwrap();

    // `test` runs Lua: without the feature it says so.
    let test = run(ScriptsCommand::Test {
        file: None,
        verbose: false,
        filter: None,
    });
    if cfg!(feature = "lua") {
        test.unwrap();
    } else {
        let err = test.unwrap_err().to_string();
        assert!(err.contains("built without Lua"), "{err}");
    }

    // init with a token, in another directory.
    let other = root.path().join("other");
    std::fs::create_dir(&other).unwrap();
    std::env::set_current_dir(&other).unwrap();
    run(ScriptsCommand::Init {
        host: "127.0.0.1".into(),
        port: 1,
        db: "d".into(),
        auth_token: Some("tok2".into()),
    })
    .unwrap();
    assert_eq!(Config::load(&other).unwrap().auth_token, "tok2");
    // A server that cannot be reached fails before anything is done.
    assert!(run(ScriptsCommand::List).is_err());
    std::env::set_current_dir(root.path()).unwrap();
}
