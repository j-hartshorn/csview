use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result, bail};
use memmap2::Mmap;

use crate::format::{Format, split_ending};

const BOM: &[u8] = b"\xef\xbb\xbf";
const STRIDE: usize = 256;

/// A memory-mapped file whose row offsets are indexed on a background thread.
pub struct Source {
    data: Arc<Mmap>,
    start: usize,
    index: Arc<Index>,
    pub format: Format,
}

/// Records the offset of every `STRIDE`th row, so memory stays small on huge files.
#[derive(Default)]
struct Index {
    checkpoints: Mutex<Vec<usize>>,
    rows: AtomicUsize,
    scanned: AtomicUsize,
    done: AtomicBool,
}

impl Source {
    pub fn open(path: &Path, delimiter: Option<u8>, quote: Option<u8>) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        // SAFETY: the map is read-only and we save by renaming, never writing in place.
        let data = unsafe { Mmap::map(&file) }
            .with_context(|| format!("cannot map {}", path.display()))?;
        if data.starts_with(b"\xff\xfe") || data.starts_with(b"\xfe\xff") {
            bail!("{} is UTF-16, convert it to UTF-8 first", path.display());
        }
        let start = if data.starts_with(BOM) { BOM.len() } else { 0 };
        let delimiter = delimiter.unwrap_or_else(|| Format::sniff_delimiter(&data[start..], quote));
        let source = Self {
            data: Arc::new(data),
            start,
            index: Arc::default(),
            format: Format { delimiter, quote },
        };
        let (data, index, format) = (source.data.clone(), source.index.clone(), source.format);
        thread::spawn(move || index.build(&data, start, format));
        Ok(source)
    }

    /// Rows indexed so far.
    pub fn rows(&self) -> usize {
        self.index.rows.load(Ordering::Acquire)
    }

    pub fn is_indexed(&self) -> bool {
        self.index.done.load(Ordering::Acquire)
    }

    pub fn percent_indexed(&self) -> usize {
        self.index.scanned.load(Ordering::Relaxed) * 100 / self.data.len().max(1)
    }

    pub fn bom(&self) -> &[u8] {
        &self.data[..self.start]
    }

    pub fn line_ending(&self) -> &'static [u8] {
        match self.rows_from(0).next() {
            Some(row) if split_ending(row).1 == b"\r\n" => b"\r\n",
            _ => b"\n",
        }
    }

    pub fn row(&self, row: usize) -> &[u8] {
        self.rows_from(row).next().unwrap_or_default()
    }

    /// Raw rows including line endings, read to the end of the file regardless of indexing.
    pub fn rows_from(&self, row: usize) -> impl Iterator<Item = &[u8]> {
        let (mut pos, skip) = {
            let checkpoints = self.index.checkpoints.lock().unwrap();
            let nearest = (row / STRIDE).min(checkpoints.len().saturating_sub(1));
            let pos = checkpoints.get(nearest).copied().unwrap_or(self.start);
            (pos, row - nearest * STRIDE)
        };
        std::iter::from_fn(move || {
            if pos == self.data.len() {
                return None;
            }
            let start = pos;
            pos = self.format.row_end(&self.data, start);
            Some(&self.data[start..pos])
        })
        .skip(skip)
    }

    pub fn wait_until_indexed(&self) {
        while !self.is_indexed() {
            thread::yield_now();
        }
    }
}

impl Index {
    fn build(&self, data: &[u8], start: usize, format: Format) {
        let mut pos = start;
        let mut rows = 0;
        while pos < data.len() {
            if rows % STRIDE == 0 {
                self.checkpoints.lock().unwrap().push(pos);
                self.rows.store(rows, Ordering::Release);
                self.scanned.store(pos, Ordering::Relaxed);
            }
            pos = format.row_end(data, pos);
            rows += 1;
        }
        self.rows.store(rows, Ordering::Release);
        self.done.store(true, Ordering::Release);
    }
}
