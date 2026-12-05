//! Reusable widgets for TUI

use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Paragraph, Wrap},
};

/// Render JSON value with syntax highlighting
pub fn render_json(value: &serde_json::Value, area: Rect, f: &mut Frame, title: &str) {
    let json_str = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string());

    let lines: Vec<Line> = json_str
        .lines()
        .map(|line| {
            let mut spans = Vec::new();
            let chars: Vec<char> = line.chars().collect();
            let mut i = 0;

            while i < chars.len() {
                let c = chars[i];

                // Handle string values (in quotes)
                if c == '"' {
                    let start = i;
                    i += 1;
                    while i < chars.len() && chars[i] != '"' {
                        if chars[i] == '\\' && i + 1 < chars.len() {
                            i += 1;
                        }
                        i += 1;
                    }
                    i += 1; // Include closing quote
                    let s: String = chars[start..i].iter().collect();

                    // Check if this is a key (followed by :) or value
                    let is_key = i < chars.len()
                        && chars[i..]
                            .iter()
                            .take_while(|&&c| c == ' ' || c == ':')
                            .any(|&c| c == ':');

                    if is_key {
                        spans.push(Span::styled(s, Style::default().fg(Color::Cyan)));
                    } else {
                        spans.push(Span::styled(s, Style::default().fg(Color::Green)));
                    }
                }
                // Handle numbers
                else if c.is_ascii_digit()
                    || (c == '-' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit())
                {
                    let start = i;
                    while i < chars.len()
                        && (chars[i].is_ascii_digit()
                            || chars[i] == '.'
                            || chars[i] == '-'
                            || chars[i] == 'e'
                            || chars[i] == 'E')
                    {
                        i += 1;
                    }
                    let s: String = chars[start..i].iter().collect();
                    spans.push(Span::styled(s, Style::default().fg(Color::Yellow)));
                }
                // Handle booleans and null. `i` counts chars, not bytes: the
                // rest of the line is compared char by char, as slicing
                // `line[i..]` panicked once a key held a non-ASCII char.
                else if let Some(word) = ["true", "false", "null"]
                    .into_iter()
                    .find(|w| chars[i..].iter().copied().take(w.len()).eq(w.chars()))
                {
                    spans.push(Span::styled(
                        word.to_string(),
                        Style::default().fg(Color::Magenta),
                    ));
                    i += word.len();
                }
                // Handle brackets and braces
                else if c == '{' || c == '}' || c == '[' || c == ']' {
                    spans.push(Span::styled(
                        c.to_string(),
                        Style::default().fg(Color::White),
                    ));
                    i += 1;
                }
                // Handle other characters
                else {
                    spans.push(Span::raw(c.to_string()));
                    i += 1;
                }
            }

            Line::from(spans)
        })
        .collect();

    let paragraph = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" {} ", title))
                .title_style(Style::default().fg(Color::Cyan)),
        )
        .wrap(Wrap { trim: false });

    f.render_widget(paragraph, area);
}

/// Create a centered popup area
pub fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

/// Format a document key for display
pub fn format_key(key: &str) -> String {
    // Counted in chars: a byte slice panicked inside a multi-byte char.
    if key.chars().count() > 20 {
        format!("{}...", key.chars().take(17).collect::<String>())
    } else {
        key.to_string()
    }
}

/// Format a JSON value preview for table display
pub fn format_value_preview(value: &serde_json::Value, max_len: usize) -> String {
    let s = match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Array(a) => format!("[{} items]", a.len()),
        serde_json::Value::Object(o) => format!("{{{} fields}}", o.len()),
    };

    if s.chars().count() > max_len {
        let kept: String = s.chars().take(max_len.saturating_sub(3)).collect();
        format!("{}...", kept)
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rendered(value: &serde_json::Value) -> (String, Vec<(String, Option<Color>)>) {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 16)).unwrap();
        terminal
            .draw(|f| render_json(value, f.area(), f, "Doc"))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut text = String::new();
        let mut cells = Vec::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                let cell = &buffer[(x, y)];
                text.push_str(cell.symbol());
                cells.push((cell.symbol().to_string(), Some(cell.fg)));
            }
            text.push('\n');
        }
        (text, cells)
    }

    /// The color of the first cell showing `needle`'s first char at the
    /// start of `needle` in the rendered text.
    fn color_of(text: &str, cells: &[(String, Option<Color>)], needle: &str) -> Color {
        let rows: Vec<&str> = text.lines().collect();
        for (y, row) in rows.iter().enumerate() {
            let chars: Vec<char> = row.chars().collect();
            let n: Vec<char> = needle.chars().collect();
            if let Some(x) = (0..chars.len()).find(|&x| chars[x..].starts_with(&n)) {
                return cells[y * 60 + x].1.unwrap();
            }
        }
        panic!("{needle} not drawn:\n{text}");
    }

    #[test]
    fn json_is_drawn_with_each_kind_in_its_color() {
        let doc = json!({"name": "Ann \"A\"", "age": -42, "ratio": 1.5e10, "on": true, "off": false, "nil": null, "tags": ["x"]});
        let (text, cells) = rendered(&doc);
        assert!(text.contains(" Doc "), "{text}");
        assert_eq!(color_of(&text, &cells, "\"name\""), Color::Cyan);
        assert_eq!(color_of(&text, &cells, "\"Ann"), Color::Green);
        assert_eq!(color_of(&text, &cells, "-42"), Color::Yellow);
        assert_eq!(color_of(&text, &cells, "15000000000"), Color::Yellow);
        assert_eq!(color_of(&text, &cells, "true"), Color::Magenta);
        assert_eq!(color_of(&text, &cells, "false"), Color::Magenta);
        assert_eq!(color_of(&text, &cells, "null"), Color::Magenta);
        assert_eq!(color_of(&text, &cells, "["), Color::White);
        assert!(text.contains(r#""Ann \"A\"""#), "{text}");
    }

    /// Keys with multi-byte chars: the line was sliced by char index as if
    /// it were a byte index, which panicked inside `éé`'s second char.
    #[test]
    fn json_with_non_ascii_keys_is_drawn() {
        let doc = json!({"éé": 1, "ñü": true, "ü": null, "名前": "値"});
        let (text, cells) = rendered(&doc);
        assert!(text.contains(r#""éé": 1"#), "{text}");
        assert!(text.contains(r#""ñü": true"#), "{text}");
        assert_eq!(color_of(&text, &cells, "true"), Color::Magenta);
        assert_eq!(color_of(&text, &cells, "null"), Color::Magenta);
    }

    #[test]
    fn keys_and_previews_are_cut_by_chars() {
        assert_eq!(format_key("short"), "short");
        assert_eq!(format_key(&"k".repeat(20)), "k".repeat(20));
        assert_eq!(
            format_key(&"k".repeat(21)),
            format!("{}...", "k".repeat(17))
        );
        // A byte cut at 17 fell inside an `é` and panicked.
        assert_eq!(
            format_key(&"é".repeat(25)),
            format!("{}...", "é".repeat(17))
        );

        for (value, max, want) in [
            (json!("abc"), 10, "abc".to_string()),
            (json!(12.5), 10, "12.5".to_string()),
            (json!(true), 10, "true".to_string()),
            (json!(null), 10, "null".to_string()),
            (json!([1, 2, 3]), 20, "[3 items]".to_string()),
            (json!({"a": 1}), 20, "{1 fields}".to_string()),
            (json!("abcdefghijkl"), 10, "abcdefg...".to_string()),
            (
                json!("ééééééééééééééééééééééé"),
                20,
                format!("{}...", "é".repeat(17)),
            ),
            (json!("abcd"), 2, "...".to_string()),
        ] {
            assert_eq!(format_value_preview(&value, max), want, "{value} at {max}");
        }
    }

    #[test]
    fn a_centered_rect_is_centered() {
        let r = centered_rect(50, 50, Rect::new(0, 0, 100, 40));
        assert_eq!(r, Rect::new(25, 10, 50, 20));
    }
}
