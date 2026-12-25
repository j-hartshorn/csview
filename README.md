# csview

A fast, modal CSV viewer and editor for the terminal, built to sit alongside [Helix](https://helix-editor.com).

```sh
cargo install --path .
csview data.csv
csview --help   # flags and the full key map
```

## How it works

- `source.rs` memory-maps the file and indexes row offsets on a background thread, so the first screen appears immediately. Only every 256th offset is kept, so memory stays small.
- `table.rs` overlays edits, inserted and deleted rows and columns, and undo history on top of the untouched source.
- `format.rs` handles delimiters and quoting. The delimiter is detected from the first rows unless `-d` is given.
- `search.rs` runs regex searches in short slices between redraws, spread across threads.
- `query.rs` runs DuckDB on its own thread. The result is written to a temporary CSV and opened like any other file.
- `editor.rs` is the SQL editor, highlighted with tree-sitter.
- `app.rs` is the modal key handling, `ui.rs` the drawing.

Saving writes a temporary file and renames it over the original. Fields you didn't edit keep their exact original bytes, including quoting and line endings.

## Queries

```
:sql select city, count(*) as n from this group by city order by n desc
```

`:sql` on its own opens an editor for longer queries: ctrl-r runs, esc closes. It keeps its text while the file is open.

The open table is available as `this`, including unsaved edits. The result opens as its own table: `:w path` saves it, `:q` goes back. Without a header, columns are named `column0`, `column1` and so on.

## Development

DuckDB is compiled from source, so the first build is slow. Debug and release builds each compile it separately, so `cargo test --release` avoids doing it twice.

## Limits

- Files must be UTF-8 (or an ASCII superset). UTF-16 is rejected.
- If another program truncates the file in place while it is open, csview will crash, as with any memory-mapped file.
- Saving rewrites the whole file and blocks until done.
