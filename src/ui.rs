use std::collections::HashMap;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Clear, Widget};
use tui_input::Input;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, Kind, Mode};
use crate::keys::Section;
use crate::table::Id;

const MAX_COL_WIDTH: usize = 40;
const PREVIEW_BYTES: usize = 4096;
const RAINBOW: [Color; 6] = [
    Color::Red,
    Color::Yellow,
    Color::Green,
    Color::Cyan,
    Color::Blue,
    Color::Magenta,
];

/// Scroll position and column widths, which only grow so scrolling doesn't jitter.
#[derive(Default)]
pub struct View {
    top: usize,
    left: usize,
    widths: HashMap<Id, usize>,
}

impl View {
    pub fn draw(&mut self, frame: &mut Frame, app: &mut App) {
        let area = frame.area();
        if area.height < 4 || area.width < 10 {
            return;
        }
        let header = app.has_header as usize;
        let height = area.height as usize - 2 - header;
        app.page = height;

        let total = app.table.rows();
        let cursor = app.cursor;
        self.top = self
            .top
            .max(header)
            .min(total.saturating_sub(1).max(header));
        if cursor.row >= header {
            self.top = self
                .top
                .clamp((cursor.row + 1).saturating_sub(height), cursor.row);
        }
        let body = self.top..(self.top + height).min(total);
        app.table.reveal_rows(body.clone());

        let app = &*app;
        let cols = app.table.cols();
        let mut row_numbers: Vec<usize> = (0..header.min(total)).collect();
        row_numbers.extend(body);
        let rows: Vec<_> = row_numbers
            .iter()
            .map(|&row| (row, app.table.row(row)))
            .collect();

        let gutter = total.max(1).to_string().len() + 1;
        let available = area.width as usize - gutter;
        let mut width_of = |col: usize| {
            let width = self.widths.entry(cols[col]).or_insert(1);
            for (_, row) in &rows {
                *width = (*width).max(row.preview(cols[col], PREVIEW_BYTES).width());
            }
            if let (Mode::Insert(input), true) = (&app.mode, col == cursor.col) {
                *width = (*width).max(input.value().width() + 1);
            }
            *width = (*width).min(MAX_COL_WIDTH);
            (*width).min(available)
        };

        self.left = self.left.min(cursor.col);
        let mut first = cursor.col;
        let mut used = width_of(first);
        while first > self.left {
            used += 1 + width_of(first - 1);
            if used > available {
                break;
            }
            first -= 1;
        }
        self.left = first;

        let selection = app.selection();
        let buffer = frame.buffer_mut();
        let mut caret = None;
        let mut cursor_width = 0;
        let mut x = gutter;
        for col in self.left..cols.len() {
            if x >= area.width as usize {
                break;
            }
            let full_width = width_of(col);
            let width = full_width.min(area.width as usize - x);
            let colour = Style::new().fg(RAINBOW[col % RAINBOW.len()]);
            if col == cursor.col {
                cursor_width = width;
            }
            for (y, (row_number, row)) in rows.iter().enumerate() {
                let mut style = colour;
                if *row_number < header {
                    style = style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
                }
                let at_cursor = (*row_number, col) == (cursor.row, cursor.col);
                if let (Mode::Insert(input), true) = (&app.mode, at_cursor) {
                    let offset = draw_input(buffer, x, y, width, input, style);
                    caret = Some(Position::new((x + offset) as u16, y as u16));
                    continue;
                }
                if at_cursor {
                    style = style.add_modifier(Modifier::REVERSED);
                } else if selection.contains(*row_number, col) {
                    style = style.bg(Color::DarkGray);
                    if col < selection.to.col && x + width < area.width as usize {
                        buffer[((x + width) as u16, y as u16)].set_bg(Color::DarkGray);
                    }
                }
                let text = printable(&row.preview(cols[col], PREVIEW_BYTES));
                draw_cell(buffer, x, y, width, &text, style);
            }
            x += full_width + 1;
        }

        let dim = Style::new().fg(Color::DarkGray);
        for (y, (row, _)) in rows.iter().enumerate() {
            if *row >= header {
                let number = format!("{:>1$}", row + 1 - header, gutter - 1);
                let style = if *row == cursor.row {
                    Style::new()
                } else {
                    dim
                };
                buffer.set_string(0, y as u16, number, style);
            }
        }

        let status_y = area.height as usize - 2;
        let bar = Style::new().add_modifier(Modifier::REVERSED);
        draw_cell(buffer, 0, status_y, area.width as usize, &status(app), bar);

        let above_status = Rect {
            height: area.height - 2,
            ..area
        };
        draw_key_hints(buffer, above_status, app.key_hints());

        let prompt_y = area.height as usize - 1;
        let prompt_width = area.width as usize - 1;
        let prompt = match &app.mode {
            Mode::Command(input) => Some((":", input)),
            Mode::Search(input) => Some(("/", input)),
            Mode::Normal | Mode::Select | Mode::Insert(_) | Mode::Sql => None,
        };
        if let Some((symbol, input)) = prompt {
            buffer.set_string(0, prompt_y as u16, symbol, Style::new());
            let offset = draw_input(buffer, 1, prompt_y, prompt_width, input, Style::new());
            caret = Some(Position::new((1 + offset) as u16, prompt_y as u16));
        } else if let Some(message) = &app.message {
            draw_cell(
                buffer,
                0,
                prompt_y,
                area.width as usize,
                &printable(message),
                Style::new(),
            );
        } else if let Some((_, row)) = rows.iter().find(|(row, _)| *row == cursor.row) {
            let text = printable(&row.preview(cols[cursor.col], PREVIEW_BYTES));
            if text.width() > cursor_width {
                draw_cell(buffer, 0, prompt_y, area.width as usize, &text, dim);
            }
        }
        if let Some(caret) = caret {
            frame.set_cursor_position(caret);
        }
        if let Mode::Sql = app.mode {
            app.editor.draw(frame, above_status);
        }
    }
}

fn status(app: &App) -> String {
    let mode = match app.mode {
        Mode::Normal => "NOR",
        Mode::Select => "SEL",
        Mode::Insert(_) => "INS",
        Mode::Command(_) => "CMD",
        Mode::Search(_) => "FND",
        Mode::Sql => "SQL",
    };
    let name = match &app.path {
        Some(path) => path.file_name().unwrap_or_default().to_string_lossy(),
        None => "[query]".into(),
    };
    let modified = if app.table.is_modified() { " [+]" } else { "" };
    let source = app.table.source();
    let header = app.has_header as usize;
    let rows = app.table.rows().saturating_sub(header);
    let indexing = if source.is_indexed() {
        String::new()
    } else {
        format!("+ (indexing {}%)", source.percent_indexed())
    };
    let row = if app.cursor.row < header {
        "header".to_string()
    } else {
        (app.cursor.row + 1 - header).to_string()
    };
    let selection = app.selection();
    let selected = match app.kind {
        Kind::Rows => format!(
            "  {} rows selected",
            selection.to.row - selection.from.row + 1
        ),
        Kind::Cols => format!(
            "  {} cols selected",
            selection.to.col - selection.from.col + 1
        ),
        Kind::Cells => String::new(),
    };
    let working = match (app.is_searching(), app.is_querying()) {
        (true, _) => "  searching, esc to cancel",
        (_, true) => "  querying, esc to cancel",
        _ => "",
    };
    format!(
        " {mode}  {name}{modified}  {row}:{}  {rows}{indexing} rows × {} cols{selected}{working}",
        app.cursor.col + 1,
        app.table.cols().len(),
    )
}

/// Draws a box in the bottom right, flowing sections into as many columns as the height needs.
fn draw_key_hints(buffer: &mut Buffer, area: Rect, sections: &[Section]) {
    if sections.is_empty() || area.height < 3 {
        return;
    }
    let max_height = area.height as usize - 2;
    let mut columns: Vec<Vec<(&str, &str)>> = vec![Vec::new()];
    for section in sections {
        let column = columns.last().map_or(0, Vec::len);
        if column > 0 && column + 1 + section.keys.len() > max_height {
            columns.push(Vec::new());
        }
        let column = columns.last_mut().expect("starts with one column");
        column.push((section.title, ""));
        column.extend(section.keys);
    }

    let widest = |column: &[(&str, &str)], text: fn(&(&str, &str)) -> usize| {
        column.iter().map(text).max().unwrap_or(0) + 1
    };
    let sizes: Vec<_> = columns
        .iter()
        .map(|column| {
            let keys = widest(
                column,
                |(keys, action)| if action.is_empty() { 0 } else { keys.width() },
            );
            (keys, keys + widest(column, |(_, action)| action.width()))
        })
        .collect();
    let height = columns
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .min(max_height) as u16
        + 2;
    let total: usize = sizes.iter().map(|(_, width)| width).sum();
    let width = (total + 3).min(area.width as usize) as u16;
    let popup = Rect::new(area.right() - width, area.bottom() - height, width, height);
    Clear.render(popup, buffer);
    let block = Block::bordered();
    let inner = block.inner(popup);
    block.render(popup, buffer);

    let mut x = inner.x + 1;
    for (column, (keys_width, width)) in columns.iter().zip(sizes) {
        for (&(keys, action), y) in column.iter().zip(inner.y..inner.bottom()) {
            let style = if action.is_empty() {
                Style::new().add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(Color::Cyan)
            };
            let action_x = x + keys_width as u16;
            for (x, text, style) in [(x, keys, style), (action_x, action, Style::new())] {
                let room = inner.right().saturating_sub(x) as usize;
                if room > 0 {
                    buffer.set_stringn(x, y, text, room, style);
                }
            }
        }
        x += width as u16;
    }
}

/// Replaces control characters so every character has a visible width.
fn printable(text: &str) -> String {
    let visible = |c: char| match c {
        '\n' => '⏎',
        '\t' => '→',
        c if c.is_control() => '·',
        c => c,
    };
    text.chars().map(visible).collect()
}

/// Draws text padded to `width`, ending in an ellipsis if it doesn't fit.
fn draw_cell(buffer: &mut Buffer, x: usize, y: usize, width: usize, text: &str, style: Style) {
    let (x, y) = (x as u16, y as u16);
    buffer.set_string(x, y, " ".repeat(width), style);
    if text.width() <= width {
        buffer.set_string(x, y, text, style);
    } else {
        let (end, _) = buffer.set_stringn(x, y, text, width - 1, style);
        buffer.set_string(end, y, "…", style);
    }
}

/// Draws the visible part of an input and returns the caret's offset within it.
fn draw_input(
    buffer: &mut Buffer,
    x: usize,
    y: usize,
    width: usize,
    input: &Input,
    style: Style,
) -> usize {
    let text = printable(input.value());
    let before_caret: String = text.chars().take(input.cursor()).collect();
    let scroll = (before_caret.width() + 1).saturating_sub(width);
    let mut skipped = 0;
    let visible: String = text
        .chars()
        .skip_while(|c| {
            let skip = skipped < scroll;
            skipped += if skip { c.width().unwrap_or(0) } else { 0 };
            skip
        })
        .collect();
    buffer.set_string(x as u16, y as u16, " ".repeat(width), style);
    buffer.set_stringn(x as u16, y as u16, visible, width, style);
    before_caret.width().saturating_sub(skipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{app, keys};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn screen(app: &mut App, view: &mut View, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| view.draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();
        let line = |y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        };
        (0..height)
            .map(|y| line(y).trim_end().to_string())
            .collect()
    }

    #[test]
    fn renders_compact_columns_with_pinned_header() {
        let content: String = (1..=20).map(|i| format!("{i},\"x\ny\"\n")).collect();
        let mut app = app(&format!("id,text\n{content}"));
        let mut view = View::default();
        assert_eq!(
            screen(&mut app, &mut view, 20, 5)[..3],
            ["   id text", " 1 1  x⏎y", " 2 2  x⏎y"]
        );
        keys(&mut app, "ge");
        assert_eq!(
            screen(&mut app, &mut view, 20, 5)[..3],
            ["   id text", "19 19 x⏎y", "20 20 x⏎y"]
        );
        keys(&mut app, "gg:header<ret>");
        assert_eq!(screen(&mut app, &mut view, 20, 5)[0], " 2 1  x⏎y");
    }

    #[test]
    fn scrolls_horizontally_to_the_cursor() {
        let mut app = app("aaaa,bbbb,cccc,dddd\n1,2,3,4\n");
        let mut view = View::default();
        keys(&mut app, "gl");
        assert_eq!(screen(&mut app, &mut view, 12, 5)[0], "  cccc dddd");
        keys(&mut app, "gh");
        assert_eq!(screen(&mut app, &mut view, 12, 5)[0], "  aaaa bbbb");
    }

    #[test]
    fn truncates_long_cells_and_shows_them_in_full_below() {
        let long = "z".repeat(50);
        let mut app = app(&format!("h\n{long}\n"));
        let lines = screen(&mut app, &mut View::default(), 60, 5);
        assert_eq!(lines[1], format!("1 {}…", "z".repeat(39)));
        assert_eq!(lines[4], long);
    }

    #[test]
    fn shows_keys_that_can_follow() {
        let mut app = app("a\n1\n");
        let mut shown = |typed: &str, width, height| {
            keys(&mut app, typed);
            screen(&mut app, &mut View::default(), width, height).join("\n")
        };
        assert!(shown("g", 80, 24).contains("last column"));
        assert!(!shown("g", 80, 24).contains("last column"));
        assert!(shown(":", 80, 24).contains("toggle header row"));
        let everything = shown("<esc>?", 80, 24);
        for (keys, action) in crate::keys::ALL.iter().flat_map(|section| section.keys) {
            assert!(
                everything.contains(keys) && everything.contains(action),
                "{keys} {action}"
            );
        }
        for (width, height) in [(10, 4), (10, 5), (30, 10)] {
            shown("", width, height);
        }
        assert!(!shown("?", 80, 24).contains("Commands"));
    }

    #[test]
    fn survives_tiny_and_empty_views() {
        let mut empty = app("");
        for (width, height) in [(1, 1), (10, 4), (80, 24)] {
            screen(&mut empty, &mut View::default(), width, height);
        }
        let mut app = app("héllo,日本語日本語\n1,2\n");
        keys(&mut app, "laxyz");
        for width in 10..30 {
            screen(&mut app, &mut View::default(), width, 6);
        }
    }
}
