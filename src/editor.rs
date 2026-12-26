use std::sync::LazyLock;

use ratatui::Frame;
use ratatui::crossterm::event::Event;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::widgets::{Block, Clear};
use ratatui_textarea::TextArea;
use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};
use unicode_width::UnicodeWidthStr;

const COLOURS: [(&str, Color); 11] = [
    ("keyword", Color::Magenta),
    ("conditional", Color::Magenta),
    ("storageclass", Color::Magenta),
    ("attribute", Color::Magenta),
    ("function", Color::Blue),
    ("type", Color::Yellow),
    ("string", Color::Green),
    ("number", Color::Cyan),
    ("float", Color::Cyan),
    ("boolean", Color::Cyan),
    ("comment", Color::DarkGray),
];

static SQL: LazyLock<HighlightConfiguration> = LazyLock::new(|| {
    // Comments are also tagged `@spell`, which would override their colour.
    let query = tree_sitter_sequel::HIGHLIGHTS_QUERY.replace("@spell", "");
    let mut config =
        HighlightConfiguration::new(tree_sitter_sequel::LANGUAGE.into(), "sql", &query, "", "")
            .expect("bundled highlight query is valid");
    config.configure(&COLOURS.map(|(name, _)| name));
    config
});

/// A coloured stretch of one line, in display columns.
struct Span {
    line: usize,
    col: usize,
    width: usize,
    colour: Color,
}

/// A multi-line SQL scratchpad.
pub struct Editor {
    text: TextArea<'static>,
    spans: Vec<Span>,
}

impl Default for Editor {
    fn default() -> Self {
        let mut text = TextArea::default();
        text.set_cursor_line_style(Style::new());
        text.set_placeholder_text("select * from this");
        text.set_block(Block::bordered().title(" SQL: ctrl-r to run, esc to close "));
        Self {
            text,
            spans: Vec::new(),
        }
    }
}

impl Editor {
    pub fn text(&self) -> String {
        self.text.lines().join("\n")
    }

    pub fn input(&mut self, event: &Event) {
        if self.text.input(event.clone()) {
            self.spans = highlight(&self.text());
        }
    }

    pub fn paste(&mut self, text: &str) {
        self.text
            .insert_str(text.replace("\r\n", "\n").replace('\r', "\n"));
        self.spans = highlight(&self.text());
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        let width = (area.width * 4 / 5).max(area.width.min(60));
        let height = (area.height * 3 / 5).max(area.height.min(8));
        let popup = area.centered(width.into(), height.into());
        frame.render_widget(Clear, popup);
        frame.render_widget(&self.text, popup);

        let inner = Block::bordered().inner(popup);
        let (top, left) = self.text.scroll_offset();
        let buffer = frame.buffer_mut();
        for span in &self.spans {
            let Some(row) = span.line.checked_sub(top as usize) else {
                continue;
            };
            if row >= inner.height as usize {
                break;
            }
            let y = inner.y + row as u16;
            for col in span.col.max(left as usize)..span.col + span.width {
                let x = inner.x as usize + col - left as usize;
                if x >= inner.right() as usize {
                    break;
                }
                buffer[(x as u16, y)].set_fg(span.colour);
            }
        }
    }
}

fn highlight(sql: &str) -> Vec<Span> {
    let mut highlighter = Highlighter::new();
    let Ok(events) = highlighter.highlight(&SQL, sql.as_bytes(), None, None, |_| None) else {
        return Vec::new();
    };
    let mut spans = Vec::new();
    let mut active = Vec::new();
    let (mut line, mut col) = (0, 0);
    for event in events.flatten() {
        match event {
            HighlightEvent::HighlightStart(highlight) => active.push(COLOURS[highlight.0].1),
            HighlightEvent::HighlightEnd => {
                active.pop();
            }
            HighlightEvent::Source { start, end } => {
                for (i, text) in sql[start..end].split('\n').enumerate() {
                    if i > 0 {
                        (line, col) = (line + 1, 0);
                    }
                    let width = text.width();
                    if let Some(&colour) = active.last() {
                        spans.push(Span {
                            line,
                            col,
                            width,
                            colour,
                        });
                    }
                    col += width;
                }
            }
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn colours_sql_across_lines() {
        let mut editor = Editor::default();
        editor.paste("select 'é日', 42\nfrom this -- note");
        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal
            .draw(|frame| editor.draw(frame, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let colour_of = |symbol: &str, line: u16| {
            let x = (1..59).find(|&x| buffer[(x, line)].symbol() == symbol);
            buffer[(x.unwrap(), line)].fg
        };
        assert_eq!(colour_of("s", 1), Color::Magenta);
        assert_eq!(colour_of("é", 1), Color::Green);
        assert_eq!(colour_of("4", 1), Color::Cyan);
        assert_eq!(colour_of(",", 1), Color::Reset);
        assert_eq!(colour_of("f", 2), Color::Magenta);
        assert_eq!(colour_of("n", 2), Color::DarkGray);
    }

    #[test]
    fn stays_aligned_when_scrolled_and_survives_tiny_areas() {
        let mut editor = Editor::default();
        editor.paste(&format!(
            "{}\nselect '{}'",
            "select 1,\n".repeat(30),
            "x".repeat(90)
        ));
        for (width, height) in [(60, 8), (10, 3), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| editor.draw(frame, frame.area()))
                .unwrap();
            if width == 60 {
                let content = &terminal.backend().buffer().content;
                let cell = content.iter().rfind(|cell| cell.symbol() == "x").unwrap();
                assert_eq!(cell.fg, Color::Green);
            }
        }
    }
}
