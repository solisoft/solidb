//! The TUI against a running server, drawn on a test terminal (card #1187):
//! the views it shows, a query typed and run, the help overlay, quitting.

use serde_json::json;
use solidb::cli::tui::app::{on_key, render_text, tick, App, CurrentView};
use solidb::cli::tui::{KeyCode, KeyModifiers, TuiArgs};
use solidb::scripting::ScriptStats;
use solidb::server::routes::create_router;
use solidb::storage::StorageEngine;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;

fn press(app: &mut App, code: KeyCode) -> bool {
    on_key(app, code, KeyModifiers::NONE)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tui_shows_the_server_and_runs_a_query() {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    let db = engine.get_database("_system").unwrap();
    db.create_collection("books".to_string(), None).unwrap();
    let books = db.get_collection("books").unwrap();
    books
        .insert(json!({"_key": "b1", "title": "Dune"}))
        .unwrap();
    let router = create_router(
        engine.clone(),
        None,
        None,
        None,
        None,
        Arc::new(ScriptStats::default()),
        None,
        None,
        0,
    );
    let token = crate::common::seed_user_token(&engine, "operator", &["admin"]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router.into_make_service()).await;
    });

    tokio::task::spawn_blocking(move || {
        // A wrong credential is refused before anything is drawn.
        let refused = App::new(&TuiArgs {
            server: server.clone(),
            database: "_system".to_string(),
            api_key: Some("not-a-token".to_string()),
        });
        assert!(refused.is_err(), "a bad credential was accepted");

        let mut app = App::new(&TuiArgs {
            server: server.clone(),
            database: "_system".to_string(),
            api_key: Some(token),
        })
        .unwrap();
        app.initialize();
        let screen = render_text(&mut app, 140, 40).unwrap();
        assert!(screen.contains("[+] _system"), "{screen}");
        // Enter on a database opens it: its collections are listed.
        assert!(!press(&mut app, KeyCode::Enter));
        let screen = render_text(&mut app, 140, 40).unwrap();
        assert!(screen.contains("books"), "{screen}");

        // The documents of a collection.
        app.ctx.current_collection = Some("books".to_string());
        app.ctx.current_view = CurrentView::Documents;
        app.ctx.needs_refresh = true;
        tick(&mut app);
        let screen = render_text(&mut app, 140, 40).unwrap();
        assert!(screen.contains("b1"), "{screen}");

        // A query typed and run with F5.
        assert!(!press(&mut app, KeyCode::Char('3')));
        assert_eq!(app.ctx.current_view, CurrentView::Query);
        for c in "RETURN 40 + 2".chars() {
            assert!(!press(&mut app, KeyCode::Char(c)), "typing {c} quit");
        }
        press(&mut app, KeyCode::F(5));
        let screen = render_text(&mut app, 140, 40).unwrap();
        assert!(screen.contains("42"), "{screen}");

        // Every view draws; the help overlay opens and closes.
        press(&mut app, KeyCode::Esc);
        for _ in 0..6 {
            assert!(!press(&mut app, KeyCode::Tab));
            render_text(&mut app, 140, 40).unwrap();
        }
        // Six tabs come back to the query editor, which takes every key:
        // out of it first.
        assert_eq!(app.ctx.current_view, CurrentView::Query);
        press(&mut app, KeyCode::Esc);
        let before = render_text(&mut app, 140, 40).unwrap();
        press(&mut app, KeyCode::Char('?'));
        assert!(app.ctx.show_help);
        let help = render_text(&mut app, 140, 40).unwrap();
        assert_ne!(help, before, "the help overlay drew nothing");
        press(&mut app, KeyCode::Esc);
        assert!(!app.ctx.show_help);

        // q quits outside the query editor, Ctrl+C anywhere.
        assert!(press(&mut app, KeyCode::Char('q')));
        app.ctx.should_quit = false;
        assert!(on_key(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL));
    })
    .await
    .unwrap();
}
