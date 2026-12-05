//! What the CLI reads from the environment: `solidb-scripts.toml` loading
//! with its `.env` / `.env.test` overrides, and `SOLIDB_PASSWORD` for the
//! user commands. Environment variables are process-wide, so this file holds
//! a single test, alone in its own process.

#[path = "../src/mock_http.rs"]
#[allow(dead_code)]
mod mock_http;

use solidb_cli::scripts::config::{
    Config, CONFIG_FILE_NAME, ENV_API_KEY, ENV_DATABASE, ENV_HOST, ENV_PORT, ENV_SERVICE,
};
use std::path::Path;

const VARS: [&str; 5] = [ENV_API_KEY, ENV_HOST, ENV_PORT, ENV_DATABASE, ENV_SERVICE];

fn clear() {
    for v in VARS {
        std::env::remove_var(v);
    }
}

fn summary(c: &Config) -> (String, u16, String, String, String) {
    (
        c.host.clone(),
        c.port,
        c.database.clone(),
        c.service.clone(),
        c.auth_token.clone(),
    )
}

fn s(v: &str) -> String {
    v.to_string()
}

#[test]
fn env_files_override_the_saved_configuration() {
    clear();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();

    // No configuration: say how to make one.
    let err = Config::load(dir).unwrap_err().to_string();
    assert!(
        err.contains("Configuration file not found") && err.contains("solidb scripts init"),
        "{err}"
    );

    let mut saved = Config::new(s("saved-host"), 6800, s("saveddb"));
    saved.auth_token = s("saved-token");
    saved.save(dir).unwrap();
    assert!(dir.join(CONFIG_FILE_NAME).exists());
    let loaded = Config::load(dir).unwrap();
    assert_eq!(
        summary(&loaded),
        (
            s("saved-host"),
            6800,
            s("saveddb"),
            s("default"),
            s("saved-token")
        )
    );
    assert!(loaded.has_auth());
    assert_eq!(loaded.base_url(), "http://saved-host:6800");

    // `.env.test` wins for tests, every variable applied.
    std::fs::write(
        dir.join(".env.test"),
        "SOLIDB_HOST=test-host\nSOLIDB_PORT=7001\nSOLIDB_DATABASE=testdb\nSOLIDB_SERVICE=testsvc\nSOLIDB_API_KEY=sk_test\n",
    )
    .unwrap();
    std::fs::write(dir.join(".env"), "SOLIDB_HOST=env-host\nSOLIDB_PORT=7002\n").unwrap();
    let c = Config::load_for_test(dir).unwrap();
    assert_eq!(
        summary(&c),
        (
            s("test-host"),
            7001,
            s("testdb"),
            s("testsvc"),
            s("sk_test")
        )
    );
    assert_eq!(c.default_service(), "testsvc");
    clear();

    // Without `.env.test`, tests read `.env`; what it does not set stays.
    std::fs::remove_file(dir.join(".env.test")).unwrap();
    let c = Config::load_for_test(dir).unwrap();
    assert_eq!(
        summary(&c),
        (
            s("env-host"),
            7002,
            s("saveddb"),
            s("default"),
            s("saved-token")
        )
    );
    clear();

    // Empty values and a port that is no number override nothing.
    std::fs::write(
        dir.join(".env"),
        "SOLIDB_HOST=\nSOLIDB_PORT=not-a-port\nSOLIDB_DATABASE=\nSOLIDB_SERVICE=\nSOLIDB_API_KEY=\n",
    )
    .unwrap();
    let c = Config::load(dir).unwrap();
    assert_eq!(
        summary(&c),
        (
            s("saved-host"),
            6800,
            s("saveddb"),
            s("default"),
            s("saved-token")
        )
    );
    clear();

    // An absolute scripts directory is kept as it is; a relative one is
    // under the configuration's directory.
    let mut c = Config::new(s("h"), 1, s("d"));
    assert!(!c.has_auth());
    assert_eq!(c.scripts_dir(Path::new("/cfg")), Path::new("/cfg/."));
    c.scripts.directory = "/abs/scripts".into();
    assert_eq!(c.scripts_dir(Path::new("/cfg")), Path::new("/abs/scripts"));
    c.scripts.directory = "lua".into();
    assert_eq!(c.scripts_dir(Path::new("/cfg")), Path::new("/cfg/lua"));

    // A configuration that is no TOML is an error.
    std::fs::write(dir.join(CONFIG_FILE_NAME), "host = ").unwrap();
    assert!(Config::load(dir).is_err());

    password_from_the_environment();
}

fn password_from_the_environment() {
    use solidb_cli::password::{resolve_password, PASSWORD_ENV};
    use solidb_cli::user::{execute, exit_code, ConnectionArgs, UserArgs, UserCommand};

    // SOLIDB_PASSWORD comes after the flag and the file; empty, it is none.
    std::env::set_var(PASSWORD_ENV, "from-env");
    assert_eq!(
        resolve_password(None, None, None).unwrap().as_deref(),
        Some("from-env")
    );
    assert_eq!(
        resolve_password(Some("flag"), None, None)
            .unwrap()
            .as_deref(),
        Some("flag")
    );
    std::env::set_var(PASSWORD_ENV, "");
    assert_eq!(resolve_password(None, None, None).unwrap(), None);

    // A login with the environment's password says where it came from when
    // refused; accepted, its token is used.
    let mock = mock_http::Mock::start(|req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/auth/login") if req.json()["password"] == "right" => {
            (200, r#"{"token":"JWT"}"#.to_string())
        }
        ("POST", "/auth/login") => (400, r#"{"error":"Invalid credentials"}"#.to_string()),
        _ => (200, r#"{"users":[]}"#.to_string()),
    });
    let args = || UserArgs {
        connection: ConnectionArgs {
            server: mock.url.clone(),
            login_user: "admin".into(),
            password_file: None,
            api_key: None,
        },
        command: UserCommand::List { json: false },
    };
    std::env::set_var(PASSWORD_ENV, "wrong");
    let err = execute(args()).unwrap_err();
    assert_eq!(exit_code(&err), 5);
    assert!(
        format!("{err:#}").contains("with the password from SOLIDB_PASSWORD failed"),
        "{err:#}"
    );
    std::env::set_var(PASSWORD_ENV, "right");
    execute(args()).unwrap();
    let list = mock
        .requests()
        .into_iter()
        .find(|r| r.path == "/_api/auth/users")
        .unwrap();
    assert_eq!(list.headers["authorization"], "Bearer JWT");
    std::env::remove_var(PASSWORD_ENV);
}
