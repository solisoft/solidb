//! TUI Application state and event loop

use super::client::TuiClient;
use super::ui;
use super::views::{
    ClusterView, DatabasesView, DocumentsView, HelpView, IndexesView, QueryView, View,
};
use super::TuiArgs;
use crossterm::{
    event::{self, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::io;
use std::sync::Arc;
use std::time::Duration;

/// Current view in the TUI
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurrentView {
    Databases,
    Documents,
    Query,
    Indexes,
    Cluster,
}

impl CurrentView {
    pub fn index(&self) -> usize {
        match self {
            CurrentView::Databases => 0,
            CurrentView::Documents => 1,
            CurrentView::Query => 2,
            CurrentView::Indexes => 3,
            CurrentView::Cluster => 4,
        }
    }

    pub fn from_index(index: usize) -> Self {
        match index {
            0 => CurrentView::Databases,
            1 => CurrentView::Documents,
            2 => CurrentView::Query,
            3 => CurrentView::Indexes,
            4 => CurrentView::Cluster,
            _ => CurrentView::Databases,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            CurrentView::Databases => "Databases",
            CurrentView::Documents => "Documents",
            CurrentView::Query => "Query",
            CurrentView::Indexes => "Indexes",
            CurrentView::Cluster => "Cluster",
        }
    }

    pub fn all() -> Vec<CurrentView> {
        vec![
            CurrentView::Databases,
            CurrentView::Documents,
            CurrentView::Query,
            CurrentView::Indexes,
            CurrentView::Cluster,
        ]
    }
}

/// Context shared with views (without the views themselves to avoid borrow issues)
pub struct AppContext {
    pub client: Arc<TuiClient>,
    pub current_view: CurrentView,
    pub should_quit: bool,
    pub show_help: bool,
    pub current_database: String,
    pub current_collection: Option<String>,
    pub status_message: Option<String>,
    pub error_message: Option<String>,
    pub needs_refresh: bool,
}

impl AppContext {
    /// Set status message
    pub fn set_status(&mut self, message: impl Into<String>) {
        self.status_message = Some(message.into());
        self.error_message = None;
    }

    /// Set error message
    pub fn set_error(&mut self, message: impl Into<String>) {
        self.error_message = Some(message.into());
        self.status_message = None;
    }
}

/// Application state
pub struct App {
    pub ctx: AppContext,

    // View states
    pub databases_view: DatabasesView,
    pub documents_view: DocumentsView,
    pub query_view: QueryView,
    pub indexes_view: IndexesView,
    pub cluster_view: ClusterView,
    pub help_view: HelpView,
}

impl App {
    /// Create a new application state
    pub fn new(args: &TuiArgs) -> Result<Self, String> {
        let client = Arc::new(TuiClient::new(&args.server, args.api_key.clone()));

        // Test connection
        client.test_connection()?;

        Ok(Self {
            ctx: AppContext {
                client,
                current_view: CurrentView::Databases,
                should_quit: false,
                show_help: false,
                current_database: args.database.clone(),
                current_collection: None,
                status_message: Some(format!("Connected to {}", args.server)),
                error_message: None,
                needs_refresh: false,
            },

            databases_view: DatabasesView::new(),
            documents_view: DocumentsView::new(),
            query_view: QueryView::new(),
            indexes_view: IndexesView::new(),
            cluster_view: ClusterView::new(),
            help_view: HelpView::new(),
        })
    }

    /// Switch to next view
    pub fn next_view(&mut self) {
        let idx = self.ctx.current_view.index();
        let n = CurrentView::all().len();
        self.ctx.current_view = CurrentView::from_index((idx + 1) % n);
        self.on_view_changed();
    }

    /// Switch to previous view
    pub fn prev_view(&mut self) {
        // Modulo the number of views: it was 6, a view since removed, so
        // Shift+Tab on Databases stayed there instead of going to Cluster.
        let idx = self.ctx.current_view.index();
        let n = CurrentView::all().len();
        self.ctx.current_view = CurrentView::from_index((idx + n - 1) % n);
        self.on_view_changed();
    }

    /// Called when view changes - handle auto-refresh and edit modes
    fn on_view_changed(&mut self) {
        match self.ctx.current_view {
            CurrentView::Query => {
                self.query_view.enter_editing();
            }
            CurrentView::Indexes => {
                if let Some(ref coll) = self.ctx.current_collection {
                    let coll = coll.clone();
                    self.indexes_view
                        .refresh(&self.ctx.client, &self.ctx.current_database, &coll);
                }
            }
            CurrentView::Documents => {
                if let Some(ref coll) = self.ctx.current_collection {
                    let coll = coll.clone();
                    self.documents_view.refresh(
                        &self.ctx.client,
                        &self.ctx.current_database,
                        &coll,
                    );
                }
            }
            CurrentView::Cluster => {
                self.cluster_view.refresh(&self.ctx.client);
            }
            _ => {}
        }
    }

    /// Handle global key events
    pub fn handle_key(&mut self, key: KeyCode, modifiers: KeyModifiers) -> bool {
        // Global shortcuts
        match key {
            // Ctrl+C always quits
            KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.ctx.should_quit = true;
                return true;
            }
            KeyCode::Char('q') if !self.query_view.is_editing() => {
                self.ctx.should_quit = true;
                return true;
            }
            KeyCode::Char('?') if !self.query_view.is_editing() => {
                self.ctx.show_help = !self.ctx.show_help;
                return true;
            }
            KeyCode::Esc if self.ctx.show_help => {
                self.ctx.show_help = false;
                return true;
            }
            KeyCode::Char('r') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.refresh_current_view();
                return true;
            }
            KeyCode::Tab if !self.query_view.is_editing() => {
                self.next_view();
                return true;
            }
            KeyCode::BackTab if !self.query_view.is_editing() => {
                self.prev_view();
                return true;
            }
            KeyCode::Char('1') if !self.query_view.is_editing() => {
                self.ctx.current_view = CurrentView::Databases;
                return true;
            }
            KeyCode::Char('2') if !self.query_view.is_editing() => {
                self.ctx.current_view = CurrentView::Documents;
                return true;
            }
            KeyCode::Char('3') if !self.query_view.is_editing() => {
                self.ctx.current_view = CurrentView::Query;
                self.query_view.enter_editing();
                return true;
            }
            KeyCode::Char('4') if !self.query_view.is_editing() => {
                self.ctx.current_view = CurrentView::Indexes;
                if let Some(ref coll) = self.ctx.current_collection {
                    let coll = coll.clone();
                    self.indexes_view
                        .refresh(&self.ctx.client, &self.ctx.current_database, &coll);
                }
                return true;
            }
            KeyCode::Char('5') if !self.query_view.is_editing() => {
                self.ctx.current_view = CurrentView::Cluster;
                self.cluster_view.refresh(&self.ctx.client);
                return true;
            }
            _ => {}
        }

        false
    }

    /// Refresh the current view's data
    pub fn refresh_current_view(&mut self) {
        match self.ctx.current_view {
            CurrentView::Databases => {
                self.databases_view.refresh(&self.ctx.client);
            }
            CurrentView::Documents => {
                if let Some(ref collection) = self.ctx.current_collection {
                    self.documents_view.refresh(
                        &self.ctx.client,
                        &self.ctx.current_database,
                        collection,
                    );
                }
            }
            CurrentView::Query => {
                // Query view doesn't auto-refresh
            }
            CurrentView::Indexes => {
                if let Some(ref collection) = self.ctx.current_collection {
                    self.indexes_view.refresh(
                        &self.ctx.client,
                        &self.ctx.current_database,
                        collection,
                    );
                }
            }
            CurrentView::Cluster => {
                self.cluster_view.refresh(&self.ctx.client);
            }
        }
        self.ctx.set_status("Refreshed");
    }

    /// Initialize data on startup
    pub fn initialize(&mut self) {
        self.databases_view.refresh(&self.ctx.client);
        self.cluster_view.refresh(&self.ctx.client);
    }
}

/// Run the TUI application
pub fn run(args: TuiArgs) -> anyhow::Result<()> {
    // Setup terminal (mouse capture disabled to allow text selection/copy)
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Create app state
    let mut app = match App::new(&args) {
        Ok(app) => app,
        Err(e) => {
            // Restore terminal on error
            disable_raw_mode()?;
            execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
            terminal.show_cursor()?;
            return Err(anyhow::anyhow!("Failed to connect: {}", e));
        }
    };

    // Initialize data
    app.initialize();

    // Run event loop
    let result = run_app(&mut terminal, &mut app);

    // Restore terminal
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    result
}

/// What the loop does before each frame: refresh a view that asked for it
/// (after a collection was chosen, say).
pub fn tick(app: &mut App) {
    if app.ctx.needs_refresh {
        app.ctx.needs_refresh = false;
        if let Some(ref coll) = app.ctx.current_collection {
            let coll = coll.clone();
            match app.ctx.current_view {
                CurrentView::Documents => {
                    app.documents_view
                        .refresh(&app.ctx.client, &app.ctx.current_database, &coll);
                }
                CurrentView::Indexes => {
                    app.indexes_view
                        .refresh(&app.ctx.client, &app.ctx.current_database, &coll);
                }
                _ => {}
            }
        }
    }
}

/// One key press, as the loop handles it: the help overlay, then the global
/// shortcuts, then the current view. Whether the application should quit.
pub fn on_key(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> bool {
    if app.ctx.show_help {
        if code == KeyCode::Esc || code == KeyCode::Char('?') {
            app.ctx.show_help = false;
        }
        return false;
    }
    if app.handle_key(code, modifiers) {
        return app.ctx.should_quit;
    }
    match app.ctx.current_view {
        CurrentView::Databases => app.databases_view.handle_key(&mut app.ctx, code, modifiers),
        CurrentView::Documents => app.documents_view.handle_key(&mut app.ctx, code, modifiers),
        CurrentView::Query => app.query_view.handle_key(&mut app.ctx, code, modifiers),
        CurrentView::Indexes => app.indexes_view.handle_key(&mut app.ctx, code, modifiers),
        CurrentView::Cluster => app.cluster_view.handle_key(&mut app.ctx, code, modifiers),
    }
    app.ctx.should_quit
}

/// The screen `app` draws on a terminal of `width` by `height`, as text,
/// one line a row: what a test reads instead of a terminal (card #1187).
pub fn render_text(app: &mut App, width: u16, height: u16) -> anyhow::Result<String> {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|f| ui::draw(f, app))?;
    let buffer = terminal.backend().buffer();
    let mut text = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            text.push_str(buffer[(x, y)].symbol());
        }
        text.push('\n');
    }
    Ok(text)
}

/// Main event loop
fn run_app(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> anyhow::Result<()> {
    loop {
        tick(app);
        terminal.draw(|f| ui::draw(f, app))?;
        // Handle events with timeout for responsive UI
        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                if on_key(app, key.code, key.modifiers) {
                    return Ok(());
                }
            }
        }
        if app.ctx.should_quit {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_http::{dead_url, Mock};
    use crate::tui::client::tests::solidb_like;

    fn args(server: &str, database: &str, api_key: Option<&str>) -> TuiArgs {
        TuiArgs {
            server: server.to_string(),
            database: database.to_string(),
            api_key: api_key.map(str::to_string),
        }
    }

    fn press(app: &mut App, code: KeyCode) -> bool {
        on_key(app, code, KeyModifiers::NONE)
    }

    fn typed(app: &mut App, text: &str) {
        for c in text.chars() {
            assert!(!press(app, KeyCode::Char(c)), "typing {c} quit");
        }
    }

    fn screen(app: &mut App) -> String {
        render_text(app, 140, 45).unwrap()
    }

    #[test]
    fn views_have_names_and_indexes_both_ways() {
        for (i, v) in CurrentView::all().into_iter().enumerate() {
            assert_eq!(v.index(), i);
            assert_eq!(CurrentView::from_index(i), v);
        }
        assert_eq!(CurrentView::from_index(99), CurrentView::Databases);
        let names: Vec<_> = CurrentView::all().iter().map(|v| v.name()).collect();
        assert_eq!(
            names,
            ["Databases", "Documents", "Query", "Indexes", "Cluster"]
        );
    }

    #[test]
    fn a_server_that_cannot_be_reached_is_no_app() {
        let err = App::new(&args(&dead_url(), "_system", None)).err().unwrap();
        assert!(err.starts_with("Connection failed"), "{err}");
    }

    /// Tab and Shift+Tab go round the five views both ways. Shift+Tab on
    /// Databases stayed there (modulo 6, for a view since removed).
    #[test]
    fn tab_and_back_tab_cycle_through_every_view() {
        let mock = Mock::start(solidb_like);
        let mut app = App::new(&args(&mock.url, "shop", None)).unwrap();
        let mut seen = vec![app.ctx.current_view];
        for _ in 0..5 {
            app.next_view();
            seen.push(app.ctx.current_view);
        }
        assert_eq!(
            seen,
            [
                CurrentView::Databases,
                CurrentView::Documents,
                CurrentView::Query,
                CurrentView::Indexes,
                CurrentView::Cluster,
                CurrentView::Databases
            ]
        );
        let mut back = Vec::new();
        for _ in 0..5 {
            app.prev_view();
            back.push(app.ctx.current_view);
        }
        assert_eq!(
            back,
            [
                CurrentView::Cluster,
                CurrentView::Indexes,
                CurrentView::Query,
                CurrentView::Documents,
                CurrentView::Databases
            ]
        );
        // Entering Query entered its editor: Shift+Tab is typed, not global.
        // (Leave the editor first, as Esc does before a key can leave Query.)
        app.ctx.current_view = CurrentView::Query;
        press(&mut app, KeyCode::Esc);
        assert!(!app.query_view.is_editing());
        app.ctx.current_view = CurrentView::Indexes;
        assert!(!press(&mut app, KeyCode::BackTab));
        assert_eq!(app.ctx.current_view, CurrentView::Query);
        assert!(app.query_view.is_editing());
        assert!(!press(&mut app, KeyCode::BackTab));
        assert_eq!(app.ctx.current_view, CurrentView::Query);
    }

    /// Browse a database to a collection, page its documents, open one, see
    /// its indexes and the cluster, run queries: what each step draws.
    #[test]
    fn the_tui_browses_documents_indexes_cluster_and_queries() {
        let mock = Mock::start(solidb_like);
        let mut app = App::new(&args(&mock.url, "shop", Some("sk_key"))).unwrap();
        app.initialize();
        let s = screen(&mut app);
        assert!(s.contains("[+] _system") && s.contains("[+] shop"), "{s}");
        assert!(s.contains(&format!("Connected to {}", mock.url)), "{s}");

        // Collections of a database before one is chosen.
        app.ctx.current_view = CurrentView::Documents;
        let s = screen(&mut app);
        assert!(
            s.contains("Select a collection from the Databases view"),
            "{s}"
        );
        app.ctx.current_view = CurrentView::Indexes;
        assert!(screen(&mut app).contains("Select a collection from the Databases view"));
        // Keys there do nothing without a collection.
        press(&mut app, KeyCode::Char('r'));
        app.ctx.current_view = CurrentView::Documents;
        press(&mut app, KeyCode::Char('j'));
        assert!(!press(&mut app, KeyCode::Char('1')));

        // Expand shop, choose users.
        press(&mut app, KeyCode::Char('k')); // wraps to the last database
        press(&mut app, KeyCode::Down); // and back to the first
        press(&mut app, KeyCode::Up); // shop again
        press(&mut app, KeyCode::Enter);
        let s = screen(&mut app);
        assert!(
            s.contains("[-] shop") && s.contains("users (3)") && s.contains("logs (0)"),
            "{s}"
        );
        assert!(s.contains("Database: shop"), "{s}");
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.ctx.current_view, CurrentView::Documents);
        assert_eq!(app.ctx.current_collection.as_deref(), Some("users"));
        assert!(app.ctx.needs_refresh);
        tick(&mut app);
        assert!(!app.ctx.needs_refresh);
        let s = screen(&mut app);
        assert!(s.contains("Documents - users"), "{s}");
        assert!(s.contains("Page 1/3 (120 docs)"), "{s}");
        assert!(
            s.contains("user 0") && s.contains("Selected shop/users"),
            "{s}"
        );

        // Pages: forward to the last, no further, back to the first.
        press(&mut app, KeyCode::Char('n'));
        assert!(screen(&mut app).contains("Page 2/3"));
        press(&mut app, KeyCode::Char('n'));
        press(&mut app, KeyCode::Char('n'));
        let s = screen(&mut app);
        assert!(s.contains("Page 3/3") && s.contains("u100"), "{s}");
        press(&mut app, KeyCode::Char('p'));
        press(&mut app, KeyCode::Char('p'));
        press(&mut app, KeyCode::Char('p'));
        assert!(screen(&mut app).contains("Page 1/3"));
        // Two pages forward and one back were fetched, beside the first.
        assert_eq!(
            mock.requests()
                .iter()
                .filter(|r| r.path == "/_api/database/shop/cursor")
                .count(),
            5
        );

        // Open the second document, close it.
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        let s = screen(&mut app);
        assert!(s.contains("Document Detail (Esc to close)"), "{s}");
        assert!(
            s.contains(r#""_key": "u1""#) && s.contains(r#""on": true"#),
            "{s}"
        );
        assert!(
            s.contains(r#""nil": null"#) && s.contains(r#""n": -1500.0"#),
            "{s}"
        );
        press(&mut app, KeyCode::Char('j')); // ignored in the detail
        press(&mut app, KeyCode::Esc);
        assert!(screen(&mut app).contains("Page 1/3"));
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.ctx.status_message.as_deref(),
            Some("Refreshed documents")
        );

        // Indexes of users.
        press(&mut app, KeyCode::Char('4'));
        let s = screen(&mut app);
        assert!(
            s.contains("Indexes - users") && s.contains("idx_email") && s.contains("persistent"),
            "{s}"
        );
        assert!(
            s.contains("age, name") && s.contains("U-") && s.contains("-S"),
            "{s}"
        );
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(app.ctx.status_message.as_deref(), Some("Refreshed indexes"));
        on_key(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert_eq!(app.ctx.status_message.as_deref(), Some("Refreshed"));

        // The cluster, each node's status in words.
        press(&mut app, KeyCode::Char('5'));
        let s = screen(&mut app);
        assert!(
            s.contains("Node ID: node-abcdef-123456") && s.contains("Cluster Mode"),
            "{s}"
        );
        assert!(
            s.contains("Nodes: 5")
                && s.contains("node-abcdef-")
                && !s.contains("node-abcdef-123456-long"),
            "{s}"
        );
        for word in [
            "Healthy",
            "Unhealthy",
            "Suspect",
            "Unknown",
            "joining",
            "2s ago",
            "10.0.0.1:6745",
        ] {
            assert!(s.contains(word), "{word}: {s}");
        }
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.ctx.status_message.as_deref(),
            Some("Refreshed cluster status")
        );
        on_key(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        app.ctx.current_view = CurrentView::Databases;
        on_key(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(
            app.ctx.status_message.as_deref(),
            Some("Refreshed databases")
        );

        // Back to the documents with 2, refreshed with Ctrl+R.
        press(&mut app, KeyCode::Char('2'));
        assert_eq!(app.ctx.current_view, CurrentView::Documents);
        on_key(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert_eq!(app.ctx.status_message.as_deref(), Some("Refreshed"));
        // Tab to Query, which enters the editor.
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.ctx.current_view, CurrentView::Query);
        assert!(app.query_view.is_editing());
        on_key(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);

        // An empty query is refused before anything is sent.
        press(&mut app, KeyCode::F(5));
        assert!(screen(&mut app).contains("Error: Query is empty"));

        // A query, run with F5: its results, then the detail of one.
        typed(&mut app, "RETURN 1");
        let s = screen(&mut app);
        assert!(s.contains("RETURN 1"), "{s}");
        press(&mut app, KeyCode::F(5));
        assert!(!app.query_view.is_editing());
        let s = screen(&mut app);
        assert!(s.contains("Results (2)") && s.contains("a: b"), "{s}");
        assert!(s.contains("Query returned 2 results"), "{s}");
        assert!(s.contains("i: Edit | Enter: View result"), "{s}");
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        let s = screen(&mut app);
        assert!(
            s.contains("Result Detail (Esc to close)") && s.contains(r#""a": "b""#),
            "{s}"
        );
        press(&mut app, KeyCode::Char('x'));
        press(&mut app, KeyCode::Esc);
        assert!(!screen(&mut app).contains("Result Detail"));

        // Edit again: a failing query, run with Ctrl+E.
        press(&mut app, KeyCode::Char('i'));
        assert!(app.query_view.is_editing());
        assert!(screen(&mut app).contains("F5/Ctrl+E: Execute"));
        for _ in 0.."RETURN 1".len() {
            press(&mut app, KeyCode::Backspace);
        }
        typed(&mut app, "FAIL");
        on_key(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        let s = screen(&mut app);
        assert!(
            s.contains("Error: bad query") && s.contains("Query execution failed"),
            "{s}"
        );
        assert!(app.query_view.is_editing());

        // History: Alt+Up brings back the earlier query, Alt+Down returns
        // to an empty editor past the newest.
        on_key(&mut app, KeyCode::Up, KeyModifiers::ALT);
        on_key(&mut app, KeyCode::Up, KeyModifiers::ALT);
        let s = screen(&mut app);
        assert!(
            s.contains("RETURN 1") && s.contains("Ctrl+Enter to execute"),
            "{s}"
        );
        on_key(&mut app, KeyCode::Down, KeyModifiers::ALT);
        assert!(screen(&mut app).contains("FAIL"));
        on_key(&mut app, KeyCode::Down, KeyModifiers::ALT);
        assert!(!screen(&mut app).contains("FAIL"));
        on_key(&mut app, KeyCode::Down, KeyModifiers::ALT); // past the end: nothing

        // Cursor keys edit the line; Ctrl+Enter runs it.
        typed(&mut app, "RETURN 2");
        for code in [
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::Delete,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Insert,
        ] {
            press(&mut app, code);
        }
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Tab);
        on_key(&mut app, KeyCode::Enter, KeyModifiers::CONTROL);
        assert!(screen(&mut app).contains("Results (2)"));
        let last = mock
            .requests()
            .into_iter()
            .rev()
            .find(|r| r.path == "/_api/database/shop/cursor")
            .unwrap();
        // The Enter typed is a new line, the Tab an indent on it.
        let sent = last.json()["query"].as_str().unwrap().to_string();
        assert!(
            sent.starts_with("RETURN 2\n") && sent.trim_end() == "RETURN 2",
            "{sent:?}"
        );
        // F9 runs it too, from the editor.
        press(&mut app, KeyCode::Char('i'));
        press(&mut app, KeyCode::F(9));
        assert!(!app.query_view.is_editing());

        // Help: shown by ?, other keys ignored, closed by Esc or ?.
        press(&mut app, KeyCode::Char('?'));
        assert!(app.ctx.show_help);
        assert!(!press(&mut app, KeyCode::Char('q')));
        assert!(app.ctx.show_help);
        press(&mut app, KeyCode::Char('?'));
        assert!(!app.ctx.show_help);
        press(&mut app, KeyCode::Char('?'));
        press(&mut app, KeyCode::Esc);
        assert!(!app.ctx.show_help);
        // Esc closes help through the global keys too.
        app.ctx.show_help = true;
        assert!(app.handle_key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.ctx.show_help);
        // An unknown key is no global shortcut.
        assert!(!app.handle_key(KeyCode::F(2), KeyModifiers::NONE));
        assert!(press(&mut app, KeyCode::Char('q')));
    }

    /// Ask for the Indexes view to refresh (a collection chosen there): the
    /// next tick fetches its indexes; on another view nothing is fetched.
    #[test]
    fn a_tick_refreshes_the_view_that_asked() {
        let mock = Mock::start(solidb_like);
        let mut app = App::new(&args(&mock.url, "shop", None)).unwrap();
        app.ctx.current_collection = Some("users".into());
        app.ctx.current_view = CurrentView::Indexes;
        app.ctx.needs_refresh = true;
        tick(&mut app);
        assert_eq!(mock.hits("GET", "/_api/database/shop/index/users"), 1);
        app.ctx.current_view = CurrentView::Cluster;
        app.ctx.needs_refresh = true;
        tick(&mut app);
        assert!(!app.ctx.needs_refresh);
        assert_eq!(mock.hits("GET", "/_api/database/shop/index/users"), 1);
        // Tab into Indexes and Documents refreshes them with a collection.
        app.ctx.current_view = CurrentView::Query;
        app.next_view();
        assert_eq!(mock.hits("GET", "/_api/database/shop/index/users"), 2);
        app.ctx.current_view = CurrentView::Databases;
        app.next_view();
        assert_eq!(
            mock.hits("GET", "/_api/database/shop/collection/users/count"),
            1
        );
    }

    /// A server that refuses everything without a credential: the TUI
    /// opens (nothing was refused), and each view says what it lacks.
    #[test]
    fn views_say_what_the_server_refused() {
        let mock = Mock::start(|_| (401, String::new()));
        let mut app = App::new(&args(&mock.url, "shop", None)).unwrap();
        app.initialize();
        let s = screen(&mut app);
        assert!(
            s.contains("Authentication required") && s.contains("solidb tui -k"),
            "{s}"
        );
        press(&mut app, KeyCode::Char('5'));
        assert!(screen(&mut app).contains("Error: Server returned status: 401"));
        app.ctx.current_collection = Some("users".into());
        press(&mut app, KeyCode::Char('4'));
        assert!(screen(&mut app).contains("Error: Server returned status: 401"));
        press(&mut app, KeyCode::Char('2'));
        on_key(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(screen(&mut app).contains("Error: Query failed (401"));
        // An error message wins the status bar.
        app.ctx.set_error("it broke");
        assert!(app.ctx.status_message.is_none());
        assert!(screen(&mut app).contains("Error: it broke"));
        app.ctx.error_message = None;
        assert!(!screen(&mut app).contains("Error: it broke"));

        // Another error than 401 says how to retry.
        let mock = Mock::start(|req| {
            if req.path == "/_api/databases" && req.headers.contains_key("x-api-key") {
                (200, r#"{"databases":[]}"#.into())
            } else {
                (500, String::new())
            }
        });
        let mut app = App::new(&args(&mock.url, "shop", Some("sk_x"))).unwrap();
        app.databases_view.refresh(&app.ctx.client);
        assert!(!screen(&mut app).contains("Press 'r' to retry"));
        // A key that cannot connect any more.
        app.ctx.client = Arc::new(TuiClient::new(&mock.url, None));
        app.databases_view.refresh(&app.ctx.client);
        let s = screen(&mut app);
        assert!(s.contains("Press 'r' to retry, 'q' to quit"), "{s}");
        // Enter on nothing selected does nothing.
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.ctx.current_view, CurrentView::Databases);
    }

    /// The global shortcuts as `handle_key` takes them, with a collection
    /// chosen so that switching views refreshes them.
    #[test]
    fn global_shortcuts_switch_refresh_and_quit() {
        let mock = Mock::start(solidb_like);
        let mut app = App::new(&args(&mock.url, "shop", None)).unwrap();
        app.ctx.current_collection = Some("users".to_string());
        let none = KeyModifiers::NONE;

        assert!(app.handle_key(KeyCode::Char('?'), none));
        assert!(app.ctx.show_help);
        assert!(app.handle_key(KeyCode::Esc, none));
        assert!(!app.ctx.show_help);
        // '?' twice toggles it back off.
        app.handle_key(KeyCode::Char('?'), none);
        app.handle_key(KeyCode::Char('?'), none);
        assert!(!app.ctx.show_help);

        assert!(app.handle_key(KeyCode::Char('2'), none));
        assert_eq!(app.ctx.current_view, CurrentView::Documents);
        assert!(app.handle_key(KeyCode::Char('3'), none));
        assert_eq!(app.ctx.current_view, CurrentView::Query);
        assert!(app.query_view.is_editing());
        // While editing, digits and '?' are typed, not shortcuts.
        assert!(!app.handle_key(KeyCode::Char('1'), none));
        assert!(!app.handle_key(KeyCode::Char('?'), none));
        assert_eq!(app.ctx.current_view, CurrentView::Query);
        press(&mut app, KeyCode::Esc);

        // View changes refresh what has a collection to show.
        for view in [CurrentView::Databases, CurrentView::Query] {
            app.ctx.current_view = view;
            app.next_view();
            let s = screen(&mut app);
            assert!(s.contains("users"), "{s}");
        }
        assert_eq!(app.ctx.current_view, CurrentView::Indexes);
        app.ctx.current_view = CurrentView::Databases;
        app.prev_view();
        assert_eq!(app.ctx.current_view, CurrentView::Cluster);

        // Ctrl+R refreshes whichever view is shown.
        for view in CurrentView::all() {
            app.ctx.current_view = view;
            app.ctx.status_message = None;
            assert!(app.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL));
            assert_eq!(app.ctx.status_message.as_deref(), Some("Refreshed"));
        }

        // Ctrl+C quits from anywhere, even while editing a query.
        app.ctx.current_view = CurrentView::Query;
        app.query_view.enter_editing();
        assert!(on_key(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.ctx.should_quit);
    }
}
