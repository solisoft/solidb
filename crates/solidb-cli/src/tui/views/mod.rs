//! View implementations for TUI

pub mod cluster;
pub mod databases;
pub mod documents;
pub mod help;
pub mod indexes;
pub mod query;

pub use cluster::ClusterView;
pub use databases::DatabasesView;
pub use documents::DocumentsView;
pub use help::HelpView;
pub use indexes::IndexesView;
pub use query::QueryView;

use crate::tui::app::AppContext;
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::prelude::*;

/// Trait for TUI views
pub trait View {
    /// Draw the view
    fn draw(&mut self, f: &mut Frame, ctx: &AppContext, area: Rect);

    /// Handle key events - returns true if view changed app state requiring action
    fn handle_key(&mut self, ctx: &mut AppContext, key: KeyCode, modifiers: KeyModifiers);
}

/// A context on `server` for the views' tests, database `shop`.
#[cfg(test)]
pub(crate) fn test_ctx(server: &str, collection: Option<&str>) -> AppContext {
    AppContext {
        client: std::sync::Arc::new(crate::tui::client::TuiClient::new(server, None)),
        current_view: crate::tui::app::CurrentView::Databases,
        should_quit: false,
        show_help: false,
        current_database: "shop".to_string(),
        current_collection: collection.map(str::to_string),
        status_message: None,
        error_message: None,
        needs_refresh: false,
    }
}

/// What `view` draws on a `width` by `height` terminal, one line a row.
#[cfg(test)]
pub(crate) fn render_view(
    view: &mut dyn View,
    ctx: &AppContext,
    width: u16,
    height: u16,
) -> String {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| view.draw(f, ctx, f.area())).unwrap();
    let buffer = terminal.backend().buffer();
    let mut text = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            text.push_str(buffer[(x, y)].symbol());
        }
        text.push('\n');
    }
    text
}
