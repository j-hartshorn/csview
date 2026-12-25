use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Write;
use std::ops::Range;

use anyhow::Result;
use regex::bytes::Regex;

use crate::format::{Format, split_ending};
use crate::source::Source;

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
    layout: Layout,
    cells: Vec<CellEdit>,
}

/// The source file with structural changes and cell edits overlaid.
pub struct Table {
    source: Source,
    layout: Layout,
    edits: HashMap<Id, HashMap<Id, String>>,
    undo: Vec<Change>,
    redo: Vec<Change>,
    next_id: usize,
    saved_at: Option<usize>,
}

pub struct Row<'a> {
    id: Id,
    raw: &'a [u8],
    fields: Vec<&'a [u8]>,
    edits: Option<&'a HashMap<Id, String>>,
    format: Format,
}

impl Row<'_> {
    pub fn text(&self, col: Id) -> Cow<'_, str> {
        self.preview(col, usize::MAX)
    }

    /// Like `text`, but decodes at most `max_bytes` of an unedited field.
    pub fn preview(&self, col: Id, max_bytes: usize) -> Cow<'_, str> {
        if let Some(text) = self.edited(col) {
            return Cow::Borrowed(text);
        }
        let raw = self.source_field(col).unwrap_or_default();
        self.format.decode(&raw[..raw.len().min(max_bytes)])
    }

    pub fn is_match(&self, col: Id, regex: &Regex) -> bool {
        if let Some(text) = self.edited(col) {
            return regex.is_match(text.as_bytes());
        }
        let raw = self.source_field(col).unwrap_or_default();
        if self.format.quote.is_some_and(|q| raw.first() == Some(&q)) {
            return regex.is_match(self.format.decode(raw).as_bytes());
        }
        regex.is_match(raw)
    }

    fn edited(&self, col: Id) -> Option<&str> {
        self.edits?.get(&col).map(String::as_str)
    }

    fn source_field(&self, col: Id) -> Option<&[u8]> {
        match col {
            Id::Source(n) => self.fields.get(n).copied(),
            Id::New(_) => None,
        }
    }

    /// Writes the row, reusing the original bytes of every field that wasn't edited.
    fn write(&self, layout: &Layout, out: &mut impl Write) -> Result<()> {
        let mut cells: Vec<Option<Cow<[u8]>>> = Vec::new();
        for &col in &layout.cols {
            cells.push(match (self.edited(col), self.source_field(col)) {
                (Some(text), _) => Some(self.format.encode(text)?),
                (None, Some(raw)) => Some(Cow::Borrowed(raw)),
                (None, None) => match (self.id, col) {
                    (Id::Source(_), Id::Source(_)) => None,
                    _ => Some(Cow::Borrowed(b"")),
                },
            });
        }
        let unseen = self.fields.iter().skip(layout.source_cols);
        cells.extend(unseen.map(|raw| Some(Cow::Borrowed(*raw))));
        while let Some(None) = cells.last() {
            cells.pop();
        }
        for (i, cell) in cells.iter().enumerate() {
            if i > 0 {
                out.write_all(&[self.format.delimiter])?;
            }
            out.write_all(cell.as_deref().unwrap_or_default())?;
        }
        Ok(())
    }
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
            source,
            layout,
            edits: HashMap::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            next_id: 0,
            saved_at: Some(0),
        };
        let format = table.source.format;
        let head = table.source.rows_from(0).take(100);
        let width = head
            .map(|row| format.fields(split_ending(row).0).len())
            .max();
        table.reveal_cols(width.unwrap_or(1));
        table
    }

    pub fn source(&self) -> &Source {
        &self.source
    }

    pub fn rows(&self) -> usize {
        self.layout.rows.iter().map(|run| self.run_len(run)).sum()
    }

    pub fn cols(&self) -> &[Id] {
        &self.layout.cols
    }

    pub fn row(&self, row: usize) -> Row<'_> {
        self.row_by_id(self.row_id(&self.layout, row))
    }

    pub fn text(&self, row: usize, col: usize) -> String {
        self.row(row).text(self.layout.cols[col]).into_owned()
    }

    /// Adds columns for ragged rows that turn out wider than those seen so far.
    pub fn reveal_rows(&mut self, rows: Range<usize>) {
        let width = rows.map(|row| self.row(row).fields.len()).max();
        self.reveal_cols(width.unwrap_or(0));
    }

    fn reveal_cols(&mut self, width: usize) {
        let layout = &mut self.layout;
        layout
            .cols
            .extend((layout.source_cols..width).map(Id::Source));
        layout.source_cols = layout.source_cols.max(width);
    }

    pub fn set(&mut self, row: usize, col: usize, text: String) {
        self.overwrite(row, col, vec![vec![text]]);
    }

    /// Writes `data` with its top-left at (`row`, `col`), growing the table to fit.
    pub fn overwrite(&mut self, row: usize, col: usize, data: Vec<Vec<String>>) {
        let layout = self.layout.clone();
        self.commit_with_data(layout, row, col, data);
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
            layout,
            cells: Vec::new(),
        });
    }

    pub fn delete_cols(&mut self, cols: Range<usize>) {
        let mut layout = self.layout.clone();
        layout.cols.drain(cols);
        self.commit(Change {
            layout,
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
        out.write_all(self.source.bom())?;
        let source_cols = (0..self.layout.source_cols).map(Id::Source);
        let cols_changed = !self.layout.cols.iter().copied().eq(source_cols);
        let newline = self.source.line_ending();
        let mut needs_newline = false;
        let mut write_row = |row: Row| -> Result<()> {
            if needs_newline {
                out.write_all(newline)?;
            }
            let (_, mut ending) = split_ending(row.raw);
            if let Id::New(_) = row.id {
                ending = newline;
            }
            if cols_changed || row.edits.is_some() || matches!(row.id, Id::New(_)) {
                row.write(&self.layout, out)?;
                out.write_all(ending)?;
            } else {
                out.write_all(row.raw)?;
            }
            needs_newline = ending.is_empty();
            Ok(())
        };
        for run in &self.layout.rows {
            let len = run.len.unwrap_or(usize::MAX);
            match run.first {
                Id::Source(first) => {
                    for (i, raw) in self.source.rows_from(first).take(len).enumerate() {
                        let id = Id::Source(first + i);
                        let parse = cols_changed || self.edits.contains_key(&id);
                        write_row(self.build_row(id, raw, parse))?;
                    }
                }
                Id::New(_) => {
                    for i in 0..len {
                        write_row(self.row_by_id(run.first.offset(i)))?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Reads consecutive rows without looking each one up from its checkpoint.
    pub fn rows_in(&self, range: Range<usize>) -> impl Iterator<Item = Row<'_>> {
        let mut pos = 0;
        self.layout.rows.iter().flat_map(move |run| {
            let len = self.run_len(run);
            let from = range.start.saturating_sub(pos).min(len);
            let to = range.end.saturating_sub(pos).min(len);
            pos += len;
            self.run_rows(run.first, from..to)
        })
    }

    fn run_rows(&self, first: Id, range: Range<usize>) -> Box<dyn Iterator<Item = Row<'_>> + '_> {
        match first {
            _ if range.is_empty() => Box::new(std::iter::empty()),
            Id::Source(n) => {
                let raw_rows = self.source.rows_from(n + range.start);
                let row = move |(i, raw)| self.build_row(first.offset(i), raw, true);
                Box::new(range.zip(raw_rows).map(row))
            }
            Id::New(_) => Box::new(range.map(move |i| self.row_by_id(first.offset(i)))),
        }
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
            raw,
            fields,
            edits: self.edits.get(&id),
            format,
        }
    }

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

    fn new_ids(&mut self, count: usize) -> Id {
        let first = Id::New(self.next_id);
        self.next_id += count;
        first
    }

    fn splice_rows(&self, range: Range<usize>, insert: Option<Run>) -> Vec<Run> {
        let (mut before, mut after) = (Vec::new(), Vec::new());
        let mut pos = 0;
        for run in &self.layout.rows {
            let len = self.run_len(run);
            let head = range.start.saturating_sub(pos).min(len);
            if head > 0 {
                before.push(Run {
                    first: run.first,
                    len: Some(head),
                });
            }
            let skip = range.end.saturating_sub(pos).min(len);
            if run.len.is_none() || skip < len {
                let len = run.len.map(|len| len - skip);
                after.push(Run {
                    first: run.first.offset(skip),
                    len,
                });
            }
            pos += len;
        }
        before.extend(insert);
        before.extend(after);
        before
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
            layout.rows.push(Run {
                first,
                len: Some(missing_rows),
            });
        }

        let mut cells = Vec::new();
        for (r, values) in data.into_iter().enumerate() {
            let row_id = self.row_id(&layout, row + r);
            for (c, value) in values.into_iter().enumerate() {
                cells.push((row_id, layout.cols[col + c], Some(value)));
            }
        }
        self.commit(Change { layout, cells });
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
        let layout = std::mem::replace(&mut self.layout, change.layout);
        let mut cells = Vec::with_capacity(change.cells.len());
        for (row, col, text) in change.cells {
            let edits = self.edits.entry(row).or_default();
            let previous = match text {
                Some(text) => edits.insert(col, text),
                None => edits.remove(&col),
            };
            if edits.is_empty() {
                self.edits.remove(&row);
            }
            cells.push((row, col, previous));
        }
        Change { layout, cells }
    }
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
}
