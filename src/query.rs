use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Result, anyhow};
use duckdb::{Connection, InterruptHandle};

use crate::format::CSV;
use crate::source::Source;
use crate::table::Table;

/// A DuckDB query running on its own thread. Dropping it cancels the query.
pub struct Query {
    interrupt: Arc<InterruptHandle>,
    worker: Option<JoinHandle<Result<Source>>>,
}

impl Query {
    /// Runs `sql` with the table available as `this`. `file` is the table's file on disk,
    /// or `None` if that doesn't match what the table currently holds.
    pub fn start(table: &Table, file: Option<&Path>, has_header: bool, sql: &str) -> Result<Self> {
        let dir = tempfile::Builder::new().prefix("csview-").tempdir()?;
        let input = dir.path().join("input.csv");
        match file {
            // DuckDB expands globs in paths, so a name like `a[1].csv` needs an alias.
            Some(file) => symlink(file, &input)?,
            None => write_snapshot(table, &input)?,
        }
        let output = dir.path().join("output.csv");
        let format = table.source().format;
        let quote = format
            .quote
            .map(char::from)
            .map(String::from)
            .unwrap_or_default();
        let setup = format!(
            "SET temp_directory = {}; CREATE OR REPLACE VIEW this AS FROM read_csv({}, \
             delim = {}, quote = {quote}, escape = {quote}, header = {has_header}, \
             strict_mode = false, null_padding = true",
            literal(&dir.path().to_string_lossy()),
            literal(&input.to_string_lossy()),
            literal(&char::from(format.delimiter).to_string()),
            quote = literal(&quote),
        );
        let copy = format!(
            "COPY (\n{}\n) TO {} (FORMAT csv, HEADER)",
            sql.trim_end_matches([';', ' ']),
            literal(&output.to_string_lossy()),
        );

        let connection = Connection::open_in_memory()?;
        let interrupt = connection.interrupt_handle();
        let worker = thread::spawn(move || {
            let _dir = dir;
            let run = |parallel: bool| {
                connection.execute_batch(&format!("{setup}, parallel = {parallel})"))?;
                connection.execute_batch(&copy)
            };
            match run(true) {
                // DuckDB can't read ragged rows and quoted newlines together in parallel.
                Err(error) if error.to_string().contains("parallel=false") => run(false)?,
                result => result?,
            }
            Source::open(&output, Some(CSV.delimiter), CSV.quote)
        });
        Ok(Self {
            interrupt,
            worker: Some(worker),
        })
    }

    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn finish(mut self) -> Result<Source> {
        let worker = self.worker.take().expect("finish consumes the query");
        worker
            .join()
            .map_err(|_| anyhow!("query thread panicked"))?
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        // An interrupt between statements is a no-op, so repeat until one lands.
        while !self.is_finished() {
            self.interrupt.interrupt();
            thread::sleep(Duration::from_millis(2));
        }
    }
}

fn write_snapshot(table: &Table, path: &Path) -> Result<()> {
    let mut out = BufWriter::with_capacity(1 << 20, File::create(path)?);
    table.write(&mut out)?;
    out.flush()?;
    Ok(())
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}
