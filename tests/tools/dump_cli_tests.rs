//! `solidb-dump` and `solidb-restore` options against a real server: where
//! the password comes from, what a refused login or an unreachable server
//! does to the exit status, `-c` on its three kinds of target,
//! `--all-databases`, output to stdout.

use crate::support::{free_port, records, run, text, Server, PASSWORD};
use serde_json::json;
use std::process::Output;
use tempfile::TempDir;

const DUMP: &str = env!("CARGO_BIN_EXE_solidb-dump");
const RESTORE: &str = env!("CARGO_BIN_EXE_solidb-restore");

fn dump(port: u16, args: &[&str], env: &[(&str, &str)]) -> Output {
    let port = port.to_string();
    let mut all = vec!["-H", "127.0.0.1", "-P", &port];
    all.extend_from_slice(args);
    run(DUMP, &all, "", env)
}

fn fails_with(o: &Output, want: &str) {
    let (_, err) = text(o);
    assert!(!o.status.success(), "succeeded; stderr: {err}");
    assert!(err.contains(want), "no '{want}' in: {err}");
}

#[test]
fn dump_options_and_refusals() {
    let tmp = TempDir::new().unwrap();
    let s = Server::start(&tmp.path().join("srv"), false);
    s.call("POST", "/_api/database", Some(json!({"name": "app"})));
    s.call(
        "POST",
        "/_api/database/app/collection",
        Some(json!({"name": "docs"})),
    );
    s.query(
        "app",
        "FOR i IN 1..3 INSERT {_key: CONCAT('d', i), i: i} INTO docs",
    );
    s.call(
        "POST",
        "/_api/database/app/columnar",
        Some(json!({"name": "cols", "columns": [{"name": "x", "type": "int64"}]})),
    );
    s.call(
        "POST",
        "/_api/database/app/columnar/cols/insert",
        Some(json!({"rows": [{"x": 1}, {"x": 2}]})),
    );
    let pw_env = [("SOLIDB_PASSWORD", PASSWORD)];

    // SOLIDB_PASSWORD, one collection, to stdout.
    let o = dump(s.port, &["-d", "app", "-c", "docs", "-u", "admin"], &pw_env);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("Authenticating as user: admin"), "{err}");
    let recs = records(out.as_bytes());
    assert_eq!(recs[0]["_type"], "collection");
    let mut keys: Vec<_> = recs
        .iter()
        .filter(|r| r["_type"] == "document")
        .map(|r| r["doc"]["_key"].as_str().unwrap().to_string())
        .collect();
    keys.sort();
    assert_eq!(keys, ["d1", "d2", "d3"]);

    // --password-file (its trailing newline ignored); -c on a columnar
    // collection goes through the columnar API.
    let pw_file = tmp.path().join("pw");
    std::fs::write(&pw_file, format!("{PASSWORD}\n")).unwrap();
    let o = dump(
        s.port,
        &[
            "-d",
            "app",
            "-c",
            "cols",
            "-u",
            "admin",
            "--password-file",
            pw_file.to_str().unwrap(),
        ],
        &[],
    );
    let (out, err) = text(&o);
    assert!(o.status.success(), "{err}");
    let recs = records(out.as_bytes());
    assert_eq!(recs[0]["_type"], "columnar");
    assert_eq!(
        recs.iter().filter(|r| r["_type"] == "columnar_row").count(),
        2
    );

    // -p on the command line works, with a warning.
    let o = dump(
        s.port,
        &["-d", "app", "-c", "docs", "-u", "admin", "-p", PASSWORD],
        &[],
    );
    let (_, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("visible to other users"), "{err}");

    // --pretty is accepted, ignored, and makes the run a warning.
    let o = dump(
        s.port,
        &["-d", "app", "-c", "docs", "-u", "admin", "--pretty"],
        &pw_env,
    );
    fails_with(&o, "--pretty is ignored");
    fails_with(&o, "Dump finished with 1 warning(s)");

    // --all-databases: every readable database (the server does not list
    // the credential collections).
    let out_file = tmp.path().join("all.jsonl");
    let o = dump(
        s.port,
        &[
            "--all-databases",
            "-u",
            "admin",
            "-o",
            out_file.to_str().unwrap(),
        ],
        &pw_env,
    );
    let (_, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("database(s):"), "{err}");
    assert!(err.contains("Dump written to"), "{err}");
    let recs = records(&std::fs::read(&out_file).unwrap());
    let dbs: std::collections::BTreeSet<_> = recs
        .iter()
        .filter_map(|r| r["_database"].as_str().map(String::from))
        .collect();
    assert!(dbs.contains("app") && dbs.contains("_system"), "{dbs:?}");
    assert!(!recs.iter().any(|r| r["_collection"] == "_admins"));

    // Refusals.
    fails_with(
        &dump(
            s.port,
            &["-d", "app", "-c", "_admins", "-u", "admin"],
            &pw_env,
        ),
        "stores credentials and is not exported",
    );
    fails_with(
        &dump(
            s.port,
            &["-d", "app", "-c", "nothing", "-u", "admin"],
            &pw_env,
        ),
        "Collection 'nothing' not found",
    );
    fails_with(
        &dump(
            s.port,
            &["-d", "app", "-u", "admin", "-p", "wrong-password"],
            &[],
        ),
        "Authentication failed",
    );
    fails_with(
        &dump(s.port, &["-d", "app"], &[]),
        "Failed to list collections: 401",
    );
    fails_with(
        &dump(s.port, &["--all-databases"], &[]),
        "Failed to list databases: 401",
    );
    fails_with(
        &dump(s.port, &["-d", "app", "-u", "admin"], &[]),
        "-u/--user needs a password",
    );
    fails_with(
        &dump(s.port, &["-d", "app", "-p", "x"], &[]),
        "-u/--user is required when a password is given",
    );
    fails_with(
        &dump(s.port, &["-d", "app", "--scheme", "ftp"], &[]),
        "Invalid --scheme 'ftp'",
    );
    fails_with(
        &dump(
            s.port,
            &[
                "-d",
                "app",
                "-u",
                "admin",
                "--password-file",
                "/nonexistent/pw",
            ],
            &[],
        ),
        "Cannot read password file",
    );
    let o = dump(s.port, &["-c", "docs"], &[]);
    assert!(!o.status.success(), "no -d and no --all-databases");

    // Restore's own refusals, before it reads anything.
    let port = s.port.to_string();
    let input = tmp.path().join("in.jsonl");
    std::fs::write(&input, "{}\n").unwrap();
    let input = input.to_str().unwrap();
    for (args, env, want) in [
        (
            vec!["--scheme", "gopher", "-i", input],
            vec![],
            "Invalid --scheme 'gopher'",
        ),
        (
            vec!["-p", "x", "-i", input],
            vec![],
            "-u/--user is required",
        ),
        (
            vec!["-u", "admin", "-i", input],
            vec![],
            "-u/--user needs a password",
        ),
        (
            vec!["-u", "admin", "-p", "wrong", "-i", input],
            vec![],
            "Authentication failed",
        ),
        (
            vec!["-u", "admin", "-i", "/nonexistent/dump.jsonl"],
            pw_env.to_vec(),
            "No such file",
        ),
    ] {
        let mut all = vec!["-H", "127.0.0.1", "-P", port.as_str()];
        all.extend(args);
        fails_with(&run(RESTORE, &all, "", &env), want);
    }
    drop(s);

    // Nothing listening.
    let closed = free_port();
    let o = dump(closed, &["-d", "app"], &[]);
    assert!(!o.status.success());
    let o = run(
        RESTORE,
        &[
            "-H",
            "127.0.0.1",
            "-P",
            &closed.to_string(),
            "-d",
            "x",
            "-c",
            "y",
            "-i",
            input,
        ],
        "",
        &[],
    );
    assert!(!o.status.success());
}
