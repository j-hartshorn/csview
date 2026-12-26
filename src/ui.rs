use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;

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
const GRID_PREVIEW_BYTES: usize = 512;
const CURSOR_PREVIEW_BYTES: usize = 4096;
const RAINBOW: [Color; 6] = [
    Color::Red,
    Color::Yellow,
    Color::Green,
    Color::Cyan,
    Color::Blue,
    Color::Magenta,
];
const PRINTABLE_ASCII: &str = " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~";

#[inline]
fn ascii_str(b: u8) -> &'static str {
    let i = (b - 0x20) as usize;
    &PRINTABLE_ASCII[i..i + 1]
}

#[inline]
fn is_printable_ascii(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b >= 0x20 && b < 0x7f)
}

#[inline]
fn display_width_capped(text: &str, cap: usize) -> usize {
    let bytes = text.as_bytes();
    if bytes.len() >= cap {
        if is_printable_ascii(&bytes[..cap]) {
            return cap;
        }
    } else if is_printable_ascii(bytes) {
        return bytes.len();
    }
    text.width().min(cap)
}

#[inline]
fn digit_count(n: usize) -> usize {
    if n == 0 {
        1
    } else {
        n.ilog10() as usize + 1
    }
}

/// Scroll position and column widths, which only grow so scrolling doesn't jitter.
#[derive(Default)]
pub struct View {
    top: usize,
    left: usize,
    source_widths: Vec<u8>,
    new_widths: HashMap<usize, u8>,
    decode_buf: String,
    cell_buf: String,
    status_buf: String,
    gutter_buf: String,
}

#[inline]
fn width_slot<'a>(
    source_widths: &'a mut Vec<u8>,
    new_widths: &'a mut HashMap<usize, u8>,
    id: Id,
) -> &'a mut u8 {
    match id {
        Id::Source(n) => {
            if n >= source_widths.len() {
                source_widths.resize(n + 1, 1);
            }
            &mut source_widths[n]
        }
        Id::New(n) => new_widths.entry(n).or_insert(1),
    }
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
        let source_cols = app.table.source_cols();
        let mut rows = Vec::with_capacity(header.min(total) + body.len());
        if header > 0 && total > 0 {
            rows.push((0, app.table.row(0)));
        }
        rows.extend(body.clone().zip(app.table.rows_in(body.clone())));
        let max_fields = rows
            .iter()
            .map(|(_, row)| row.source_field_count())
            .max()
            .unwrap_or(0);
        if max_fields > source_cols {
            drop(rows);
            app.table.reveal_cols(max_fields);
            rows = Vec::with_capacity(header.min(total) + body.len());
            if header > 0 && total > 0 {
                rows.push((0, app.table.row(0)));
            }
            rows.extend(body.clone().zip(app.table.rows_in(body)));
        }

        let app = &*app;
        let cols = app.table.cols();

        let gutter = digit_count(total.max(1)) + 1;
        let available = area.width as usize - gutter;

        self.left = self.left.min(cursor.col);
        let mut first = cursor.col;
        let mut used = self.measure_col(first, cols, &rows, app, available);
        while first > self.left {
            used += 1 + self.measure_col(first - 1, cols, &rows, app, available);
            if used > available {
                break;
            }
            first -= 1;
        }
        self.left = first;

        let selection = app.selection();
        let has_selection = selection.from != selection.to;
        let buffer = frame.buffer_mut();
        let mut caret = None;
        let mut cursor_width = 0;
        let mut cursor_row_idx = None;
        let mut cursor_maybe_overflow = false;
        let mut x = gutter;
        for col in self.left..cols.len() {
            if x >= area.width as usize {
                break;
            }
            let col_id = cols[col];
            // Columns `<= cursor.col` were already measured during the horizontal scroll pass.
            let full_width = if col <= cursor.col {
                (*width_slot(&mut self.source_widths, &mut self.new_widths, col_id) as usize)
                    .min(available)
            } else {
                self.measure_col(col, cols, &rows, app, available)
            };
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
                if at_cursor {
                    cursor_row_idx = Some(y);
                }
                if let (Mode::Insert(input), true) = (&app.mode, at_cursor) {
                    let offset = draw_input(buffer, x, y, width, input, style, &mut self.cell_buf);
                    caret = Some(Position::new((x + offset) as u16, y as u16));
                    continue;
                }
                if at_cursor {
                    style = style.add_modifier(Modifier::REVERSED);
                } else if has_selection && selection.contains(*row_number, col) {
                    style = style.bg(Color::DarkGray);
                    if col < selection.to.col && x + width < area.width as usize {
                        buffer[((x + width) as u16, y as u16)].set_bg(Color::DarkGray);
                    }
                }
                let text = row.preview_into(col_id, GRID_PREVIEW_BYTES, &mut self.decode_buf);
                let trunc = draw_cell(buffer, x, y, width, text, style, &mut self.cell_buf);
                if at_cursor && (trunc || text.len() >= GRID_PREVIEW_BYTES) {
                    cursor_maybe_overflow = true;
                }
            }
            x += full_width + 1;
        }

        let dim = Style::new().fg(Color::DarkGray);
        let num_width = gutter - 1;
        for (y, (row, _)) in rows.iter().enumerate() {
            if *row >= header {
                self.gutter_buf.clear();
                let _ = write!(self.gutter_buf, "{:>w$}", row + 1 - header, w = num_width);
                let style = if *row == cursor.row {
                    Style::new()
                } else {
                    dim
                };
                let start = buffer.index_of(0, y as u16);
                let bytes = self.gutter_buf.as_bytes();
                for (cell, &b) in buffer.content[start..start + bytes.len()].iter_mut().zip(bytes) {
                    cell.set_symbol(ascii_str(b)).set_style(style);
                }
            }
        }

        let status_y = area.height as usize - 2;
        let bar = Style::new().add_modifier(Modifier::REVERSED);
        write_status(app, &mut self.status_buf);
        draw_cell(
            buffer,
            0,
            status_y,
            area.width as usize,
            &self.status_buf,
            bar,
            &mut self.cell_buf,
        );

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
            let offset = draw_input(
                buffer,
                1,
                prompt_y,
                prompt_width,
                input,
                Style::new(),
                &mut self.cell_buf,
            );
            caret = Some(Position::new((1 + offset) as u16, prompt_y as u16));
        } else if let Some(message) = &app.message {
            draw_cell(
                buffer,
                0,
                prompt_y,
                area.width as usize,
                message,
                Style::new(),
                &mut self.cell_buf,
            );
        } else if cursor_maybe_overflow
            && let Some(idx) = cursor_row_idx
        {
            let (_, row) = &rows[idx];
            let preview_cap = (area.width as usize * 4).max(CURSOR_PREVIEW_BYTES);
            let preview = row.preview_into(cols[cursor.col], preview_cap, &mut self.decode_buf);
            let shown = printable_into(preview, &mut self.cell_buf);
            if display_width_capped(shown, cursor_width + 1) > cursor_width {
                draw_cell_printable(
                    buffer,
                    0,
                    prompt_y,
                    area.width as usize,
                    shown,
                    dim,
                );
            }
        }
        if let Some(caret) = caret {
            frame.set_cursor_position(caret);
        }
        if let Mode::Sql = app.mode {
            app.editor.draw(frame, above_status);
        }
    }

    fn measure_col(
        &mut self,
        col: usize,
        cols: &[Id],
        rows: &[(usize, crate::table::Row<'_>)],
        app: &App,
        available: usize,
    ) -> usize {
        let col_id = cols[col];
        let slot = width_slot(&mut self.source_widths, &mut self.new_widths, col_id);
        let mut w = *slot as usize;
        if w < MAX_COL_WIDTH {
            for (_, row) in rows {
                let text = row.preview_into(col_id, GRID_PREVIEW_BYTES, &mut self.decode_buf);
                let cw = display_width_capped(text, MAX_COL_WIDTH);
                if cw > w {
                    w = cw;
                    if w >= MAX_COL_WIDTH {
                        w = MAX_COL_WIDTH;
                        break;
                    }
                }
            }
            if let (Mode::Insert(input), true) = (&app.mode, col == app.cursor.col) {
                w = w.max(display_width_capped(input.value(), MAX_COL_WIDTH) + 1);
            }
            w = w.min(MAX_COL_WIDTH);
            *slot = w as u8;
        }
        w.min(available)
    }
}

fn write_status(app: &App, out: &mut String) {
    out.clear();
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
        None => Cow::Borrowed("[query]"),
    };
    let modified = if app.table.is_modified() { " [+]" } else { "" };
    let source = app.table.source();
    let header = app.has_header as usize;
    let rows = app.table.rows().saturating_sub(header);
    let _ = write!(out, " {mode}  {name}{modified}  ");
    if app.cursor.row < header {
        out.push_str("header");
    } else {
        let _ = write!(out, "{}", app.cursor.row + 1 - header);
    }
    let _ = write!(out, ":{}  {rows}", app.cursor.col + 1);
    if !source.is_indexed() {
        let _ = write!(out, "+ (indexing {}%)", source.percent_indexed());
    }
    let _ = write!(out, " rows × {} cols", app.table.cols().len());
    let selection = app.selection();
    match app.kind {
        Kind::Rows => {
            let _ = write!(
                out,
                "  {} rows selected",
                selection.to.row - selection.from.row + 1
            );
        }
        Kind::Cols => {
            let _ = write!(
                out,
                "  {} cols selected",
                selection.to.col - selection.from.col + 1
            );
        }
        Kind::Cells => {}
    }
    match (app.is_searching(), app.is_querying()) {
        (true, _) => out.push_str("  searching, esc to cancel"),
        (_, true) => out.push_str("  querying, esc to cancel"),
        _ => {}
    }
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

/// Returns `true` iff `text` contains any Unicode `Cc` control character
/// (`U+0000..=U+001F`, `U+007F`, or `U+0080..=U+009F` = UTF-8 `0xC2 0x80..=0x9F`).
#[inline]
fn has_control(text: &str) -> bool {
    let bytes = text.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b < 0x20 || b == 0x7f {
            return true;
        }
        if b == 0xc2 && bytes.get(i + 1).is_some_and(|&n| n <= 0x9f) {
            return true;
        }
    }
    false
}

/// Replaces control characters so every character has a visible width, borrowing `text`
/// directly when it contains no control characters.
fn printable_into<'a>(text: &'a str, buf: &'a mut String) -> &'a str {
    if !has_control(text) {
        return text;
    }
    buf.clear();
    buf.reserve(text.len());
    for c in text.chars() {
        buf.push(match c {
            '\n' => '⏎',
            '\t' => '→',
            c if c.is_control() => '·',
            c => c,
        });
    }
    buf.as_str()
}

/// Draws raw text (mapping control chars to visible glyphs), padded to `width`,
/// ending in an ellipsis if it doesn't fit. Returns `true` if truncated.
fn draw_cell(
    buffer: &mut Buffer,
    x: usize,
    y: usize,
    width: usize,
    text: &str,
    style: Style,
    scratch: &mut String,
) -> bool {
    let width = width.min((buffer.area.right() as usize).saturating_sub(x));
    if width == 0 {
        return !text.is_empty();
    }
    let bytes = text.as_bytes();
    if bytes.len() <= width {
        if is_printable_ascii(bytes) {
            let start = buffer.index_of(x as u16, y as u16);
            let row_cells = &mut buffer.content[start..start + width];
            for (cell, &b) in row_cells.iter_mut().zip(bytes) {
                cell.set_symbol(ascii_str(b)).set_style(style);
            }
            for cell in &mut row_cells[bytes.len()..] {
                cell.set_symbol(" ").set_style(style);
            }
            return false;
        }
    } else if is_printable_ascii(&bytes[..=width]) {
        let start = buffer.index_of(x as u16, y as u16);
        let row_cells = &mut buffer.content[start..start + width];
        let keep = width - 1;
        for (cell, &b) in row_cells[..keep].iter_mut().zip(&bytes[..keep]) {
            cell.set_symbol(ascii_str(b)).set_style(style);
        }
        row_cells[keep].set_symbol("…").set_style(style);
        return true;
    }

    let shown = printable_into(text, scratch);
    draw_cell_printable(buffer, x, y, width, shown, style)
}

/// Draws already-printable text padded to `width`, ending in `…` if wider than `width`.
fn draw_cell_printable(
    buffer: &mut Buffer,
    x: usize,
    y: usize,
    width: usize,
    shown: &str,
    style: Style,
) -> bool {
    let width = width.min((buffer.area.right() as usize).saturating_sub(x));
    if width == 0 {
        return !shown.is_empty();
    }
    let (x16, y16) = (x as u16, y as u16);
    // Every UTF-8 codepoint has display width <= its UTF-8 byte length, so `shown.len() <= width`
    // guarantees `shown.width() <= width` without scanning.
    let fits = shown.len() <= width || shown.width() <= width;
    let (end, truncated) = if fits {
        (buffer.set_stringn(x16, y16, shown, width, style).0, false)
    } else {
        let (end, _) = buffer.set_stringn(x16, y16, shown, width - 1, style);
        buffer[(end, y16)].set_symbol("…").set_style(style);
        (end + 1, true)
    };
    let filled = (end as usize).saturating_sub(x);
    if filled < width {
        let start = buffer.index_of(x16, y16);
        for cell in &mut buffer.content[start + filled..start + width] {
            cell.set_symbol(" ").set_style(style);
        }
    }
    truncated
}

/// Draws the visible part of an input and returns the caret's offset within it.
fn draw_input(
    buffer: &mut Buffer,
    x: usize,
    y: usize,
    width: usize,
    input: &Input,
    style: Style,
    scratch: &mut String,
) -> usize {
    let width = width.min((buffer.area.right() as usize).saturating_sub(x));
    if width == 0 {
        return 0;
    }
    let text = printable_into(input.value(), scratch);
    let caret_byte = text
        .char_indices()
        .nth(input.cursor())
        .map_or(text.len(), |(idx, _)| idx);
    let before_width = text[..caret_byte].width();
    let scroll = (before_width + 1).saturating_sub(width);
    let mut skipped = 0;
    let mut start_byte = text.len();
    for (idx, c) in text.char_indices() {
        if skipped >= scroll {
            start_byte = idx;
            break;
        }
        skipped += c.width().unwrap_or(0);
    }
    let visible = &text[start_byte..];
    let (x16, y16) = (x as u16, y as u16);
    let (end, _) = buffer.set_stringn(x16, y16, visible, width, style);
    let filled = (end as usize).saturating_sub(x);
    if filled < width {
        let start = buffer.index_of(x16, y16);
        for cell in &mut buffer.content[start + filled..start + width] {
            cell.set_symbol(" ").set_style(style);
        }
    }
    before_width.saturating_sub(skipped)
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

    #[test]
    fn renders_cjk_combining_marks_and_control_chars_accurately() {
        let cjk = "日本語テスト文字列".repeat(4); // width 72 > MAX_COL_WIDTH (40)
        let ctrl = "a\tb\x07c\nd";
        let combining = "e\u{0301}cafe\u{0301}";
        let csv = format!("cjk,ctrl,comb\n\"{cjk}\",\"{ctrl}\",{combining}\n");
        let mut app = app(&csv);
        let mut view = View::default();
        let lines = screen(&mut app, &mut view, 80, 6);
        // CJK column must be truncated with `…` at display width <= 40 without splitting a wide char.
        assert!(lines[1].contains('…'));
        // Control chars must map to `→`, `·`, `⏎`.
        assert!(lines[1].contains("a→b·c⏎d"), "line was: {}", lines[1]);
        // Combining marks must render cleanly.
        assert!(lines[1].contains("e\u{0301}cafe\u{0301}"), "line was: {}", lines[1]);
        // Bottom line shows full cursor CJK cell because it overflowed 40 cols
        // (ratatui stores a trailing " " spacer cell after each width-2 CJK glyph).
        assert_eq!(lines[5].replace(' ', ""), cjk);

        // Verify exact truncation padding when width-2 CJK doesn't fit at `width - 1`.
        let mut terminal = Terminal::new(TestBackend::new(10, 2)).unwrap();
        let mut scratch = String::new();
        terminal
            .draw(|f| {
                let buf = f.buffer_mut();
                let style = Style::new().add_modifier(Modifier::REVERSED);
                let trunc = draw_cell(buf, 0, 0, 4, "日本語", style, &mut scratch);
                assert!(trunc);
                // Cell 0..2 is '日', cell 2 is '…', cell 3 must be space with REVERSED style.
                assert_eq!(buf[(0, 0)].symbol(), "日");
                assert_eq!(buf[(2, 0)].symbol(), "…");
                assert_eq!(buf[(3, 0)].symbol(), " ");
                assert!(buf[(3, 0)].modifier.contains(Modifier::REVERSED));
            })
            .unwrap();
    }
}
