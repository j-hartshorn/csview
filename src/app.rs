use std::borrow::Cow;
use std::fs::{self, Permissions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use arboard::Clipboard;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tempfile::TempDir;
use tui_input::backend::crossterm::EventHandler;
use tui_input::{Input, InputRequest};

use crate::editor::Editor;
use crate::format::{CSV, Format};
use crate::keys::{self, Section};
use crate::query::Query;
use crate::search::{self, Pattern, Progress, Scope, Search};
use crate::table::Table;

const MAX_COPY_CELLS: usize = 5_000_000;

pub enum Mode {
    Normal,
    Select,
    Insert(Input),
    Command(Input),
    Search(Input),
    Sql,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Cells,
    Rows,
    Cols,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pos {
    pub row: usize,
    pub col: usize,
}

/// Inclusive bounds of the selection.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub from: Pos,
    pub to: Pos,
}

impl Rect {
    pub fn contains(&self, row: usize, col: usize) -> bool {
        (self.from.row..=self.to.row).contains(&row) && (self.from.col..=self.to.col).contains(&col)
    }

    fn cells(&self) -> usize {
        let rows = self.to.row - self.from.row + 1;
        rows.saturating_mul(self.to.col - self.from.col + 1)
    }
}

struct Register {
    kind: Kind,
    /// Where the data was copied from, so new rows and columns stay aligned with it.
    origin: Pos,
    data: Vec<Vec<String>>,
    text: String,
}

enum ClipboardSlot {
    Uninit,
    Ready(Clipboard),
    Disabled,
}

pub struct App {
    pub table: Table,
    /// `None` for query results, which have no file until saved.
    pub path: Option<PathBuf>,
    pub mode: Mode,
    pub kind: Kind,
    pub cursor: Pos,
    pub has_header: bool,
    pub message: Option<String>,
    pub page: usize,
    pub should_quit: bool,
    /// Kept while the file is open, so a query can be refined after viewing its result.
    pub editor: Editor,
    anchor: Pos,
    count: Option<usize>,
    /// A prefix key waiting for the key that completes it: `g`, `]` or `[`.
    pending: Option<char>,
    show_keys: bool,
    register: Option<Register>,
    clipboard: ClipboardSlot,
    modified_at: Option<SystemTime>,
    /// Declared before `query_file` so running queries are interrupted before temp dirs drop.
    query: Option<Query>,
    query_file: Option<(TempDir, PathBuf)>,
    pattern: Option<Pattern>,
    search: Option<Search>,
}

impl App {
    pub fn new(
        table: Table,
        path: Option<PathBuf>,
        has_header: bool,
        clipboard: Option<Clipboard>,
    ) -> Self {
        let start = Pos {
            row: has_header as usize,
            col: 0,
        };
        Self {
            table,
            modified_at: path.as_deref().and_then(modified_at),
            path,
            mode: Mode::Normal,
            kind: Kind::Cells,
            cursor: start,
            has_header,
            message: None,
            page: 1,
            should_quit: false,
            editor: Editor::default(),
            anchor: start,
            count: None,
            pending: None,
            show_keys: false,
            register: None,
            clipboard: match clipboard {
                Some(c) => ClipboardSlot::Ready(c),
                None => ClipboardSlot::Disabled,
            },
            query: None,
            query_file: None,
            pattern: None,
            search: None,
        }
    }

    /// Defers system clipboard initialization until the first copy or paste.
    pub fn with_lazy_clipboard(mut self) -> Self {
        if matches!(self.clipboard, ClipboardSlot::Disabled) {
            self.clipboard = ClipboardSlot::Uninit;
        }
        self
    }

    fn clipboard_mut(&mut self) -> Option<&mut Clipboard> {
        if matches!(self.clipboard, ClipboardSlot::Uninit) {
            self.clipboard = match Clipboard::new() {
                Ok(c) => ClipboardSlot::Ready(c),
                Err(_) => ClipboardSlot::Disabled,
            };
        }
        match &mut self.clipboard {
            ClipboardSlot::Ready(c) => Some(c),
            ClipboardSlot::Uninit | ClipboardSlot::Disabled => None,
        }
    }

    /// The keys to show in a popup: what can follow a prefix, or everything after `?`.
    pub fn key_hints(&self) -> &'static [Section] {
        match self.mode {
            Mode::Command(_) => &[keys::COMMANDS],
            _ if self.pending == Some('g') => &[keys::GOTO],
            _ if self.pending == Some(']') => &[keys::NEXT_BLANK],
            _ if self.pending == Some('[') => &[keys::NEXT_FILLED],
            _ if self.show_keys => keys::ALL,
            _ => &[],
        }
    }

    pub fn is_querying(&self) -> bool {
        self.query.is_some()
    }

    /// Returns a finished query's result as a new app, or reports its error.
    pub fn take_query_result(&mut self) -> Option<App> {
        let query = self.query.take_if(|query| query.is_finished())?;
        match query.finish_with_file() {
            Ok(output) => {
                if let Mode::Sql = self.mode {
                    self.mode = Mode::Normal;
                }
                let mut result = App::new(Table::new(output.source), None, true, None);
                result.query_file = output.backing;
                result.take_clipboard(self);
                Some(result)
            }
            Err(error) => {
                let error = error.to_string();
                self.message = error.split("\n\nLINE").next().map(String::from);
                None
            }
        }
    }

    pub fn take_clipboard(&mut self, from: &mut App) {
        self.register = from.register.take();
        self.clipboard = std::mem::replace(&mut from.clipboard, ClipboardSlot::Disabled);
    }

    pub fn selection(&self) -> Rect {
        let (a, b) = (self.anchor, self.cursor);
        let mut from = Pos {
            row: a.row.min(b.row),
            col: a.col.min(b.col),
        };
        let mut to = Pos {
            row: a.row.max(b.row),
            col: a.col.max(b.col),
        };
        match self.kind {
            Kind::Cells => {}
            Kind::Rows => (from.col, to.col) = (0, self.last_col()),
            Kind::Cols => (from.row, to.row) = (0, self.last_row()),
        }
        Rect { from, to }
    }

    pub fn handle(&mut self, event: &Event) {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                self.message = None;
                self.search = None;
                match self.mode {
                    Mode::Insert(_) => self.insert_key(event, key),
                    Mode::Command(_) | Mode::Search(_) => self.prompt_key(event, key),
                    Mode::Sql => self.editor_key(event, key),
                    Mode::Normal | Mode::Select => self.normal_key(key),
                }
            }
            Event::Paste(text) => match &mut self.mode {
                Mode::Insert(input) | Mode::Command(input) | Mode::Search(input) => {
                    for c in normalize_newlines(text).chars() {
                        input.handle(InputRequest::InsertChar(c));
                    }
                }
                Mode::Sql => self.editor.paste(text),
                Mode::Normal | Mode::Select => {
                    self.message = None;
                    self.search = None;
                    self.paste(external_register(text), true);
                }
            },
            _ => {}
        }
    }

    fn normal_key(&mut self, key: &KeyEvent) {
        if std::mem::take(&mut self.show_keys)
            && matches!(key.code, KeyCode::Esc | KeyCode::Char('?'))
        {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if let KeyCode::Char(c @ '0'..='9') = key.code
            && (c != '0' || self.count.is_some())
        {
            let digit = c as usize - '0' as usize;
            self.count = Some(
                self.count
                    .unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add(digit),
            );
            return;
        }
        let typed_count = self.count.take();
        let count = typed_count.unwrap_or(1);
        let Pos { row, col } = self.cursor;

        match self.pending.take() {
            None => {}
            Some('g') => {
                match key.code {
                    KeyCode::Char('g') => self.go_to_row(typed_count.unwrap_or(1)),
                    KeyCode::Char('e') => self.move_to(self.last_row(), col),
                    KeyCode::Char('h') => self.move_to(row, 0),
                    KeyCode::Char('l') => self.move_to(row, self.last_col()),
                    _ => {}
                }
                return;
            }
            Some(bracket) => return self.go_to_blank(bracket == ']', key.code),
        }

        match key.code {
            KeyCode::Char('d') if ctrl => self.move_to(row.saturating_add(self.page / 2), col),
            KeyCode::Char('u') if ctrl => self.move_to(self.up(self.page / 2), col),
            KeyCode::Char('f') if ctrl => self.move_to(row.saturating_add(self.page), col),
            KeyCode::Char('b') if ctrl => self.move_to(self.up(self.page), col),
            KeyCode::PageDown => self.move_to(row.saturating_add(self.page), col),
            KeyCode::PageUp => self.move_to(self.up(self.page), col),
            _ if ctrl => {}
            KeyCode::Char('h') | KeyCode::Left => self.move_to(row, col.saturating_sub(count)),
            KeyCode::Char('l') | KeyCode::Right => self.move_to(row, col.saturating_add(count)),
            KeyCode::Char('k') | KeyCode::Up => self.move_to(row.saturating_sub(count), col),
            KeyCode::Char('j') | KeyCode::Down => self.move_to(row.saturating_add(count), col),
            KeyCode::Home => self.move_to(row, 0),
            KeyCode::End => self.move_to(row, self.last_col()),
            KeyCode::Char(prefix @ ('g' | ']' | '[')) => {
                self.pending = Some(prefix);
                self.count = typed_count;
            }
            KeyCode::Char('v') => {
                self.mode = match self.mode {
                    Mode::Select => Mode::Normal,
                    _ => Mode::Select,
                }
            }
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.cancel_query();
            }
            KeyCode::Char('x') => self.select_lines(Kind::Rows, count),
            KeyCode::Char('X') => self.select_lines(Kind::Cols, count),
            KeyCode::Char('%') => {
                self.kind = Kind::Rows;
                self.anchor = Pos { row: 0, col };
                self.cursor.row = self.last_row();
            }
            KeyCode::Char(';') => self.collapse(),
            KeyCode::Char(':') => self.mode = Mode::Command(Input::default()),
            KeyCode::Char('?') => self.show_keys = true,
            KeyCode::Char('/') => self.mode = Mode::Search(Input::default()),
            KeyCode::Char('n') => self.start_search(true),
            KeyCode::Char('N') => self.start_search(false),
            KeyCode::Char('i') => self.start_insert(|text| Input::new(text).with_cursor(0)),
            KeyCode::Char('a') => self.start_insert(Input::new),
            KeyCode::Char('c') => self.start_insert(|_| Input::default()),
            KeyCode::Char('o') => self.open(true),
            KeyCode::Char('O') => self.open(false),
            KeyCode::Char('y') => match self.copy() {
                Ok(()) => self.mode = Mode::Normal,
                Err(error) => self.message = Some(error.to_string()),
            },
            KeyCode::Char('d') => self.delete(),
            KeyCode::Char('p') => self.paste_clipboard(true),
            KeyCode::Char('P') => self.paste_clipboard(false),
            KeyCode::Char('u') => {
                if !self.table.undo() {
                    self.message = Some("Already at oldest change".into());
                }
                self.clamp();
            }
            KeyCode::Char('U') => {
                if !self.table.redo() {
                    self.message = Some("Already at newest change".into());
                }
                self.clamp();
            }
            _ => {}
        }
    }

    fn insert_key(&mut self, event: &Event, key: &KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => self.finish_insert(),
            KeyCode::Tab => {
                self.finish_insert();
                if self.cursor.col < self.last_col() {
                    self.move_to(self.cursor.row, self.cursor.col + 1);
                    self.start_insert(Input::new);
                }
            }
            _ => {
                if let Mode::Insert(input) = &mut self.mode {
                    input.handle_event(event);
                }
            }
        }
    }

    fn prompt_key(&mut self, event: &Event, key: &KeyEvent) {
        let (Mode::Command(input) | Mode::Search(input)) = &mut self.mode else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Backspace if input.value().is_empty() => self.mode = Mode::Normal,
            KeyCode::Enter => {
                let result = match std::mem::replace(&mut self.mode, Mode::Normal) {
                    Mode::Search(input) => self.set_pattern(input.value()),
                    Mode::Command(input) => self.run_command(input.value().trim()),
                    Mode::Normal | Mode::Select | Mode::Insert(_) | Mode::Sql => Ok(()),
                };
                if let Err(error) = result {
                    self.message = Some(format!("{error:#}"));
                }
            }
            _ => {
                input.handle_event(event);
            }
        }
    }

    fn set_pattern(&mut self, pattern: &str) -> Result<()> {
        if !pattern.is_empty() {
            self.pattern = Some(search::compile(pattern)?);
        }
        self.start_search(true);
        Ok(())
    }

    fn go_to_blank(&mut self, blank: bool, direction: KeyCode) {
        static BLANK_RE: OnceLock<Pattern> = OnceLock::new();
        static FILLED_RE: OnceLock<Pattern> = OnceLock::new();
        let (scope, forward) = match direction {
            KeyCode::Char('h') | KeyCode::Left => (Scope::Row, false),
            KeyCode::Char('l') | KeyCode::Right => (Scope::Row, true),
            KeyCode::Char('k') | KeyCode::Up => (Scope::Col, false),
            KeyCode::Char('j') | KeyCode::Down => (Scope::Col, true),
            _ => return,
        };
        let pattern = if blank {
            BLANK_RE.get_or_init(|| search::compile(r"^\s*$").expect("pattern is valid"))
        } else {
            FILLED_RE.get_or_init(|| search::compile(r"\S").expect("pattern is valid"))
        };
        self.search = Some(Search::new(pattern.clone(), forward, self.cursor).within(scope));
    }

    fn start_search(&mut self, forward: bool) {
        match &self.pattern {
            Some(regex) => self.search = Some(Search::new(regex.clone(), forward, self.cursor)),
            None => self.message = Some("No search pattern, / to set one".into()),
        }
    }

    pub fn is_searching(&self) -> bool {
        self.search.is_some()
    }

    pub fn continue_search(&mut self) {
        let Some(search) = &mut self.search else {
            return;
        };
        match search.advance(&self.table) {
            Progress::Pending => return,
            Progress::NotFound => self.message = Some("No match".into()),
            Progress::Found { at, wrapped } => {
                self.move_to(at.row, at.col);
                if wrapped {
                    self.message = Some("Wrapped around the file".into());
                }
            }
        }
        self.search = None;
    }

    fn run_command(&mut self, command: &str) -> Result<()> {
        if let Some(args) = command.strip_prefix("s/") {
            return self.replace(args);
        }
        let (name, arg) = command.split_once(' ').unwrap_or((command, ""));
        let target = Some(arg.trim())
            .filter(|arg| !arg.is_empty())
            .map(Path::new);
        match name {
            "" => {}
            "w" | "write" => self.save(target, false)?,
            "w!" | "write!" => self.save(target, true)?,
            "q" | "quit" if self.table.is_modified() => bail!("Unsaved changes, :q! to discard"),
            "q" | "quit" | "q!" | "quit!" => self.should_quit = true,
            "wq" | "x" | "wq!" | "x!" => {
                self.save(None, name.ends_with('!'))?;
                self.should_quit = true;
            }
            "sql" if arg.trim().is_empty() => self.mode = Mode::Sql,
            "sql" => self.start_query(arg.trim())?,
            "header" => {
                self.has_header = !self.has_header;
            }
            _ => match name.parse() {
                Ok(row) => self.go_to_row(row),
                Err(_) => bail!("Unknown command: {name}"),
            },
        }
        Ok(())
    }

    fn replace(&mut self, args: &str) -> Result<()> {
        let parts = split_slashes(args);
        let (pattern, replacement) = match parts.as_slice() {
            [find, replace, end] if !find.is_empty() && end.is_empty() => (find, replace),
            _ => bail!("Use :s/find/replace/"),
        };
        let regex = search::compile_for_replace(pattern)?;
        if self.table.rows() == 0 {
            bail!("Nothing to replace");
        }
        if !self.table.source().is_indexed() {
            bail!("Still indexing, try again shortly");
        }
        if self.kind == Kind::Rows {
            let Rect { from, to } = self.selection();
            self.table.reveal_rows(from.row..to.row + 1);
        }
        let Rect { from, to } = self.selection();
        let count = self.table.replace(
            from.row..to.row + 1,
            from.col..to.col + 1,
            &regex,
            replacement,
        )?;
        self.message = Some(match count {
            0 => "No match in selection".into(),
            1 => "Replaced in 1 cell".into(),
            _ => format!("Replaced in {count} cells"),
        });
        Ok(())
    }

    fn editor_key(&mut self, event: &Event, key: &KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                if !self.cancel_query() {
                    self.mode = Mode::Normal;
                }
            }
            KeyCode::Char('r') if ctrl => {
                if let Err(error) = self.start_query(self.editor.text().trim()) {
                    self.message = Some(error.to_string());
                }
            }
            _ => self.editor.input(event),
        }
    }

    fn cancel_query(&mut self) -> bool {
        let was_running = self.query.take().is_some();
        if was_running {
            self.message = Some("Query cancelled".into());
        }
        was_running
    }

    fn start_query(&mut self, sql: &str) -> Result<()> {
        if sql.is_empty() {
            bail!("Nothing to run");
        }
        if self.query.is_some() {
            bail!("A query is already running, esc to cancel it");
        }
        let file = if self.table.is_modified() {
            None
        } else if let Some(path) = self.path.as_deref() {
            (modified_at(path) == self.modified_at).then_some(path)
        } else {
            self.query_file.as_ref().map(|(_, path)| path.as_path())
        };
        self.query = Some(Query::start(&self.table, file, self.has_header, sql)?);
        Ok(())
    }

    fn save(&mut self, target: Option<&Path>, force: bool) -> Result<()> {
        let Some(path) = target.or(self.path.as_deref()) else {
            bail!("No file name, use :w path");
        };
        let path = path.to_path_buf();
        let path = path.canonicalize().unwrap_or(path);
        let is_own_file = self.path.as_ref() == Some(&path);
        if !force && is_own_file && modified_at(&path) != self.modified_at {
            bail!("File changed on disk, :w! to overwrite");
        }
        if !force && !is_own_file && path.exists() {
            bail!("{} exists, :w! to overwrite", path.display());
        }
        write_atomically(&self.table, &path)
            .with_context(|| format!("cannot save {}", path.display()))?;
        if is_own_file {
            self.table.mark_saved();
            self.modified_at = modified_at(&path);
        }
        self.message = Some(format!("Wrote {}", path.display()));
        Ok(())
    }

    fn last_row(&self) -> usize {
        self.table.rows().saturating_sub(1)
    }

    fn last_col(&self) -> usize {
        self.table.cols().len() - 1
    }

    /// Paging up stops at the first data row, leaving the header to `k`.
    fn up(&self, count: usize) -> usize {
        let first = (self.has_header as usize).min(self.cursor.row);
        self.cursor.row.saturating_sub(count).max(first)
    }

    fn go_to_row(&mut self, number: usize) {
        let row = if self.has_header {
            number.max(1)
        } else {
            number.saturating_sub(1)
        };
        self.move_to(row, self.cursor.col);
    }

    fn move_to(&mut self, row: usize, col: usize) {
        self.cursor = Pos {
            row: row.min(self.last_row()),
            col: col.min(self.last_col()),
        };
        if !matches!(self.mode, Mode::Select) {
            self.collapse();
        }
    }

    fn collapse(&mut self) {
        self.kind = Kind::Cells;
        self.anchor = self.cursor;
    }

    fn clamp(&mut self) {
        self.mode = Mode::Normal;
        self.move_to(self.cursor.row, self.cursor.col);
    }

    fn select_lines(&mut self, kind: Kind, count: usize) {
        let mut extend = count - 1;
        if self.kind == kind {
            extend = count;
        } else {
            self.kind = kind;
            if !matches!(self.mode, Mode::Select) {
                self.anchor = self.cursor;
            }
        }
        let Pos { row, col } = &mut self.cursor;
        match kind {
            Kind::Rows => {
                *row = row
                    .saturating_add(extend)
                    .min(self.table.rows().saturating_sub(1))
            }
            Kind::Cols => *col = col.saturating_add(extend).min(self.table.cols().len() - 1),
            Kind::Cells => {}
        }
    }

    fn start_insert(&mut self, input: impl FnOnce(String) -> Input) {
        if self.table.rows() == 0 {
            self.message = Some("No rows, o to add one".into());
            return;
        }
        self.collapse();
        self.mode = Mode::Insert(input(self.table.text(self.cursor.row, self.cursor.col)));
    }

    fn finish_insert(&mut self) {
        if let Mode::Insert(input) = std::mem::replace(&mut self.mode, Mode::Normal) {
            let Pos { row, col } = self.cursor;
            let col_id = self.table.cols()[col];
            if self.table.row(row).text(col_id).as_ref() != input.value() {
                self.table.set(row, col, input.value().to_string());
            }
        }
    }

    fn open(&mut self, after: bool) {
        let at = self.insertion_point(self.kind, after);
        let blank = vec![vec![String::new()]];
        self.mode = Mode::Normal;
        if self.kind == Kind::Cols {
            if self.table.rows() == 0 {
                self.message = Some("No rows, o to add one".into());
                return;
            }
            self.table.insert_cols(at, 0, blank);
            self.move_to(0, at);
        } else {
            self.table.insert_rows(at, 0, blank);
            self.move_to(at, 0);
        }
        self.start_insert(Input::new);
    }

    fn insertion_point(&self, kind: Kind, after: bool) -> usize {
        let Rect { from, to } = self.selection();
        match (kind, after) {
            (Kind::Cols, true) => to.col + 1,
            (Kind::Cols, false) => from.col,
            (_, true) => (to.row + 1).min(self.table.rows()),
            (_, false) => from.row,
        }
    }

    fn copy(&mut self) -> Result<()> {
        let rect = self.selection();
        if self.table.rows() == 0 {
            bail!("Nothing to copy");
        }
        if self.kind == Kind::Cols && !self.table.source().is_indexed() {
            bail!("Still indexing, try again shortly");
        }
        if rect.cells() > MAX_COPY_CELLS {
            bail!("Selection is too large to copy ({} cells)", rect.cells());
        }
        let cols = &self.table.cols()[rect.from.col..=rect.to.col];
        let row_count = rect.to.row - rect.from.row + 1;
        let mut data = Vec::with_capacity(row_count);
        for row in self.table.rows_in(rect.from.row..rect.to.row + 1) {
            let mut cells = Vec::with_capacity(cols.len());
            for &col in cols {
                cells.push(row.text(col).into_owned());
            }
            data.push(cells);
        }
        let text = match data.as_slice() {
            [row] if row.len() == 1 => row[0].clone(),
            _ => to_csv(&data)?,
        };
        let message = format!("Copied {} × {}", data.len(), cols.len());
        self.message = Some(match self.clipboard_mut().map(|c| c.set_text(&text)) {
            Some(Err(error)) => format!("{message} (not to the system clipboard: {error})"),
            _ => message,
        });
        self.register = Some(Register {
            kind: self.kind,
            origin: rect.from,
            data,
            text,
        });
        Ok(())
    }

    fn delete(&mut self) {
        let rect = self.selection();
        let (rows, cols) = (
            rect.from.row..rect.to.row + 1,
            rect.from.col..rect.to.col + 1,
        );
        if self.table.rows() == 0 {
            return;
        }
        if self.kind == Kind::Cols && cols.len() == self.table.cols().len() {
            self.message = Some("Cannot delete every column".into());
            return;
        }
        if let Err(error) = self.copy() {
            if self.kind == Kind::Cells {
                self.message = Some(error.to_string());
                return;
            }
            self.message = Some(format!("Deleted without copying: {error}"));
        }
        match self.kind {
            Kind::Rows => self.table.delete_rows(rows),
            Kind::Cols => self.table.delete_cols(cols),
            Kind::Cells => {
                let blank = vec![vec![String::new(); cols.len()]; rows.len()];
                self.table.overwrite(rows.start, cols.start, blank);
            }
        }
        self.mode = Mode::Normal;
        self.move_to(rect.from.row, rect.from.col.min(self.cursor.col));
    }

    fn paste_clipboard(&mut self, after: bool) {
        let clipboard = self.clipboard_mut().and_then(|c| c.get_text().ok());
        let register = match (clipboard, self.register.take()) {
            (Some(text), Some(own)) if text == own.text => own,
            (Some(text), _) => external_register(&text),
            (None, Some(own)) => own,
            (None, None) => {
                self.message = Some("Nothing to paste".into());
                return;
            }
        };
        self.paste(register, after);
    }

    fn paste(&mut self, register: Register, after: bool) {
        let kind = if self.kind == Kind::Cells {
            register.kind
        } else {
            self.kind
        };
        let data = register.data.clone();
        let height = data.len();
        let start = self.selection().from;
        let origin = register.origin;
        self.register = Some(register);

        let overwritten_from = match kind {
            Kind::Rows => None,
            Kind::Cols => Some(origin.row),
            Kind::Cells => Some(start.row),
        };
        let grows = overwritten_from.is_some_and(|row| row + height > self.table.rows());
        if grows && !self.table.source().is_indexed() {
            self.message = Some("Still indexing, try again shortly".into());
            return;
        }
        self.mode = Mode::Normal;
        match kind {
            Kind::Rows => {
                let at = self.insertion_point(kind, after);
                self.table.insert_rows(at, origin.col, data);
                self.move_to(at, self.cursor.col);
            }
            Kind::Cols => {
                let at = self.insertion_point(kind, after);
                self.table.insert_cols(at, origin.row, data);
                self.move_to(self.cursor.row, at);
            }
            Kind::Cells => {
                self.table.overwrite(start.row, start.col, data);
                self.move_to(start.row, start.col);
            }
        }
    }
}

/// Splits on `/`, with `\/` for a literal slash. Other escapes are left for the regex.
fn split_slashes(text: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        let part = parts.last_mut().expect("never empty");
        match c {
            '/' => parts.push(String::new()),
            '\\' => match chars.next() {
                Some('/') => part.push('/'),
                next => part.extend([c].into_iter().chain(next)),
            },
            _ => part.push(c),
        }
    }
    parts
}

fn to_csv(data: &[Vec<String>]) -> Result<String> {
    let est: usize = data
        .iter()
        .map(|row| row.iter().map(|s| s.len() + 1).sum::<usize>())
        .sum();
    let mut out = String::with_capacity(est);
    let delim = CSV.delimiter as char;
    let quote_byte = CSV.quote.unwrap();
    let quote_char = quote_byte as char;
    for (r, row) in data.iter().enumerate() {
        if r > 0 {
            out.push('\n');
        }
        for (c, value) in row.iter().enumerate() {
            if c > 0 {
                out.push(delim);
            }
            let needs_quote = value
                .bytes()
                .any(|b| b == CSV.delimiter || b == b'\n' || b == b'\r' || b == quote_byte);
            if !needs_quote {
                out.push_str(value);
            } else {
                out.push(quote_char);
                let mut rest = value.as_str();
                while let Some(i) = rest.find(quote_char) {
                    out.push_str(&rest[..i]);
                    out.push(quote_char);
                    out.push(quote_char);
                    rest = &rest[i + 1..];
                }
                out.push_str(rest);
                out.push(quote_char);
            }
        }
    }
    Ok(out)
}

fn normalize_newlines(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

fn external_register(text: &str) -> Register {
    let text = normalize_newlines(text).into_owned();
    let delimiter = Format::sniff_delimiter(text.as_bytes(), CSV.quote);
    let data = Format { delimiter, ..CSV }.parse(&text);
    Register {
        kind: Kind::Cells,
        origin: Pos::default(),
        data,
        text,
    }
}

fn modified_at(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn write_atomically(table: &Table, path: &Path) -> Result<()> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::Builder::new()
        .prefix(".csview-")
        .permissions(Permissions::from_mode(0o666))
        .tempfile_in(dir)?;
    let mut out = BufWriter::with_capacity(1 << 20, file.as_file_mut());
    table.write(&mut out)?;
    out.flush()?;
    drop(out);
    if let Ok(existing) = fs::metadata(path) {
        file.as_file().set_permissions(existing.permissions())?;
    }
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::source::Source;
    use crate::table::tests::{output, table};

    pub fn app(content: &str) -> App {
        App::new(table(content), None, true, None)
    }

    /// Types keys; `<esc>`, `<ret>` and `<tab>` are special.
    pub fn keys(app: &mut App, keys: &str) {
        let mut rest = keys;
        while let Some(c) = rest.chars().next() {
            let named = [
                ("<esc>", KeyCode::Esc),
                ("<ret>", KeyCode::Enter),
                ("<tab>", KeyCode::Tab),
            ];
            let (code, len) = named
                .iter()
                .find(|(name, _)| rest.starts_with(name))
                .map_or((KeyCode::Char(c), c.len_utf8()), |(name, code)| {
                    (*code, name.len())
                });
            app.handle(&Event::Key(KeyEvent::from(code)));
            rest = &rest[len..];
        }
    }

    fn after(content: &str, typed: &str) -> String {
        let mut app = app(content);
        keys(&mut app, typed);
        output(&app.table)
    }

    const ABC: &str = "a,b,c\n1,2,3\n4,5,6\n";

    #[test]
    fn edits_cells() {
        assert_eq!(after(ABC, "lcnew<esc>"), "a,b,c\n1,new,3\n4,5,6\n");
        assert_eq!(after(ABC, "ax<ret>jiy<esc>"), "a,b,c\n1x,2,3\ny4,5,6\n");
        assert_eq!(after(ABC, "cx<tab>y<tab>z<tab>"), "a,b,c\nx,2y,3z\n4,5,6\n");
        assert_eq!(after(ABC, "kcname<esc>"), "name,b,c\n1,2,3\n4,5,6\n");
    }

    #[test]
    fn opens_rows_and_columns() {
        assert_eq!(after(ABC, "onew<esc>"), "a,b,c\n1,2,3\nnew,,\n4,5,6\n");
        assert_eq!(after(ABC, "Onew<esc>"), "a,b,c\nnew,,\n1,2,3\n4,5,6\n");
        assert_eq!(after(ABC, "Xonew<esc>"), "a,new,b,c\n1,,2,3\n4,,5,6\n");
        assert_eq!(after(ABC, "XOnew<esc>"), "new,a,b,c\n,1,2,3\n,4,5,6\n");
        assert_eq!(after("", "ohi<esc>"), "hi\n");
    }

    #[test]
    fn deletes_by_selection_kind() {
        assert_eq!(after(ABC, "xd"), "a,b,c\n4,5,6\n");
        assert_eq!(after(ABC, "XXd"), "c\n3\n6\n");
        assert_eq!(after(ABC, "vjld"), "a,b,c\n,,3\n,,6\n");
        assert_eq!(after(ABC, "%d"), "");
        assert_eq!(after(ABC, "3Xd"), ABC);
    }

    #[test]
    fn pastes_rows_columns_and_ranges() {
        assert_eq!(after(ABC, "xyjp"), "a,b,c\n1,2,3\n4,5,6\n1,2,3\n");
        assert_eq!(after(ABC, "XyglP"), "a,b,a,c\n1,2,1,3\n4,5,4,6\n");
        assert_eq!(after(ABC, "vlyjp"), "a,b,c\n1,2,3\n4,1,2\n");
        assert_eq!(after(ABC, "vlyjxp"), "a,b,c\n1,2,3\n4,5,6\n1,2,\n");
        assert_eq!(after(ABC, "vjyXp"), "a,,b,c\n1,1,2,3\n4,4,5,6\n");
    }

    #[test]
    fn copies_ranges_as_csv() {
        let mut app = app("a,b\n\"x,y\",2\n3,4\n");
        keys(&mut app, "vjly");
        assert_eq!(app.register.as_ref().unwrap().text, "\"x,y\",2\n3,4");
        keys(&mut app, "gggh");
        keys(&mut app, "y");
        assert_eq!(app.register.as_ref().unwrap().text, "x,y");
    }

    #[test]
    fn terminal_paste_accepts_spreadsheet_text() {
        let mut app = app(ABC);
        app.handle(&Event::Paste("x\ty\r\nz\tw\r\n".into()));
        assert_eq!(output(&app.table), "a,b,c\nx,y,3\nz,w,6\n");
    }

    #[test]
    fn goes_to_rows_with_counts() {
        let mut app = app(&"r\n".repeat(100));
        for (typed, row) in [
            ("10gg", 10),
            ("5j", 15),
            (":42<ret>", 42),
            ("ge", 99),
            ("gg", 1),
            ("k", 0),
        ] {
            keys(&mut app, typed);
            assert_eq!(app.cursor.row, row, "{typed}");
        }
    }

    #[test]
    fn searches_cells_in_both_directions() {
        let content = "id,name\n1,\"say \"\"hi\"\"\"\n2,Bob\n3,bobby\n";
        let mut app = app(content);
        let mut find = |typed: &str| {
            keys(&mut app, typed);
            while app.is_searching() {
                app.continue_search();
            }
            (
                app.cursor.row,
                app.cursor.col,
                app.message.clone().unwrap_or_default(),
            )
        };
        let wrapped = "Wrapped around the file";
        assert_eq!(find("/bob<ret>"), (2, 1, "".into()));
        assert_eq!(find("n"), (3, 1, "".into()));
        assert_eq!(find("n"), (2, 1, wrapped.into()));
        assert_eq!(find("N"), (3, 1, wrapped.into()));
        assert_eq!(find("N"), (2, 1, "".into()));
        assert_eq!(find("gg/^bob$<ret>"), (2, 1, "".into()));
        assert_eq!(find("gg/Bobby<ret>"), (1, 1, "No match".into()));
        assert_eq!(find("/say \"hi\"$<ret>"), (1, 1, wrapped.into()));
        assert_eq!(find("/NAME|name<ret>"), (0, 1, wrapped.into()));
        assert_eq!(find("jcedited<esc>gg/edited<ret>").2, wrapped);
        assert!(find("/(<ret>").2.contains("unclosed group"));
    }

    #[test]
    fn replaces_within_the_selection() {
        assert_eq!(after("a,b\nxx,x\n", ":s/x/y/<ret>"), "a,b\nyy,x\n");
        assert_eq!(after("a,b\nx,x\nx,x\n", "X:s/x/y/<ret>"), "a,b\ny,x\ny,x\n");
        assert_eq!(after("a,b\nx,x\nx,x\n", "vl:s/x/y/<ret>"), "a,b\ny,y\nx,x\n");
        assert_eq!(after("x,b\nx,\"q\"\n", "%:s/x/y/<ret>"), "y,b\ny,\"q\"\n");
        let ragged = format!("{}1,2,x\n", "a,b\n".repeat(150));
        assert!(after(&ragged, "%:s/x/y/<ret>").ends_with("1,2,y\n"));
    }

    #[test]
    fn replaces_by_regex() {
        for (cell, command, expected) in [
            ("2024-05", r"s/(\d+)-(\d+)/$2.$1/", "05.2024"),
            ("Bob bob", "s/bob/al/", "al al"),
            ("Bob bob", "s/Bob/al/", "al bob"),
            ("1/2", r"s/\// \/ /", "1 / 2"),
            (r"a\b", r"s/\\/-/", "a-b"),
            ("new york", "s/new york/NY/", "NY"),
            ("abc", "s/b//", "ac"),
        ] {
            let typed = format!(":{command}<ret>");
            assert_eq!(after(&format!("h\n{cell}\n"), &typed), format!("h\n{expected}\n"), "{command}");
        }
    }

    #[test]
    fn replacing_is_one_undo_step() {
        let mut app = app(ABC);
        keys(&mut app, r"%:s/\d/n/<ret>");
        assert_eq!(app.message.as_deref(), Some("Replaced in 6 cells"));
        assert_eq!(output(&app.table), "a,b,c\nn,n,n\nn,n,n\n");
        keys(&mut app, "u");
        assert_eq!(output(&app.table), ABC);
        assert!(!app.table.is_modified());
    }

    #[test]
    fn rejected_replacements_change_nothing() {
        for (command, message) in [
            ("s/zzz/y/", "No match in selection"),
            ("s/1/1/", "No match in selection"),
            ("s/1/2", "Use :s/find/replace/"),
            ("s//2/", "Use :s/find/replace/"),
            ("s/1/2/g", "Use :s/find/replace/"),
            ("s/(/2/", "unclosed group"),
        ] {
            let mut app = app(ABC);
            keys(&mut app, &format!(":{command}<ret>"));
            assert!(app.message.as_deref().unwrap().contains(message), "{command}");
            assert!(!app.table.is_modified(), "{command}");
        }
    }

    #[test]
    fn jumps_to_blank_and_filled_cells() {
        let mut app = app("a,b,c,d\n1,,\" \",4\n2,x,y,\n,x\n3,,z,w\n");
        for (typed, row, col) in [
            ("]j", 3, 0),
            ("]j", 3, 0),
            ("[k", 2, 0),
            ("]l", 2, 3),
            ("]h", 2, 3),
            ("]j", 3, 3),
            ("[h", 3, 1),
            ("]k", 1, 1),
            ("]l", 1, 2),
            ("[l", 1, 3),
            ("[h", 1, 0),
        ] {
            keys(&mut app, typed);
            while app.is_searching() {
                app.continue_search();
            }
            assert_eq!((app.cursor.row, app.cursor.col), (row, col), "{typed}");
        }
        keys(&mut app, "v]j");
        app.continue_search();
        let selection = app.selection();
        assert_eq!((selection.from.row, selection.to.row), (1, 3));
    }

    #[test]
    fn searches_across_chunks_and_inserted_rows() {
        let mut app = app(&"r\n".repeat(400_000));
        keys(&mut app, "200000ggoneedle<esc>gg");
        for typed in ["/needle<ret>", "ggN", "geN"] {
            keys(&mut app, typed);
            while app.is_searching() {
                app.continue_search();
            }
            assert_eq!(app.cursor.row, 200_001, "{typed}");
        }
    }

    fn query(app: &mut App, sql: &str) -> Option<App> {
        keys(app, &format!(":sql {sql}<ret>"));
        query_result(app)
    }

    fn run_editor(app: &mut App) -> Option<App> {
        let ctrl_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        app.handle(&Event::Key(ctrl_r));
        query_result(app)
    }

    fn query_result(app: &mut App) -> Option<App> {
        while app.query.as_ref().is_some_and(|query| !query.is_finished()) {
            std::thread::yield_now();
        }
        let result = app.take_query_result()?;
        result.table.source().wait_until_indexed();
        Some(result)
    }

    #[test]
    fn queries_see_unsaved_edits() {
        let mut app = app("city,n\nLondon,1\nParis,2\nLondon,3\n");
        keys(&mut app, "lc10<esc>");
        let sql = "select city, sum(n) as total from this group by 1 order by 1 -- done";
        let mut result = query(&mut app, sql).unwrap();
        assert_eq!(output(&result.table), "city,total\nLondon,13\nParis,2\n");

        let nested = query(&mut result, "select max(total) as top from this").unwrap();
        assert_eq!(output(&nested.table), "top\n13\n");
        keys(&mut result, ":w<ret>");
        assert!(result.message.unwrap().contains("No file name"));
    }

    #[test]
    fn editor_keeps_its_query_while_the_file_is_open() {
        let mut app = app(ABC);
        keys(&mut app, ":sql<ret>select sum(a) as n<ret>from this");
        let sql = "select sum(a) as n\nfrom this";
        assert_eq!(output(&run_editor(&mut app).unwrap().table), "n\n5\n");
        assert!(matches!(app.mode, Mode::Normal));

        assert!(query(&mut app, "select 1 as x").is_some());
        assert_eq!(app.editor.text(), sql);

        keys(&mut app, ":sql<ret>x");
        assert!(run_editor(&mut app).is_none());
        assert!(matches!(app.mode, Mode::Sql));
        assert!(app.message.as_ref().unwrap().contains("thisx"));
        keys(&mut app, "<esc>");
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(output(&app.table), ABC);
    }

    #[test]
    fn a_finished_query_leaves_a_cell_edit_in_progress() {
        let mut app = app(ABC);
        keys(&mut app, ":sql select 1 as x<ret>cnew");
        assert!(query_result(&mut app).is_some());
        keys(&mut app, "er<esc>");
        assert_eq!(output(&app.table), "a,b,c\nnewer,2,3\n4,5,6\n");
    }

    #[test]
    fn queries_respect_the_format() {
        let headerless = |content: &str, sql: &str| {
            let mut app = app(content);
            app.has_header = false;
            output(&query(&mut app, sql).unwrap().table)
        };
        assert_eq!(
            headerless("1;'a\n2;b\n", "select count(*) as n from this"),
            "n\n2\n"
        );
        let ragged = "a,b\n1,2\n3\n4,\"x\ny\"\n";
        let mut app = app(ragged);
        let result = query(&mut app, "select count(*) as n from this").unwrap();
        assert_eq!(output(&result.table), "n\n3\n");
    }

    #[test]
    fn queries_files_with_glob_characters_in_their_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("it's [1]*.csv");
        fs::write(&path, "a\n7\n").unwrap();
        let source = Source::open(&path, None, CSV.quote).unwrap();
        source.wait_until_indexed();
        let mut app = App::new(Table::new(source), Some(path), true, None);
        let result = query(&mut app, "select a + 1 as b from this").unwrap();
        assert_eq!(output(&result.table), "b\n8\n");
    }

    #[test]
    fn query_errors_and_cancellation_leave_the_app_usable() {
        let mut app = app(ABC);
        assert!(query(&mut app, "select nope from this").is_none());
        assert!(app.message.as_ref().unwrap().contains("nope"));
        assert!(query(&mut app, "select 1;").is_some());

        keys(
            &mut app,
            ":sql select sum(a.range * b.range) from range(10000000) a, range(10000000) b<ret>",
        );
        assert!(app.is_querying());
        std::thread::sleep(std::time::Duration::from_millis(100));
        keys(&mut app, "<esc>");
        assert!(!app.is_querying());
        assert!(query(&mut app, "select 1 as x").is_some());
    }

    #[test]
    fn queries_snapshot_when_file_changed_externally() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ext.csv");
        fs::write(&path, "n\n1\n2\n").unwrap();
        let source = Source::open(&path, None, CSV.quote).unwrap();
        source.wait_until_indexed();
        let mut app = App::new(Table::new(source), Some(path.clone()), true, None);

        // Simulate an external atomic replacement (rename) so the original mmapped inode
        // still holds 1+2=3 while the path on disk now holds 99.
        let replacement = dir.path().join("ext.csv.new");
        fs::write(&replacement, "n\n99\n").unwrap();
        fs::rename(&replacement, &path).unwrap();
        app.modified_at = None;
        let result = query(&mut app, "select sum(n) as total from this").unwrap();
        assert_eq!(output(&result.table), "total\n3\n");
    }

    #[test]
    fn saves_safely() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("t.csv");
        fs::write(&path, ABC).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
        let source = Source::open(&path, None, Some(b'"')).unwrap();
        source.wait_until_indexed();
        let mut app = App::new(Table::new(source), Some(path.clone()), true, None);

        keys(&mut app, "cx<esc>:q<ret>");
        assert!(!app.should_quit);
        keys(&mut app, ":w<ret>");
        assert_eq!(fs::read_to_string(&path).unwrap(), "a,b,c\nx,2,3\n4,5,6\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert!(!app.table.is_modified());

        keys(&mut app, "u:w<ret>");
        assert_eq!(fs::read_to_string(&path).unwrap(), ABC);

        fs::write(&path, "someone else\n").unwrap();
        app.modified_at = None;
        keys(&mut app, "cy<esc>:w<ret>");
        assert_eq!(fs::read_to_string(&path).unwrap(), "someone else\n");
        keys(&mut app, ":w!<ret>:q<ret>");
        assert!(app.should_quit);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
