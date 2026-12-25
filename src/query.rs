use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use duckdb::{Connection, InterruptHandle};
use tempfile::TempDir;

use crate::format::CSV;
use crate::source::Source;
use crate::table::{Table, TableSnapshot};

const MAX_POOLED_CONNECTIONS: usize = 2;

static CONN_POOL: Mutex<Vec<Connection>> = Mutex::new(Vec::new());

/// Output of a finished query, retaining its temp directory so nested `:sql` queries
/// on an unmodified result can symlink `output.csv` directly without rewriting it.
pub struct QueryOutput {
    pub source: Source,
    pub backing: Option<(TempDir, PathBuf)>,
}

/// A DuckDB query running on its own thread. Dropping it cancels the query.
pub struct Query {
    interrupt: Arc<Mutex<Option<Arc<InterruptHandle>>>>,
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<QueryOutput>>>,
}

impl Query {
    /// Runs `sql` with the table available as `this`. `file` is the table's file on disk,
    /// or `None` if that doesn't match what the table currently holds.
    pub fn start(table: &Table, file: Option<&Path>, has_header: bool, sql: &str) -> Result<Self> {
        let dir = tempfile::Builder::new().prefix("csview-").tempdir()?;
        let input = dir.path().join("input.csv");
        let snapshot = match file {
            // DuckDB expands globs in paths, so a name like `a[1].csv` needs an alias.
            Some(file) => {
                symlink(file, &input)?;
                None
            }
            // Capture a cheap `Send + Sync` snapshot on the UI thread; write it in the worker
            // so modified `:sql` queries never freeze the UI.
            None => Some(table.snapshot()),
        };
        let output = dir.path().join("output.csv");
        let format = table.source().format;
        let quote = format
            .quote
            .map(char::from)
            .map(String::from)
            .unwrap_or_default();
        let setup_base = format!(
            "SET temp_directory = {}; CREATE OR REPLACE VIEW this AS FROM read_csv({}, \
             delim = {}, quote = {quote}, escape = {quote}, header = {has_header}",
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

        let pooled = CONN_POOL.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let interrupt = Arc::new(Mutex::new(
            pooled.as_ref().map(Connection::interrupt_handle),
        ));
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_interrupt = interrupt.clone();
        let worker_cancelled = cancelled.clone();

        let worker = thread::spawn(move || {
            if worker_cancelled.load(Ordering::Acquire) {
                *worker_interrupt.lock().unwrap_or_else(|e| e.into_inner()) = None;
                bail!("Query cancelled");
            }
            if let Some(snapshot) = snapshot {
                write_snapshot(&snapshot, &input)?;
                if worker_cancelled.load(Ordering::Acquire) {
                    *worker_interrupt.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    bail!("Query cancelled");
                }
            }
            let connection = match pooled {
                Some(conn) => conn,
                None => {
                    let conn = Connection::open_in_memory()?;
                    let _ = conn.execute_batch("SET enable_progress_bar = false");
                    *worker_interrupt.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(conn.interrupt_handle());
                    conn
                }
            };
            if worker_cancelled.load(Ordering::Acquire) {
                *worker_interrupt.lock().unwrap_or_else(|e| e.into_inner()) = None;
                bail!("Query cancelled");
            }
            let run = |strict: bool, null_padding: bool, parallel: bool| {
                connection.execute_batch(&format!(
                    "{setup_base}, strict_mode = {strict}, null_padding = {null_padding}, parallel = {parallel})"
                ))?;
                connection.execute_batch(&copy)
            };
            let exec_result = match run(false, true, true) {
                // DuckDB can't combine `null_padding = true` with quoted newlines in parallel.
                // Try strict parallel first (runs across all cores on well-formed multiline CSVs
                // and errors rather than silently dropping rows if ragged); fall back to
                // single-threaded `null_padding = true` if the file is ragged or non-strict.
                Err(error)
                    if !worker_cancelled.load(Ordering::Acquire)
                        && error.to_string().contains("parallel=false") =>
                {
                    match run(true, false, true) {
                        Err(_) if !worker_cancelled.load(Ordering::Acquire) => {
                            run(false, true, false)
                        }
                        result => result,
                    }
                }
                result => result,
            };
            // Clear the interrupt handle BEFORE checking `worker_cancelled` and returning the
            // connection to `CONN_POOL`. `Drop` stores `cancelled = true` (Release) before
            // locking `interrupt`, so a pooled connection can never receive a late `interrupt()`.
            let can_reuse = {
                let mut guard = worker_interrupt.lock().unwrap_or_else(|e| e.into_inner());
                *guard = None;
                exec_result.is_ok() && !worker_cancelled.load(Ordering::Acquire)
            };
            if can_reuse {
                let mut pool = CONN_POOL.lock().unwrap_or_else(|e| e.into_inner());
                if pool.len() < MAX_POOLED_CONNECTIONS {
                    pool.push(connection);
                }
            }
            exec_result?;
            let source = Source::open(&output, Some(CSV.delimiter), CSV.quote)?;
            // Drop input symlink or snapshot now so only `output.csv` remains in `dir`.
            let _ = fs::remove_file(&input);
            Ok(QueryOutput {
                source,
                backing: Some((dir, output)),
            })
        });
        Ok(Self {
            interrupt,
            cancelled,
            worker: Some(worker),
        })
    }

    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn finish(self) -> Result<Source> {
        self.finish_with_file().map(|out| out.source)
    }

    pub fn finish_with_file(mut self) -> Result<QueryOutput> {
        let worker = self.worker.take().expect("finish consumes the query");
        worker
            .join()
            .map_err(|_| anyhow!("query thread panicked"))?
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        // An interrupt between statements is a no-op, so repeat until one lands.
        while !self.is_finished() {
            let handle = self
                .interrupt
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(handle) = handle {
                handle.interrupt();
            }
            thread::sleep(Duration::from_millis(2));
        }
    }
}

fn write_snapshot(snapshot: &TableSnapshot, path: &Path) -> Result<()> {
    let mut out = BufWriter::with_capacity(1 << 20, File::create(path)?);
    snapshot.write(&mut out)?;
    out.flush()?;
    Ok(())
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::tests::output;

    fn run_query(table: &Table, file: Option<&Path>, has_header: bool, sql: &str) -> Result<Source> {
        let q = Query::start(table, file, has_header, sql)?;
        let src = q.finish()?;
        src.wait_until_indexed();
        Ok(src)
    }

    #[test]
    fn handles_tab_delimiter_no_quote_and_headerless() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.tsv");
        fs::write(&path, "1\t\"raw\n2\tplain\n").unwrap();
        let source = Source::open(&path, Some(b'\t'), None).unwrap();
        source.wait_until_indexed();
        let table = Table::new(source);

        let res = run_query(
            &table,
            Some(&path),
            false,
            "select column0, column1 from this order by column0",
        )
        .unwrap();
        assert_eq!(
            output(&Table::new(res)),
            "column0,column1\n1,\"\"\"raw\"\n2,plain\n"
        );
    }

    #[test]
    fn reuses_warm_connections_and_retains_backing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nums.csv");
        fs::write(&path, "n\n10\n20\n30\n").unwrap();
        let source = Source::open(&path, None, CSV.quote).unwrap();
        source.wait_until_indexed();
        let table = Table::new(source);

        let out = Query::start(&table, Some(&path), true, "select n * 2 as m from this")
            .unwrap()
            .finish_with_file()
            .unwrap();
        out.source.wait_until_indexed();
        let (_backing_dir, backing_path) = out.backing.as_ref().unwrap();
        assert!(backing_path.exists());

        let t2 = Table::new(out.source);
        let res2 = run_query(&t2, Some(backing_path), true, "select sum(m) as total from this")
            .unwrap();
        assert_eq!(output(&Table::new(res2)), "total\n120\n");
    }

    #[test]
    fn falls_back_cleanly_on_ragged_and_mid_field_quotes() {
        let dir = tempfile::tempdir().unwrap();
        let ragged = dir.path().join("ragged.csv");
        fs::write(&ragged, "a,b\n1,2\n3\n5\" pipe,4\n").unwrap();
        let source = Source::open(&ragged, None, CSV.quote).unwrap();
        source.wait_until_indexed();
        let table = Table::new(source);
        let res = run_query(&table, Some(&ragged), true, "select count(*) as n from this").unwrap();
        assert_eq!(output(&Table::new(res)), "n\n3\n");
    }
}
