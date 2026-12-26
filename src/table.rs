use std::borrow::Cow;
use std::collections::btree_map::{self, Entry as BTreeEntry};
use std::collections::hash_map::Entry as HashEntry;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::ops::Range;
use std::sync::Arc;

use anyhow::{Result, bail};
use regex::bytes::Regex;

use crate::format::{Format, split_ending};
use crate::source::Source;

const SMALL_ROW_EDITS: usize = 8;
const WRITE_FLUSH_THRESHOLD: usize = 64 * 1024;
const MAX_REPLACED_CELLS: usize = 5_000_000;

/// Identifies a row or column independently of where it is currently displayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Id {
    Source(usize),
    New(usize),
}

impl Id {
    fn offset(self, by: usize) -> Self {
        match self {
            Id::Source(n) => Id::Source(n + by),
            Id::New(n) => Id::New(n + by),
        }
    }
}

/// A run of consecutive row ids. `len` is `None` for "to the end of the source".
#[derive(Clone, Copy)]
struct Run {
    first: Id,
    len: Option<usize>,
}

#[derive(Clone)]
struct Layout {
    rows: Vec<Run>,
    cols: Vec<Id>,
    source_cols: usize,
}

type CellEdit = (Id, Id, Option<String>);

struct Change {
    layout: Option<Layout>,
    cells: Vec<CellEdit>,
}

/// Compact per-row cell edit map: inline `Vec` for typical rows (<= 8 edits), spilling to `HashMap`.
#[derive(Clone)]
pub(crate) enum RowEdits {
    Small(Vec<(Id, String)>),
    Large(HashMap<Id, String>),
}

impl RowEdits {
    fn new() -> Self {
        Self::Small(Vec::with_capacity(1))
    }

    #[inline]
    pub(crate) fn get(&self, col: Id) -> Option<&str> {
        match self {
            Self::Small(entries) => entries
                .iter()
                .find(|(k, _)| *k == col)
                .map(|(_, v)| v.as_str()),
            Self::Large(map) => map.get(&col).map(String::as_str),
        }
    }

    fn insert(&mut self, col: Id, value: String) -> Option<String> {
        match self {
            Self::Small(entries) => {
                if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| *k == col) {
                    return Some(std::mem::replace(existing, value));
                }
                if entries.len() < SMALL_ROW_EDITS {
                    entries.push((col, value));
                    return None;
                }
                let mut map = HashMap::with_capacity(entries.len() + 4);
                for (k, v) in entries.drain(..) {
                    map.insert(k, v);
                }
                map.insert(col, value);
                *self = Self::Large(map);
                None
            }
            Self::Large(map) => map.insert(col, value),
        }
    }

    fn remove(&mut self, col: Id) -> Option<String> {
        match self {
            Self::Small(entries) => {
                let idx = entries.iter().position(|(k, _)| *k == col)?;
                Some(entries.swap_remove(idx).1)
            }
            Self::Large(map) => map.remove(&col),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Small(entries) => entries.is_empty(),
            Self::Large(map) => map.is_empty(),
        }
    }
}

#[derive(Clone, Default)]
struct Edits {
    source: BTreeMap<usize, RowEdits>,
    new: HashMap<usize, RowEdits>,
}

impl Edits {
    #[inline]
    fn get(&self, id: Id) -> Option<&RowEdits> {
        match id {
            Id::Source(n) => {
                if self.source.is_empty() {
                    None
                } else {
                    self.source.get(&n)
                }
            }
            Id::New(n) => {
                if self.new.is_empty() {
                    None
                } else {
                    self.new.get(&n)
                }
            }
        }
    }

    fn apply(&mut self, row: Id, col: Id, text: Option<String>) -> Option<String> {
        match (row, text) {
            (Id::Source(n), Some(val)) => self
                .source
                .entry(n)
                .or_insert_with(RowEdits::new)
                .insert(col, val),
            (Id::Source(n), None) => match self.source.entry(n) {
                BTreeEntry::Occupied(mut e) => {
                    let prev = e.get_mut().remove(col);
                    if e.get().is_empty() {
                        e.remove();
                    }
                    prev
                }
                BTreeEntry::Vacant(_) => None,
            },
            (Id::New(n), Some(val)) => self
                .new
                .entry(n)
                .or_insert_with(RowEdits::new)
                .insert(col, val),
            (Id::New(n), None) => match self.new.entry(n) {
                HashEntry::Occupied(mut e) => {
                    let prev = e.get_mut().remove(col);
                    if e.get().is_empty() {
                        e.remove();
                    }
                    prev
                }
                HashEntry::Vacant(_) => None,
            },
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RunKind {
    Source { first: usize },
    New { first: usize },
}

#[derive(Clone)]
pub(crate) struct RunSlice {
    pub(crate) table_rows: Range<usize>,
    pub(crate) kind: RunKind,
}

/// An immutable, `Send + Sync` snapshot of a `Table` that can be serialized off the UI thread.
pub struct TableSnapshot {
    source: Arc<Source>,
    layout: Layout,
    edits: Edits,
}

impl TableSnapshot {
    pub fn write(&self, out: &mut impl Write) -> Result<()> {
        write_table(&self.source, &self.layout, &self.edits, out)
    }
}

/// The source file with structural changes and cell edits overlaid.
pub struct Table {
    source: Arc<Source>,
    layout: Layout,
    edits: Edits,
    undo: Vec<Change>,
    redo: Vec<Change>,
    next_id: usize,
    saved_at: Option<usize>,
}

pub struct Row<'a> {
    id: Id,
    fields: Vec<&'a [u8]>,
    edits: Option<&'a RowEdits>,
    format: Format,
}

/// Truncates `raw` to at most `max_bytes` without splitting a valid multi-byte UTF-8 sequence.
#[inline]
fn truncate_utf8(raw: &[u8], max_bytes: usize) -> &[u8] {
    if raw.len() <= max_bytes {
        return raw;
    }
    let mut end = max_bytes;
    let floor = end.saturating_sub(3);
    while end > floor && (raw[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    &raw[..end]
}

impl Row<'_> {
    pub fn text(&self, col: Id) -> Cow<'_, str> {
        self.preview(col, usize::MAX)
    }

    /// Number of raw fields parsed from the underlying source row (`0` for inserted rows).
    #[inline]
    pub fn source_field_count(&self) -> usize {
        self.fields.len()
    }

    /// Like `text`, but decodes at most `max_bytes` of an unedited field on a UTF-8 boundary.
    pub fn preview(&self, col: Id, max_bytes: usize) -> Cow<'_, str> {
        if let Some(text) = self.edited(col) {
            return Cow::Borrowed(text);
        }
        let raw = self.source_field(col).unwrap_or_default();
        self.format.decode(truncate_utf8(raw, max_bytes))
    }

    /// Like `preview`, reusing `buf` when decoding requires unescaping or lossy UTF-8 replacement.
    pub fn preview_into<'a>(&'a self, col: Id, max_bytes: usize, buf: &'a mut String) -> &'a str {
        if let Some(text) = self.edited(col) {
            return text;
        }
        let raw = self.source_field(col).unwrap_or_default();
        self.format
            .decode_into(truncate_utf8(raw, max_bytes), buf)
    }

    pub fn is_match(&self, col: Id, regex: &Regex) -> bool {
        if let Some(text) = self.edited(col) {
            return regex.is_match(text.as_bytes());
        }
        let raw = self.source_field(col).unwrap_or_default();
        match self.format.decode_bytes(raw) {
            Cow::Borrowed(bytes) => regex.is_match(bytes),
            Cow::Owned(bytes) => regex.is_match(&bytes),
        }
    }

    #[inline]
    fn edited(&self, col: Id) -> Option<&str> {
        self.edits?.get(col)
    }

    #[inline]
    fn source_field(&self, col: Id) -> Option<&[u8]> {
        match col {
            Id::Source(n) => self.fields.get(n).copied(),
            Id::New(_) => None,
        }
    }
}

enum RunIter<S, N> {
    Empty,
    Source(S),
    New(N),
}

impl<T, S: Iterator<Item = T>, N: Iterator<Item = T>> Iterator for RunIter<S, N> {
    type Item = T;

    #[inline]
    fn next(&mut self) -> Option<T> {
        match self {
            RunIter::Empty => None,
            RunIter::Source(it) => it.next(),
            RunIter::New(it) => it.next(),
        }
    }
}

fn push_run(runs: &mut Vec<Run>, run: Run) {
    if run.len == Some(0) {
        return;
    }
    if let Some(prev) = runs.last_mut()
        && let Some(prev_len) = prev.len
        && prev.first.offset(prev_len) == run.first
    {
        prev.len = run.len.map(|l| prev_len + l);
        return;
    }
    runs.push(run);
}

impl Table {
    pub fn new(source: Source) -> Self {
        let layout = Layout {
            rows: vec![Run {
                first: Id::Source(0),
                len: None,
            }],
            cols: vec![Id::Source(0)],
            source_cols: 1,
        };
        let mut table = Self {
            source: Arc::new(source),
            layout,
            edits: Edits::default(),
            undo: Vec::new(),
            redo: Vec::new(),
            next_id: 0,
            saved_at: Some(0),
        };
        let format = table.source.format;
        let width = table
            .source
            .rows_from(0)
            .take(100)
            .map(|row| format.field_count(split_ending(row).0))
            .max();
        table.reveal_cols(width.unwrap_or(1));
        table
    }

    pub fn source(&self) -> &Source {
        &self.source
    }

    /// Cheap snapshot suitable for writing on a background thread.
    pub fn snapshot(&self) -> TableSnapshot {
        TableSnapshot {
            source: Arc::clone(&self.source),
            layout: self.layout.clone(),
            edits: self.edits.clone(),
        }
    }

    pub fn rows(&self) -> usize {
        self.layout.rows.iter().map(|run| self.run_len(run)).sum()
    }

    pub fn cols(&self) -> &[Id] {
        &self.layout.cols
    }

    #[inline]
    pub fn source_cols(&self) -> usize {
        self.layout.source_cols
    }

    pub fn row(&self, row: usize) -> Row<'_> {
        self.row_by_id(self.row_id(&self.layout, row))
    }

    pub fn text(&self, row: usize, col: usize) -> String {
        self.row(row).text(self.layout.cols[col]).into_owned()
    }

    /// Adds columns for ragged rows that turn out wider than those seen so far.
    pub fn reveal_rows(&mut self, rows: Range<usize>) {
        if rows.is_empty() {
            return;
        }
        let format = self.source.format;
        let mut max_width = self.layout.source_cols;
        let mut pos = 0usize;
        for run in &self.layout.rows {
            if pos >= rows.end {
                break;
            }
            let len = self.run_len(run);
            let from = rows.start.saturating_sub(pos).min(len);
            let to = rows.end.saturating_sub(pos).min(len);
            pos += len;
            if from < to
                && let Id::Source(n) = run.first
            {
                for raw in self.source.rows_from(n + from).take(to - from) {
                    let count = format.field_count(split_ending(raw).0);
                    if count > max_width {
                        max_width = count;
                    }
                }
            }
        }
        if max_width > self.layout.source_cols {
            self.reveal_cols(max_width);
        }
    }

    pub fn reveal_cols(&mut self, width: usize) {
        let layout = &mut self.layout;
        if width > layout.source_cols {
            layout
                .cols
                .extend((layout.source_cols..width).map(Id::Source));
            layout.source_cols = width;
        }
    }

    pub fn set(&mut self, row: usize, col: usize, text: String) {
        if row < self.rows() && col < self.layout.cols.len() {
            let row_id = self.row_id(&self.layout, row);
            let col_id = self.layout.cols[col];
            self.commit(Change {
                layout: None,
                cells: vec![(row_id, col_id, Some(text))],
            });
            return;
        }
        self.overwrite(row, col, vec![vec![text]]);
    }

    /// Writes `data` with its top-left at (`row`, `col`), growing the table to fit.
    pub fn overwrite(&mut self, row: usize, col: usize, data: Vec<Vec<String>>) {
        let width = data.iter().map(Vec::len).max().unwrap_or(0);
        let needs_cols = col + width > self.layout.cols.len();
        let needs_rows = row + data.len() > self.rows();
        if !needs_cols && !needs_rows {
            let total_cells: usize = data.iter().map(Vec::len).sum();
            let mut cells = Vec::with_capacity(total_cells);
            let row_ids = self.row_ids_for(&self.layout, row, data.len());
            for (row_id, values) in row_ids.into_iter().zip(data) {
                for (c, value) in values.into_iter().enumerate() {
                    cells.push((row_id, self.layout.cols[col + c], Some(value)));
                }
            }
            self.commit(Change {
                layout: None,
                cells,
            });
            return;
        }
        let layout = self.layout.clone();
        self.commit_with_data(layout, row, col, data);
    }

    /// Replaces every match within the given cells as one change, returning how many cells changed.
    pub fn replace(
        &mut self,
        rows: Range<usize>,
        cols: Range<usize>,
        regex: &regex::Regex,
        replacement: &str,
    ) -> Result<usize> {
        let cols = &self.layout.cols[cols];
        let mut cells = Vec::new();
        for row in self.rows_in(rows) {
            for &col in cols {
                let text = row.text(col);
                let replaced = regex.replace_all(&text, replacement);
                if replaced == text {
                    continue;
                }
                if cells.len() == MAX_REPLACED_CELLS {
                    bail!("Too many matches to replace (over {MAX_REPLACED_CELLS} cells)");
                }
                cells.push((row.id, col, Some(replaced.into_owned())));
            }
        }
        let count = cells.len();
        if count > 0 {
            self.commit(Change {
                layout: None,
                cells,
            });
        }
        Ok(count)
    }

    pub fn insert_rows(&mut self, at: usize, first_col: usize, data: Vec<Vec<String>>) {
        let run = Run {
            first: self.new_ids(data.len()),
            len: Some(data.len()),
        };
        let mut layout = self.layout.clone();
        layout.rows = self.splice_rows(at..at, Some(run));
        self.commit_with_data(layout, at, first_col, data);
    }

    pub fn insert_cols(&mut self, at: usize, first_row: usize, data: Vec<Vec<String>>) {
        let width = data.iter().map(Vec::len).max().unwrap_or(0).max(1);
        let first = self.new_ids(width);
        let mut layout = self.layout.clone();
        layout
            .cols
            .splice(at..at, (0..width).map(|i| first.offset(i)));
        self.commit_with_data(layout, first_row, at, data);
    }

    pub fn delete_rows(&mut self, rows: Range<usize>) {
        let mut layout = self.layout.clone();
        layout.rows = self.splice_rows(rows, None);
        self.commit(Change {
            layout: Some(layout),
            cells: Vec::new(),
        });
    }

    pub fn delete_cols(&mut self, cols: Range<usize>) {
        let mut layout = self.layout.clone();
        layout.cols.drain(cols);
        self.commit(Change {
            layout: Some(layout),
            cells: Vec::new(),
        });
    }

    pub fn undo(&mut self) -> bool {
        let Some(change) = self.undo.pop() else {
            return false;
        };
        let inverse = self.swap(change);
        self.redo.push(inverse);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(change) = self.redo.pop() else {
            return false;
        };
        let inverse = self.swap(change);
        self.undo.push(inverse);
        true
    }

    pub fn is_modified(&self) -> bool {
        self.saved_at != Some(self.undo.len())
    }

    pub fn mark_saved(&mut self) {
        self.saved_at = Some(self.undo.len());
    }

    pub fn write(&self, out: &mut impl Write) -> Result<()> {
        write_table(&self.source, &self.layout, &self.edits, out)
    }

    /// Reads consecutive rows without looking each one up from its checkpoint.
    pub fn rows_in(&self, range: Range<usize>) -> impl Iterator<Item = Row<'_>> {
        let mut pos = 0usize;
        self.layout
            .rows
            .iter()
            .take_while(move |_| pos < range.end)
            .flat_map(move |run| {
                let len = self.run_len(run);
                let from = range.start.saturating_sub(pos).min(len);
                let to = range.end.saturating_sub(pos).min(len);
                pos += len;
                if from >= to {
                    return RunIter::Empty;
                }
                match run.first {
                    Id::Source(n) => {
                        let raw_rows = self.source.rows_from(n + from);
                        let first = run.first;
                        let iter = (from..to)
                            .zip(raw_rows)
                            .map(move |(i, raw)| self.build_row(first.offset(i), raw, true));
                        RunIter::Source(iter)
                    }
                    Id::New(_) => {
                        let first = run.first;
                        let iter = (from..to).map(move |i| self.row_by_id(first.offset(i)));
                        RunIter::New(iter)
                    }
                }
            })
    }

    pub(crate) fn run_slices(&self, range: Range<usize>) -> Vec<RunSlice> {
        let mut slices = Vec::with_capacity(self.layout.rows.len().min(4));
        if range.is_empty() {
            return slices;
        }
        let mut pos = 0usize;
        for run in &self.layout.rows {
            if pos >= range.end {
                break;
            }
            let len = self.run_len(run);
            let from = range.start.saturating_sub(pos).min(len);
            let to = range.end.saturating_sub(pos).min(len);
            if from < to {
                let table_rows = (pos + from)..(pos + to);
                let kind = match run.first {
                    Id::Source(n) => RunKind::Source { first: n + from },
                    Id::New(n) => RunKind::New { first: n + from },
                };
                slices.push(RunSlice { table_rows, kind });
            }
            pos += len;
        }
        slices
    }

    #[inline]
    pub(crate) fn has_source_edits(&self) -> bool {
        !self.edits.source.is_empty()
    }

    #[inline]
    pub(crate) fn source_edits_in(
        &self,
        source_rows: Range<usize>,
    ) -> btree_map::Range<'_, usize, RowEdits> {
        self.edits.source.range(source_rows)
    }

    #[inline]
    pub(crate) fn row_edits(&self, id: Id) -> Option<&RowEdits> {
        self.edits.get(id)
    }

    fn row_by_id(&self, id: Id) -> Row<'_> {
        match id {
            Id::Source(n) => self.build_row(id, self.source.row(n), true),
            Id::New(_) => self.build_row(id, b"", false),
        }
    }

    fn build_row<'a>(&'a self, id: Id, raw: &'a [u8], parse: bool) -> Row<'a> {
        let format = self.source.format;
        let fields = if parse {
            format.fields(split_ending(raw).0)
        } else {
            Vec::new()
        };
        Row {
            id,
            fields,
            edits: self.edits.get(id),
            format,
        }
    }

    #[inline]
    fn run_len(&self, run: &Run) -> usize {
        match (run.len, run.first) {
            (Some(len), _) => len,
            (None, Id::Source(first)) => self.source.rows().saturating_sub(first),
            (None, Id::New(_)) => unreachable!("new rows have a known length"),
        }
    }

    fn row_id(&self, layout: &Layout, row: usize) -> Id {
        let mut offset = row;
        for run in &layout.rows {
            let len = self.run_len(run);
            if offset < len {
                return run.first.offset(offset);
            }
            offset -= len;
        }
        panic!("row {row} is out of range");
    }

    fn row_ids_for(&self, layout: &Layout, start: usize, count: usize) -> Vec<Id> {
        let mut out = Vec::with_capacity(count);
        if count == 0 {
            return out;
        }
        let end = start + count;
        let mut pos = 0usize;
        for run in &layout.rows {
            if pos >= end {
                break;
            }
            let len = self.run_len(run);
            let from = start.saturating_sub(pos).min(len);
            let to = end.saturating_sub(pos).min(len);
            for i in from..to {
                out.push(run.first.offset(i));
            }
            pos += len;
        }
        assert_eq!(out.len(), count, "row range {start}..{end} is out of range");
        out
    }

    fn new_ids(&mut self, count: usize) -> Id {
        let first = Id::New(self.next_id);
        self.next_id += count;
        first
    }

    fn splice_rows(&self, range: Range<usize>, insert: Option<Run>) -> Vec<Run> {
        let mut out = Vec::with_capacity(self.layout.rows.len() + 2);
        let mut pos = 0usize;
        let mut insert = insert;
        for run in &self.layout.rows {
            let len = self.run_len(run);
            let head = range.start.saturating_sub(pos).min(len);
            if head > 0 {
                push_run(
                    &mut out,
                    Run {
                        first: run.first,
                        len: Some(head),
                    },
                );
            }
            if pos + len >= range.start
                && let Some(ins) = insert.take()
            {
                push_run(&mut out, ins);
            }
            let skip = range.end.saturating_sub(pos).min(len);
            if run.len.is_none() || skip < len {
                let rem = run.len.map(|l| l - skip);
                push_run(
                    &mut out,
                    Run {
                        first: run.first.offset(skip),
                        len: rem,
                    },
                );
            }
            pos += len;
        }
        if let Some(ins) = insert {
            push_run(&mut out, ins);
        }
        out
    }

    fn commit_with_data(
        &mut self,
        mut layout: Layout,
        row: usize,
        col: usize,
        data: Vec<Vec<String>>,
    ) {
        let width = data.iter().map(Vec::len).max().unwrap_or(0);
        let missing_cols = (col + width).saturating_sub(layout.cols.len());
        let first = self.new_ids(missing_cols);
        layout
            .cols
            .extend((0..missing_cols).map(|i| first.offset(i)));

        let rows: usize = layout.rows.iter().map(|run| self.run_len(run)).sum();
        let missing_rows = (row + data.len()).saturating_sub(rows);
        if missing_rows > 0 {
            let first = self.new_ids(missing_rows);
            push_run(
                &mut layout.rows,
                Run {
                    first,
                    len: Some(missing_rows),
                },
            );
        }

        let total_cells: usize = data.iter().map(Vec::len).sum();
        let mut cells = Vec::with_capacity(total_cells);
        let row_ids = self.row_ids_for(&layout, row, data.len());
        for (row_id, values) in row_ids.into_iter().zip(data) {
            for (c, value) in values.into_iter().enumerate() {
                cells.push((row_id, layout.cols[col + c], Some(value)));
            }
        }
        self.commit(Change {
            layout: Some(layout),
            cells,
        });
    }

    fn commit(&mut self, change: Change) {
        if self.saved_at.is_some_and(|depth| depth > self.undo.len()) {
            self.saved_at = None;
        }
        let inverse = self.swap(change);
        self.undo.push(inverse);
        self.redo.clear();
    }

    /// Applies a change and returns the change that reverses it.
    fn swap(&mut self, change: Change) -> Change {
        let layout = change
            .layout
            .map(|next| std::mem::replace(&mut self.layout, next));
        let mut cells = Vec::with_capacity(change.cells.len());
        for (row, col, text) in change.cells {
            let previous = self.edits.apply(row, col, text);
            cells.push((row, col, previous));
        }
        Change { layout, cells }
    }
}

/// Precomputed contiguous `Id::Source` column runs for fast unedited column-changed writes.
struct SourceColPlan {
    runs: Vec<Range<usize>>,
    min_fields: usize,
}

impl SourceColPlan {
    fn build(layout: &Layout) -> Option<Self> {
        let mut runs: Vec<Range<usize>> = Vec::new();
        let mut min_fields = 0usize;
        for &col in &layout.cols {
            let Id::Source(idx) = col else {
                return None;
            };
            min_fields = min_fields.max(idx + 1);
            if let Some(last) = runs.last_mut()
                && last.end == idx
            {
                last.end += 1;
            } else {
                runs.push(idx..idx + 1);
            }
        }
        Some(Self { runs, min_fields })
    }
}

fn write_table(
    source: &Source,
    layout: &Layout,
    edits: &Edits,
    out: &mut impl Write,
) -> Result<()> {
    out.write_all(source.bom())?;
    let source_cols = (0..layout.source_cols).map(Id::Source);
    let cols_changed = !layout.cols.iter().copied().eq(source_cols);
    let newline = source.line_ending();
    let data = source.data();
    let format = source.format;
    let mut needs_newline = false;
    let mut fields_buf: Vec<&[u8]> = Vec::new();
    let mut row_buf: Vec<u8> = Vec::new();

    let flush_buf = |buf: &mut Vec<u8>, out: &mut dyn Write| -> Result<()> {
        if !buf.is_empty() {
            out.write_all(buf)?;
            buf.clear();
        }
        Ok(())
    };

    let col_plan = if cols_changed {
        SourceColPlan::build(layout)
    } else {
        None
    };

    for run in &layout.rows {
        match run.first {
            Id::Source(first) if !cols_changed => {
                flush_buf(&mut row_buf, out)?;
                let end_row = run.len.map(|l| first.saturating_add(l));
                let mut cur_row = first;
                let mut cur_byte = source.row_start(first);

                let write_raw_span =
                    |start_byte: usize, end_byte: usize, needs_nl: &mut bool, out: &mut dyn Write| -> Result<()> {
                        if start_byte < end_byte {
                            if *needs_nl {
                                out.write_all(newline)?;
                            }
                            let slice = &data[start_byte..end_byte];
                            out.write_all(slice)?;
                            *needs_nl = !slice.ends_with(b"\n");
                        }
                        Ok(())
                    };

                if !edits.source.is_empty() {
                    let edit_end = end_row.unwrap_or(usize::MAX);
                    for (&edit_row, row_edits) in edits.source.range(first..edit_end) {
                        if cur_byte >= data.len() {
                            break;
                        }
                        if edit_row > cur_row {
                            let edit_byte = if edit_row - cur_row <= 8 {
                                let mut p = cur_byte;
                                for _ in cur_row..edit_row {
                                    if p >= data.len() {
                                        break;
                                    }
                                    p = format.row_end(data, p);
                                }
                                p
                            } else {
                                source.row_start(edit_row)
                            };
                            if edit_byte >= data.len() {
                                write_raw_span(cur_byte, data.len(), &mut needs_newline, out)?;
                                cur_byte = data.len();
                                cur_row = edit_row;
                                break;
                            }
                            write_raw_span(cur_byte, edit_byte, &mut needs_newline, out)?;
                            cur_byte = edit_byte;
                        }
                        if cur_byte >= data.len() {
                            break;
                        }
                        let next_byte = format.row_end(data, cur_byte);
                        let raw = &data[cur_byte..next_byte];
                        if needs_newline {
                            out.write_all(newline)?;
                        }
                        let (body, ending) = split_ending(raw);
                        format.fields_into(body, &mut fields_buf);
                        row_buf.clear();
                        write_row_fields(
                            Id::Source(edit_row),
                            &fields_buf,
                            Some(row_edits),
                            format,
                            layout,
                            &mut row_buf,
                        )?;
                        row_buf.extend_from_slice(ending);
                        out.write_all(&row_buf)?;
                        row_buf.clear();
                        needs_newline = ending.is_empty();
                        cur_row = edit_row + 1;
                        cur_byte = next_byte;
                    }
                }

                if cur_byte < data.len() {
                    let end_byte = match end_row {
                        None => data.len(),
                        Some(e) if cur_row >= e => cur_byte,
                        Some(e) => source.row_start(e),
                    };
                    write_raw_span(cur_byte, end_byte, &mut needs_newline, out)?;
                }
            }
            Id::Source(first) => {
                if row_buf.capacity() < WRITE_FLUSH_THRESHOLD + 4096 {
                    row_buf.reserve(WRITE_FLUSH_THRESHOLD + 4096 - row_buf.len());
                }
                let len = run.len.unwrap_or(usize::MAX);
                let has_edits = !edits.source.is_empty();
                let delim = format.delimiter;
                for (i, raw) in source.rows_from(first).take(len).enumerate() {
                    if needs_newline {
                        row_buf.extend_from_slice(newline);
                    }
                    let (body, ending) = split_ending(raw);
                    format.fields_into(body, &mut fields_buf);
                    let row_edits = if has_edits {
                        edits.source.get(&(first + i))
                    } else {
                        None
                    };
                    if row_edits.is_none()
                        && let Some(plan) = &col_plan
                        && fields_buf.len() >= plan.min_fields
                    {
                        write_source_col_runs(
                            body,
                            &fields_buf,
                            plan,
                            layout.source_cols,
                            delim,
                            &mut row_buf,
                        );
                    } else {
                        write_row_fields(
                            Id::Source(first + i),
                            &fields_buf,
                            row_edits,
                            format,
                            layout,
                            &mut row_buf,
                        )?;
                    }
                    row_buf.extend_from_slice(ending);
                    needs_newline = ending.is_empty();
                    if row_buf.len() >= WRITE_FLUSH_THRESHOLD {
                        out.write_all(&row_buf)?;
                        row_buf.clear();
                    }
                }
            }
            Id::New(first) => {
                let len = run.len.expect("new rows have a known length");
                for i in 0..len {
                    if needs_newline {
                        row_buf.extend_from_slice(newline);
                    }
                    let id = Id::New(first + i);
                    write_row_fields(id, &[], edits.get(id), format, layout, &mut row_buf)?;
                    row_buf.extend_from_slice(newline);
                    needs_newline = false;
                    if row_buf.len() >= WRITE_FLUSH_THRESHOLD {
                        out.write_all(&row_buf)?;
                        row_buf.clear();
                    }
                }
            }
        }
    }
    flush_buf(&mut row_buf, out)?;
    Ok(())
}

#[inline]
fn write_source_col_runs(
    body: &[u8],
    fields: &[&[u8]],
    plan: &SourceColPlan,
    source_cols: usize,
    delim: u8,
    out: &mut Vec<u8>,
) {
    let base = body.as_ptr() as usize;
    let has_unseen = fields.len() > source_cols;
    let mut unseen_merged = false;

    for (idx, run) in plan.runs.iter().enumerate() {
        if idx > 0 {
            out.push(delim);
        }
        let start_off = fields[run.start].as_ptr() as usize - base;
        let end_off = if has_unseen && idx + 1 == plan.runs.len() && run.end == source_cols {
            unseen_merged = true;
            body.len()
        } else {
            let last = fields[run.end - 1];
            (last.as_ptr() as usize - base) + last.len()
        };
        out.extend_from_slice(&body[start_off..end_off]);
    }

    if has_unseen && !unseen_merged {
        if !plan.runs.is_empty() {
            out.push(delim);
        }
        let start_off = fields[source_cols].as_ptr() as usize - base;
        out.extend_from_slice(&body[start_off..]);
    }
}

fn write_row_fields(
    row_id: Id,
    fields: &[&[u8]],
    edits: Option<&RowEdits>,
    format: Format,
    layout: &Layout,
    out: &mut Vec<u8>,
) -> Result<()> {
    let has_unseen = fields.len() > layout.source_cols;
    let trim_len = if has_unseen || matches!(row_id, Id::New(_)) {
        layout.cols.len()
    } else {
        let mut n = layout.cols.len();
        while n > 0 {
            let col = layout.cols[n - 1];
            let present = edits.is_some_and(|e| e.get(col).is_some())
                || match col {
                    Id::Source(idx) => idx < fields.len(),
                    Id::New(_) => true,
                };
            if present {
                break;
            }
            n -= 1;
        }
        n
    };

    let mut written = 0usize;
    for &col in &layout.cols[..trim_len] {
        if written > 0 {
            out.push(format.delimiter);
        }
        if let Some(text) = edits.and_then(|e| e.get(col)) {
            format.encode_to(text, out)?;
        } else if let Id::Source(idx) = col
            && let Some(raw) = fields.get(idx)
        {
            out.extend_from_slice(raw);
        }
        written += 1;
    }

    if has_unseen {
        for &raw in &fields[layout.source_cols..] {
            if written > 0 {
                out.push(format.delimiter);
            }
            out.extend_from_slice(raw);
            written += 1;
        }
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::fs;

    pub fn table(content: &str) -> Table {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), content).unwrap();
        let source = Source::open(file.path(), None, Some(b'"')).unwrap();
        source.wait_until_indexed();
        Table::new(source)
    }

    pub fn output(table: &Table) -> String {
        let mut out = Vec::new();
        table.write(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn data(rows: &[&[&str]]) -> Vec<Vec<String>> {
        rows.iter()
            .map(|r| r.iter().map(|s| s.to_string()).collect())
            .collect()
    }

    #[test]
    fn editing_a_cell_leaves_all_other_bytes_alone() {
        let mut t = table("\u{feff}a,\"b\", c\r\n\"1\",2,3\r\nx,\"y\",z");
        assert_eq!(t.text(1, 0), "1");
        t.set(1, 1, "two, three".into());
        assert_eq!(
            output(&t),
            "\u{feff}a,\"b\", c\r\n\"1\",\"two, three\",3\r\nx,\"y\",z"
        );
    }

    #[test]
    fn inserts_rows_and_repairs_missing_final_newline() {
        let mut t = table("a,b\n1,2");
        t.insert_rows(2, 1, data(&[&["x"]]));
        t.insert_rows(1, 0, data(&[&["p", "q"], &["r"]]));
        assert_eq!(output(&t), "a,b\np,q\nr,\n1,2\n,x\n");
        assert_eq!(t.rows(), 5);
    }

    #[test]
    fn inserts_and_deletes_columns() {
        let mut t = table("a,b,c\n1,2,3\n");
        t.insert_cols(1, 0, data(&[&["new"], &["x"]]));
        assert_eq!(output(&t), "a,new,b,c\n1,x,2,3\n");
        t.delete_cols(2..4);
        assert_eq!(output(&t), "a,new\n1,x\n");
    }

    #[test]
    fn deletes_rows_across_runs() {
        let mut t = table("0\n1\n2\n3\n4\n");
        t.insert_rows(2, 0, data(&[&["new"]]));
        t.delete_rows(1..4);
        assert_eq!(output(&t), "0\n3\n4\n");
        t.delete_rows(0..3);
        assert_eq!((t.rows(), output(&t).as_str()), (0, ""));
    }

    #[test]
    fn overwrite_grows_the_table() {
        let mut t = table("a,b\n1,2\n");
        t.overwrite(1, 1, data(&[&["x", "y"], &["z", "w"]]));
        assert_eq!(output(&t), "a,b,\n1,x,y\n,z,w\n");
    }

    #[test]
    fn undo_and_redo_restore_content_and_modified_state() {
        let original = "a,b\n1,2\n";
        let mut t = table(original);
        t.set(1, 0, "x".into());
        t.delete_cols(1..2);
        t.insert_rows(0, 0, data(&[&["top"]]));
        let edited = output(&t);
        while t.undo() {}
        assert_eq!(output(&t), original);
        assert!(!t.is_modified());
        while t.redo() {}
        assert_eq!(output(&t), edited);
        t.mark_saved();
        t.undo();
        t.set(0, 0, "diverged".into());
        assert!(t.is_modified());
    }

    #[test]
    fn ragged_rows_keep_their_shape() {
        let mut wide = "a,b\n".repeat(150);
        wide.push_str("1,2,3,4\n");
        let mut t = table(&wide);
        assert_eq!(t.cols().len(), 2);
        t.set(150, 0, "x".into());
        assert!(output(&t).ends_with("a,b\nx,2,3,4\n"));
        t.reveal_rows(140..151);
        assert_eq!(t.cols().len(), 4);
        t.set(0, 0, "y".into());
        assert!(output(&t).starts_with("y,b\na,b\n"));
    }

    #[test]
    fn finds_rows_beyond_the_first_checkpoint() {
        let content: String = (0..1000)
            .map(|i| format!("{i},\"multi\nline\"\n"))
            .collect();
        let t = table(&content);
        assert_eq!(t.rows(), 1000);
        for row in [0, 255, 256, 511, 999] {
            assert_eq!(t.text(row, 0), row.to_string());
        }
        assert_eq!(output(&t), content);
    }

    #[test]
    fn preserves_bytes_on_column_delete_with_ragged_and_quoted_rows() {
        let mut content = String::from("\u{feff}\"a\", b ,\"c\",\"d\"\r\n");
        for _ in 0..105 {
            content.push_str("1,\"2\",3,4\r\n");
        }
        // Short ragged row and wide ragged row beyond initial 100-row scan.
        content.push_str("short,\"only2\"\r\n");
        content.push_str("w0,w1,w2,w3,unseen4,\"unseen5\"\r\n");
        let mut t = table(&content);
        assert_eq!(t.source_cols(), 4);
        // Delete column 1 (" b ").
        t.delete_cols(1..2);
        let saved = output(&t);
        assert!(saved.starts_with("\u{feff}\"a\",\"c\",\"d\"\r\n1,3,4\r\n"));
        assert!(saved.contains("short\r\n"));
        assert!(saved.ends_with("w0,w2,w3,unseen4,\"unseen5\"\r\n"));

        // Also test deleting the last known column while unseen trailing fields exist.
        t.undo();
        t.delete_cols(3..4);
        let saved2 = output(&t);
        assert!(saved2.ends_with("w0,w1,w2,unseen4,\"unseen5\"\r\n"));
    }

    #[test]
    fn preserves_crlf_on_inserted_rows_and_empty_or_bom_only_saves() {
        let mut t = table("a,b\r\n1,2");
        t.insert_rows(2, 0, data(&[&["3", "4"]]));
        assert_eq!(output(&t), "a,b\r\n1,2\r\n3,4\r\n");

        let empty = table("");
        assert_eq!(empty.rows(), 0);
        assert_eq!(output(&empty), "");

        let bom_only = table("\u{feff}");
        assert_eq!(bom_only.rows(), 0);
        assert_eq!(output(&bom_only), "\u{feff}");
    }

    #[test]
    fn bulk_copy_handles_sparse_and_adjacent_edits_and_undone_edits() {
        let content: String = (0..300).map(|i| format!("{i},val_{i},tail\n")).collect();
        let mut t = table(&content);
        t.set(0, 1, "first".into());
        t.set(1, 1, "second".into());
        t.set(150, 1, "mid".into());
        t.set(299, 1, "last".into());
        let snap = t.snapshot();
        let mut snap_out = Vec::new();
        snap.write(&mut snap_out).unwrap();
        let saved = output(&t);
        assert_eq!(String::from_utf8(snap_out).unwrap(), saved);
        assert!(saved.starts_with("0,first,tail\n1,second,tail\n2,val_2,tail\n"));
        assert!(saved.contains("149,val_149,tail\n150,mid,tail\n151,val_151,tail\n"));
        assert!(saved.ends_with("298,val_298,tail\n299,last,tail\n"));

        while t.undo() {}
        assert!(!t.has_source_edits());
        assert_eq!(output(&t), content);
    }

    #[test]
    fn preview_into_truncates_on_utf8_boundary_without_replacement_char() {
        let t = table("col\n\"日本語テスト\"\n\"a\"\"b\"\"c\"\n");
        let r1 = t.row(1);
        assert_eq!(r1.source_field_count(), 1);
        let mut buf = String::new();
        // Raw is `"日本語テスト"` (1 + 18 + 1 = 20 bytes); max_bytes=5 lands mid-char on 本.
        let p = r1.preview_into(Id::Source(0), 5, &mut buf);
        assert_eq!(p, "日");
        assert!(!p.contains('\u{fffd}'));
        assert_eq!(r1.preview(Id::Source(0), 5), "日");

        let r2 = t.row(2);
        let p2 = r2.preview_into(Id::Source(0), 64, &mut buf);
        assert_eq!(p2, "a\"b\"c");
    }

    #[test]
    fn row_edits_spills_past_small_threshold_and_undoes_cleanly() {
        let header: String = (0..12).map(|i| format!("c{i}")).collect::<Vec<_>>().join(",");
        let row: String = (0..12).map(|i| format!("v{i}")).collect::<Vec<_>>().join(",");
        let mut t = table(&format!("{header}\n{row}\n"));
        for c in 0..12 {
            t.set(1, c, format!("e{c}"));
        }
        for c in 0..12 {
            assert_eq!(t.text(1, c), format!("e{c}"));
        }
        while t.undo() {}
        assert!(!t.has_source_edits());
        for c in 0..12 {
            assert_eq!(t.text(1, c), format!("v{c}"));
        }
    }
}
