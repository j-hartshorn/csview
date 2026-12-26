# csview

**A fast, modal CSV viewer and editor for the terminal.** Open files of any size instantly, edit them with Helix-style keys, and query them with SQL.

![Browsing a CSV with a range of cells selected](docs/browse.png)

- **Instant on huge files.** A 3.5GB CSV is on screen in under 50ms.
- **Modal editing.** Select first, then act, as in [Helix](https://helix-editor.com). Cells, ranges, rows and columns, with full undo.
- **SQL built in.** Query the open file with DuckDB, unsaved edits included. Nothing else to install.
- **Small diffs.** Saving keeps the exact bytes of every field you didn't touch, quoting and line endings included.
- **Copes with real CSVs.** Detects comma, tab, semicolon and pipe. Handles quoted newlines, uneven rows, BOMs and CRLF.

## Install

You'll need Rust 1.90 or later and a C++ compiler. DuckDB is compiled from source, so the first build takes a few minutes.

```sh
cargo install --git https://github.com/j-hartshorn/csview
```

Then open something:

```sh
csview data.csv
```

Runs on macOS, and should on Linux, though that's untested. Windows isn't supported.

## Query with SQL

`:sql` opens an editor. The open file is the table `this`. Press `ctrl-r` to run.

![Writing a query in the SQL editor](docs/sql.png)

The result opens as its own table, which you can browse, edit, query again, or save with `:w path`. `:q` takes you back, and `:sql` brings your query back to refine.

<img src="docs/result.png" alt="The query's result, opened as a table" width="540">

For a quick one-liner, run it directly: `:sql select count(*) from this`.

## Keys

Press `?` at any time to see them all. `g`, `]`, `[` and `:` show what can follow.

![The key map popup](docs/keys.png)

A few to start with:

| Keys | |
|---|---|
| `c` … `esc` | Replace a cell |
| `x` `d` | Delete a row (`X` for a column) |
| `v` `jjl` `y` | Select a range and copy it as CSV |
| `x` `p` | Paste what you copied as new rows (`X` for columns) |
| `/zürich` `n` | Search by regex, then jump to the next match |
| `X` `:s/kg$/g/` | Find and replace by regex in the selection (`%` first for the whole file) |
| `]j` | Next blank cell down |
| `u` / `U` | Undo / redo |

In a replacement, `$1` inserts a capture group (`${1}` if a letter, digit or underscore follows), `$$` is a dollar sign, and `\/` is a slash.

`csview --help` lists the keys too, along with flags for setting the delimiter, quote character and header.

## Speed

Measured on an M4 Pro with a 3.5GB file of 60 million rows, already in the disk cache:

| | |
|---|---|
| First screen | 14-50ms |
| Index every row, in the background | 0.1-0.3s (3.2s on first open) |
| Search the whole file for plain text | 30-60ms |
| `group by` with a count and sum | 0.7-0.8s |
| Save after one edit | 4.1s |

## Limits

- Files must be UTF-8 or plain ASCII.
- Saving rewrites the whole file, and the screen freezes until it's done.
- If another program shortens a file in place while it's open, csview can crash.

## Development

```sh
git clone https://github.com/j-hartshorn/csview
cd csview
cargo run --release -- examples/orders.csv
cargo test --release
```

Stick to `--release`: debug builds compile DuckDB a second time.

The file is memory-mapped and never modified in place. Everything you change is an overlay on top of it, written to a temporary file and swapped in when you save.

| File | What it does |
|---|---|
| [`source.rs`](src/source.rs) | Memory-maps the file and indexes row positions in the background |
| [`format.rs`](src/format.rs) | Delimiters, quoting, and splitting rows into fields |
| [`table.rs`](src/table.rs) | Edits, inserted and deleted rows and columns, undo, and saving |
| [`search.rs`](src/search.rs) | Regex search across threads, in short slices so the screen stays live |
| [`query.rs`](src/query.rs) | Runs DuckDB on its own thread and opens the result |
| [`editor.rs`](src/editor.rs) | The SQL editor, highlighted with tree-sitter |
| [`app.rs`](src/app.rs) | Modes, key handling and commands |
| [`keys.rs`](src/keys.rs) | The key map shown in popups and `--help` |
| [`ui.rs`](src/ui.rs) | Drawing |

[`examples/bench.rs`](examples/bench.rs) is the benchmark suite.

## Licence

[MIT](LICENSE)
