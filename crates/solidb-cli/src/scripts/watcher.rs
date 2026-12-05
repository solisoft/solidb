//! File watcher for auto-sync on file changes
//!
//! Uses the notify crate to watch for file system events and automatically
//! push changes to the server.

use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use super::client::ScriptClient;
use super::config::Config as ScriptConfig;
use super::mapper;

/// File watcher for Lua scripts
pub struct ScriptWatcher {
    watcher: RecommendedWatcher,
    receiver: Receiver<Result<Event, notify::Error>>,
    config: ScriptConfig,
    config_dir: PathBuf,
}

impl ScriptWatcher {
    /// Create a new script watcher
    pub fn new(config: ScriptConfig, config_dir: PathBuf) -> anyhow::Result<Self> {
        let (tx, rx) = channel();

        let watcher = RecommendedWatcher::new(
            move |res| {
                let _ = tx.send(res);
            },
            Config::default().with_poll_interval(Duration::from_millis(500)),
        )?;

        Ok(Self {
            watcher,
            receiver: rx,
            config,
            config_dir,
        })
    }

    /// Start watching a directory
    pub fn watch(&mut self, path: Option<&Path>) -> anyhow::Result<()> {
        let watch_path = path
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.config.scripts_dir(&self.config_dir));

        self.watcher.watch(&watch_path, RecursiveMode::Recursive)?;

        println!("Watching {} for changes...", watch_path.display());
        println!("Press Ctrl+C to stop.");
        println!();

        Ok(())
    }

    /// Process events in a loop
    pub fn run(&self) -> anyhow::Result<()> {
        let client = ScriptClient::new(
            &self.config.base_url(),
            if self.config.auth_token.is_empty() {
                None
            } else {
                Some(self.config.auth_token.clone())
            },
        );

        // Test connection first
        if let Err(e) = client.test_connection() {
            eprintln!("Warning: Could not connect to server: {}", e);
            eprintln!("Will retry on file changes...");
            eprintln!();
        }

        let scripts_dir = self.config.scripts_dir(&self.config_dir);

        loop {
            match self.receiver.recv() {
                Ok(Ok(event)) => {
                    self.handle_event(&client, &scripts_dir, event);
                }
                Ok(Err(e)) => {
                    eprintln!("Watch error: {}", e);
                }
                Err(e) => {
                    // Channel closed, exit
                    return Err(anyhow::anyhow!("Watch channel closed: {}", e));
                }
            }
        }
    }

    /// Handle a file system event
    fn handle_event(&self, client: &ScriptClient, scripts_dir: &Path, event: Event) {
        for path in &event.paths {
            // Only handle .lua files
            if path.extension().map(|e| e != "lua").unwrap_or(true) {
                continue;
            }

            // Skip ignored paths, judged inside the scripts directory: on
            // the absolute path, a project under any directory whose path
            // held `tests` (an ignore pattern) had every change ignored.
            if self
                .config
                .should_ignore(path.strip_prefix(scripts_dir).unwrap_or(path))
            {
                continue;
            }

            match event.kind {
                EventKind::Create(_) | EventKind::Modify(_) => {
                    self.handle_file_change(client, scripts_dir, path);
                }
                EventKind::Remove(_) => {
                    self.handle_file_remove(client, scripts_dir, path);
                }
                _ => {}
            }
        }
    }

    /// Handle a file creation or modification
    fn handle_file_change(&self, client: &ScriptClient, scripts_dir: &Path, path: &Path) {
        // Read the file
        let code = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("Error reading {}: {}", path.display(), e);
                return;
            }
        };

        // Skip empty files
        if code.trim().is_empty() {
            return;
        }

        // Parse metadata
        let meta = mapper::parse_script_meta(&code);
        let api_path = mapper::file_to_api_path(path, scripts_dir);

        // Try to find existing script
        match client.find_script_by_path(&self.config.database, &api_path) {
            Ok(Some(existing)) => {
                // Update existing script
                match client.update_script(
                    &self.config.database,
                    &existing.key,
                    &api_path,
                    &meta.methods,
                    &code,
                    meta.description.as_deref(),
                    meta.collection.as_deref(),
                    &self.config.default_service(),
                ) {
                    Ok(_) => {
                        println!(
                            "Updated: {} -> {} [{}]",
                            path.display(),
                            api_path,
                            meta.methods.join(", ")
                        );
                    }
                    Err(e) => {
                        eprintln!("Error updating {}: {}", path.display(), e);
                    }
                }
            }
            Ok(None) => {
                // Create new script
                match client.create_script(
                    &self.config.database,
                    &api_path,
                    &meta.methods,
                    &code,
                    meta.description.as_deref(),
                    meta.collection.as_deref(),
                    &self.config.default_service(),
                ) {
                    Ok(_) => {
                        println!(
                            "Created: {} -> {} [{}]",
                            path.display(),
                            api_path,
                            meta.methods.join(", ")
                        );
                    }
                    Err(e) => {
                        eprintln!("Error creating {}: {}", path.display(), e);
                    }
                }
            }
            Err(e) => {
                eprintln!("Error checking script {}: {}", path.display(), e);
            }
        }
    }

    /// Handle a file removal
    fn handle_file_remove(&self, client: &ScriptClient, scripts_dir: &Path, path: &Path) {
        let api_path = mapper::file_to_api_path(path, scripts_dir);

        match client.delete_script_by_path(&self.config.database, &api_path) {
            Ok(true) => {
                println!("Deleted: {} -> {}", path.display(), api_path);
            }
            Ok(false) => {
                // Script didn't exist on server, nothing to do
            }
            Err(e) => {
                eprintln!("Error deleting {}: {}", path.display(), e);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mock_http::{Mock, Req};
    use notify::event::{AccessKind, CreateKind, ModifyKind, RemoveKind};
    use serde_json::json;

    /// The script API of database `shop`, holding `users/:id` as `s1`.
    /// Database `bad` fails everything; `half` lists but refuses writes.
    pub(crate) fn script_api(req: &Req) -> (u16, String) {
        let p = req.path.as_str();
        if p.contains("/database/bad/") {
            return (500, "boom".into());
        }
        let writes = matches!(req.method.as_str(), "POST" | "PUT" | "DELETE");
        if p.contains("/database/half/") && writes {
            return (500, "refused".into());
        }
        let db = if p.contains("/database/half/") {
            "half"
        } else {
            "shop"
        };
        let script = |key: &str| {
            json!({"_key": key, "name": "users-id", "path": "users/:id", "methods": ["GET"],
                   "code": "return 1", "database": db, "created_at": "t", "updated_at": "t"})
        };
        let ok = |v: serde_json::Value| (200, v.to_string());
        match req.method.as_str() {
            "GET" if p.ends_with("/_api/health") => ok(json!({"status": "ok"})),
            "GET" if p.ends_with("/scripts") => ok(json!({"scripts": [
                {"id": "s1", "name": "users-id", "path": "/users/:id", "methods": ["GET"],
                 "database": db, "created_at": "t", "updated_at": "t"}
            ]})),
            "GET" if p.ends_with("/scripts/s1") => ok(script("s1")),
            "POST" if p.ends_with("/scripts") => {
                let body = req.json();
                ok(
                    json!({"id": "new", "name": body["name"], "path": body["path"],
                          "methods": body["methods"], "created_at": "t"}),
                )
            }
            "PUT" if p.ends_with("/scripts/s1") => ok(script("s1")),
            "DELETE" if p.ends_with("/scripts/s1") => ok(json!({})),
            _ => (404, "no route".into()),
        }
    }

    pub(crate) fn config_for(mock: &Mock, database: &str, dir: &Path) -> ScriptConfig {
        let addr = mock.url.trim_start_matches("http://");
        let (host, port) = addr.split_once(':').unwrap();
        let mut config = ScriptConfig::new(host.into(), port.parse().unwrap(), database.into());
        config.auth_token = "tok".into();
        config.scripts.directory = dir.to_path_buf();
        config
    }

    fn event(kind: EventKind, paths: &[&Path]) -> Event {
        paths
            .iter()
            .fold(Event::new(kind), |e, p| e.add_path(p.to_path_buf()))
    }

    fn methods(mock: &Mock) -> Vec<String> {
        mock.requests()
            .iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect()
    }

    #[test]
    fn changes_create_update_and_delete_scripts() {
        let mock = Mock::start(script_api);
        // A scripts directory under one named `tests`, which is an ignore
        // pattern: only paths inside the scripts directory are judged.
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("tests").join("app");
        std::fs::create_dir_all(dir.join("users")).unwrap();
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        let users = dir.join("users/_id.lua");
        std::fs::write(&users, "return 1").unwrap();
        let hello = dir.join("hello.lua");
        std::fs::write(
            &hello,
            "-- @methods get, post\n-- @description Hi\n-- @collection greetings\nreturn 'hi'",
        )
        .unwrap();
        let notes = dir.join("notes.txt");
        std::fs::write(&notes, "x").unwrap();
        let spec = dir.join("tests/x.lua");
        std::fs::write(&spec, "return 1").unwrap();
        let empty = dir.join("empty.lua");
        std::fs::write(&empty, "  \n").unwrap();
        let missing = dir.join("missing.lua");

        let config = config_for(&mock, "shop", &dir);
        let w = ScriptWatcher::new(config.clone(), dir.clone()).unwrap();
        let client = ScriptClient::new(&config.base_url(), Some("tok".into()));

        // Neither a non-Lua file, an ignored one, an empty one, an unreadable
        // one, nor an access sends anything.
        w.handle_event(
            &client,
            &dir,
            event(
                EventKind::Create(CreateKind::File),
                &[&notes, &spec, &empty],
            ),
        );
        w.handle_event(
            &client,
            &dir,
            event(EventKind::Modify(ModifyKind::Any), &[&missing]),
        );
        w.handle_event(
            &client,
            &dir,
            event(EventKind::Access(AccessKind::Any), &[&hello]),
        );
        assert!(mock.requests().is_empty(), "{:?}", methods(&mock));

        // A new file is created, with its header's metadata.
        w.handle_event(
            &client,
            &dir,
            event(EventKind::Create(CreateKind::File), &[&hello]),
        );
        let reqs = mock.requests();
        assert_eq!(
            methods(&mock),
            [
                "GET /_api/database/shop/scripts",
                "POST /_api/database/shop/scripts"
            ]
        );
        let body = reqs[1].json();
        assert_eq!(body["path"], "hello");
        assert_eq!(body["name"], "hello");
        assert_eq!(body["methods"], json!(["GET", "POST"]));
        assert_eq!(body["description"], "Hi");
        assert_eq!(body["collection"], "greetings");
        assert_eq!(body["service"], "default");
        assert_eq!(reqs[1].headers["authorization"], "Bearer tok");

        // A known one is updated in place.
        w.handle_event(
            &client,
            &dir,
            event(EventKind::Modify(ModifyKind::Any), &[&users]),
        );
        let put = mock
            .requests()
            .into_iter()
            .find(|r| r.method == "PUT")
            .unwrap();
        assert_eq!(put.path, "/_api/database/shop/scripts/s1");
        assert_eq!(put.json()["path"], "users/:id");
        assert_eq!(put.json()["code"], "return 1");

        // Removing it deletes it; removing an unknown one deletes nothing.
        w.handle_event(
            &client,
            &dir,
            event(EventKind::Remove(RemoveKind::File), &[&users, &hello]),
        );
        assert_eq!(mock.hits("DELETE", "/_api/database/shop/scripts/s1"), 1);
        assert_eq!(
            mock.requests()
                .iter()
                .filter(|r| r.method == "DELETE")
                .count(),
            1
        );
    }

    #[test]
    fn server_errors_send_nothing_further() {
        let mock = Mock::start(script_api);
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let users = dir.join("users/_id.lua");
        std::fs::create_dir_all(users.parent().unwrap()).unwrap();
        std::fs::write(&users, "return 1").unwrap();
        let hello = dir.join("hello.lua");
        std::fs::write(&hello, "return 2").unwrap();

        // The listing fails: nothing is created, updated or deleted.
        let config = config_for(&mock, "bad", dir);
        let w = ScriptWatcher::new(config.clone(), dir.to_path_buf()).unwrap();
        let client = ScriptClient::new(&config.base_url(), None);
        w.handle_event(
            &client,
            dir,
            event(EventKind::Create(CreateKind::Any), &[&hello]),
        );
        w.handle_event(
            &client,
            dir,
            event(EventKind::Remove(RemoveKind::Any), &[&users]),
        );
        assert!(mock.requests().iter().all(|r| r.method == "GET"));

        // Writes refused: each is tried once, and nothing follows.
        let config = config_for(&mock, "half", dir);
        let w = ScriptWatcher::new(config.clone(), dir.to_path_buf()).unwrap();
        w.handle_event(
            &client,
            dir,
            event(EventKind::Create(CreateKind::Any), &[&hello, &users]),
        );
        w.handle_event(
            &client,
            dir,
            event(EventKind::Remove(RemoveKind::Any), &[&users]),
        );
        assert_eq!(mock.hits("POST", "/_api/database/half/scripts"), 1);
        assert_eq!(mock.hits("PUT", "/_api/database/half/scripts/s1"), 1);
        assert_eq!(mock.hits("DELETE", "/_api/database/half/scripts/s1"), 1);
    }

    #[test]
    fn watching_a_missing_directory_fails() {
        let mock = Mock::start(script_api);
        let dir = tempfile::tempdir().unwrap();
        let config = config_for(&mock, "shop", dir.path());
        let mut w = ScriptWatcher::new(config, dir.path().to_path_buf()).unwrap();
        assert!(w.watch(Some(&dir.path().join("nope"))).is_err());
        w.watch(None).unwrap();
    }

    /// The loop end to end: a file written in the watched directory is
    /// pushed. (The loop never returns; its thread ends with the tests.)
    #[test]
    fn a_file_written_while_watching_is_pushed() {
        let mock = Mock::start(script_api);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let mut config = config_for(&mock, "shop", &path);
        config.auth_token = String::new();
        config.scripts.directory = ".".into();
        let mut w = ScriptWatcher::new(config, path.clone()).unwrap();
        w.watch(None).unwrap();
        std::thread::spawn(move || w.run());
        // Wait for the connection test, so the watch is up.
        let began = std::time::Instant::now();
        while mock.hits("GET", "/_api/health") == 0 {
            assert!(began.elapsed() < Duration::from_secs(10), "no health check");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::write(path.join("ping.lua"), "return 'pong'").unwrap();
        while mock.hits("POST", "/_api/database/shop/scripts") == 0 {
            assert!(
                began.elapsed() < Duration::from_secs(20),
                "{:?}",
                methods(&mock)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let post = mock
            .requests()
            .into_iter()
            .find(|r| r.method == "POST")
            .unwrap();
        assert_eq!(post.json()["path"], "ping");
        assert!(!post.headers.contains_key("authorization"));
    }
}
