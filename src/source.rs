use std::fs::File;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;

use anyhow::{Context, Result, bail};
use memchr::memchr;
#[cfg(not(target_arch = "aarch64"))]
use memchr::memchr_iter;
#[cfg(unix)]
use memmap2::Advice;
use memmap2::Mmap;

#[cfg(target_arch = "aarch64")]
use crate::format::neon_mask;
use crate::format::{
    Format, RowScan, finish_row_outside_quote, skip_quoted_bounded, split_ending,
};

const BOM: &[u8] = b"\xef\xbb\xbf";
const STRIDE: usize = 64;
const SYNC_INITIAL_ROWS: usize = 64;
const MIN_CHUNK_BYTES: usize = 1024 * 1024;
const MAX_CHUNK_BYTES: usize = 16 * 1024 * 1024;
const PARALLEL_THRESHOLD_BYTES: usize = 2 * 1024 * 1024;
const MAX_INDEX_THREADS: usize = 10;

const NO_QUOTES_BIT: usize = 1usize << (usize::BITS - 1);
const OFFSET_MASK: usize = !NO_QUOTES_BIT;

#[derive(Clone, Copy, Debug)]
struct Checkpoint {
    row: usize,
    offset_and_flag: usize,
}

impl Checkpoint {
    #[inline]
    fn new(row: usize, offset: usize, no_quotes: bool) -> Self {
        debug_assert!(offset & NO_QUOTES_BIT == 0);
        let flag = if no_quotes { NO_QUOTES_BIT } else { 0 };
        Self {
            row,
            offset_and_flag: offset | flag,
        }
    }

    #[inline]
    fn offset(self) -> usize {
        self.offset_and_flag & OFFSET_MASK
    }

    #[inline]
    fn no_quotes(self) -> bool {
        self.offset_and_flag & NO_QUOTES_BIT != 0
    }
}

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
    checkpoints: RwLock<Vec<Checkpoint>>,
    rows: AtomicUsize,
    scanned: AtomicUsize,
    any_quotes: AtomicBool,
    done: AtomicBool,
    cancelled: AtomicBool,
}

impl Drop for Source {
    fn drop(&mut self) {
        self.index.cancelled.store(true, Ordering::Relaxed);
    }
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
        let format = Format { delimiter, quote };

        // Synchronously index the initial page so frame 1 is immediately populated
        // and small files finish with zero thread-spawn overhead.
        let (initial_checkpoints, initial_rows, next_pos, prefix_has_quotes) =
            scan_initial_prefix(&data, start, format, SYNC_INITIAL_ROWS);
        let finished = next_pos >= data.len();

        let index = Arc::new(Index {
            checkpoints: RwLock::new(initial_checkpoints),
            rows: AtomicUsize::new(initial_rows),
            scanned: AtomicUsize::new(next_pos),
            any_quotes: AtomicBool::new(prefix_has_quotes),
            done: AtomicBool::new(finished),
            cancelled: AtomicBool::new(false),
        });

        let source = Self {
            data: Arc::new(data),
            start,
            index,
            format,
        };

        if !finished {
            let (data, index) = (source.data.clone(), source.index.clone());
            thread::spawn(move || {
                #[cfg(unix)]
                if !data.is_empty() {
                    let _ = data.advise(Advice::Sequential);
                }
                index.build_rest(&data, next_pos, initial_rows, format);
                #[cfg(unix)]
                if !data.is_empty() {
                    let _ = data.advise(Advice::Normal);
                }
            });
        }
        Ok(source)
    }

    /// Raw memory-mapped bytes of the file (including any leading UTF-8 BOM).
    #[inline]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Rows indexed so far.
    #[inline]
    pub fn rows(&self) -> usize {
        self.index.rows.load(Ordering::Acquire)
    }

    #[inline]
    pub fn is_indexed(&self) -> bool {
        self.index.done.load(Ordering::Acquire)
    }

    pub fn percent_indexed(&self) -> usize {
        let scanned = self.index.scanned.load(Ordering::Relaxed);
        let len = self.data.len().max(1);
        ((scanned as u128 * 100) / len as u128).min(100) as usize
    }

    pub fn bom(&self) -> &[u8] {
        &self.data[..self.start]
    }

    pub fn line_ending(&self) -> &'static [u8] {
        if self.start >= self.data.len() {
            return b"\n";
        }
        let end = self.format.row_end(&self.data, self.start);
        if split_ending(&self.data[self.start..end]).1 == b"\r\n" {
            b"\r\n"
        } else {
            b"\n"
        }
    }

    /// Byte offset of `row`, or `self.data.len()` if `row` is at or past EOF.
    pub fn row_start(&self, row: usize) -> usize {
        self.row_start_with_fast_end(row).0
    }

    /// Nearest checkpoint `(cp_row, cp_offset)` with `cp_offset <= byte_offset`,
    /// clamped to `(0, self.start)` when `byte_offset <= self.start`.
    pub fn checkpoint_for_offset(&self, byte_offset: usize) -> (usize, usize) {
        if byte_offset <= self.start {
            return (0, self.start);
        }
        let checkpoints = self.index.checkpoints.read().unwrap();
        let idx = checkpoints
            .partition_point(|cp| cp.offset() <= byte_offset)
            .saturating_sub(1);
        checkpoints
            .get(idx)
            .map_or((0, self.start), |cp| (cp.row, cp.offset()))
    }

    pub fn row(&self, row: usize) -> &[u8] {
        let (start, fast_end) = self.row_start_with_fast_end(row);
        if start >= self.data.len() {
            return &[];
        }
        let end = if start < fast_end {
            next_newline(&self.data, start, fast_end)
        } else {
            self.format.row_end(&self.data, start)
        };
        &self.data[start..end]
    }

    /// Raw rows including line endings, read to the end of the file regardless of indexing.
    pub fn rows_from(&self, row: usize) -> impl Iterator<Item = &[u8]> {
        let (mut pos, fast_end) = self.row_start_with_fast_end(row);
        let data: &[u8] = &self.data;
        let format = self.format;
        std::iter::from_fn(move || {
            if pos >= data.len() {
                return None;
            }
            let start = pos;
            pos = if start < fast_end {
                next_newline(data, start, fast_end)
            } else {
                format.row_end(data, start)
            };
            Some(&data[start..pos])
        })
    }

    pub fn wait_until_indexed(&self) {
        while !self.is_indexed() {
            thread::yield_now();
        }
    }

    fn row_start_with_fast_end(&self, row: usize) -> (usize, usize) {
        let data = &self.data;
        let all_no_quotes = self.format.quote.is_none()
            || (self.index.done.load(Ordering::Acquire)
                && !self.index.any_quotes.load(Ordering::Relaxed));

        let (mut pos, mut rem, fast_end) = {
            let checkpoints = self.index.checkpoints.read().unwrap();
            let idx = checkpoints
                .partition_point(|cp| cp.row <= row)
                .saturating_sub(1);
            match checkpoints.get(idx).copied() {
                Some(cp) => {
                    let fast_end = if all_no_quotes {
                        data.len()
                    } else if cp.no_quotes() {
                        if let Some(next_cp) = checkpoints.get(idx + 1) {
                            next_cp.offset()
                        } else if self.index.done.load(Ordering::Acquire) {
                            data.len()
                        } else {
                            0
                        }
                    } else {
                        0
                    };
                    (cp.offset(), row - cp.row, fast_end)
                }
                None => (self.start, row, if all_no_quotes { data.len() } else { 0 }),
            }
        };

        if rem > 0 && pos < fast_end {
            let (new_pos, new_rem) = skip_newlines_fast(data, pos, fast_end, rem);
            pos = new_pos;
            rem = new_rem;
            if rem == 0 {
                return (pos, fast_end);
            }
            if fast_end == data.len() && pos < data.len() {
                return (data.len(), fast_end);
            }
        }

        while rem > 0 && pos < data.len() {
            pos = self.format.row_end(data, pos);
            rem -= 1;
        }
        (pos, fast_end)
    }
}

#[inline]
fn next_newline(data: &[u8], start: usize, end: usize) -> usize {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        let ptr = data.as_ptr();
        let mut pos = start;
        unsafe {
            let v_nl = vdupq_n_u8(b'\n');
            while pos + 64 <= end {
                let c0 = vceqq_u8(vld1q_u8(ptr.add(pos)), v_nl);
                let c1 = vceqq_u8(vld1q_u8(ptr.add(pos + 16)), v_nl);
                let c2 = vceqq_u8(vld1q_u8(ptr.add(pos + 32)), v_nl);
                let c3 = vceqq_u8(vld1q_u8(ptr.add(pos + 48)), v_nl);
                if vmaxvq_u8(vorrq_u8(vorrq_u8(c0, c1), vorrq_u8(c2, c3))) != 0 {
                    break;
                }
                pos += 64;
            }
            while pos + 16 <= end {
                let eq = vceqq_u8(vld1q_u8(ptr.add(pos)), v_nl);
                if vmaxvq_u8(eq) != 0 {
                    let m = neon_mask(eq);
                    return pos + (m.trailing_zeros() >> 2) as usize + 1;
                }
                pos += 16;
            }
        }
        while pos < end {
            if data[pos] == b'\n' {
                return pos + 1;
            }
            pos += 1;
        }
        end
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        memchr(b'\n', &data[start..end]).map_or(end, |i| start + i + 1)
    }
}

#[inline]
fn skip_newlines_fast(data: &[u8], mut pos: usize, end: usize, mut rem: usize) -> (usize, usize) {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        let ptr = data.as_ptr();
        unsafe {
            let v_nl = vdupq_n_u8(b'\n');
            while pos + 64 <= end {
                let c0 = vceqq_u8(vld1q_u8(ptr.add(pos)), v_nl);
                let c1 = vceqq_u8(vld1q_u8(ptr.add(pos + 16)), v_nl);
                let c2 = vceqq_u8(vld1q_u8(ptr.add(pos + 32)), v_nl);
                let c3 = vceqq_u8(vld1q_u8(ptr.add(pos + 48)), v_nl);
                let any = vorrq_u8(vorrq_u8(c0, c1), vorrq_u8(c2, c3));
                if vmaxvq_u8(any) == 0 {
                    pos += 64;
                    continue;
                }
                let m0 = neon_mask(c0);
                let m1 = neon_mask(c1);
                let m2 = neon_mask(c2);
                let m3 = neon_mask(c3);
                let count =
                    (m0.count_ones() + m1.count_ones() + m2.count_ones() + m3.count_ones())
                        as usize;
                if count < rem {
                    rem -= count;
                    pos += 64;
                    continue;
                }
                for (lane, mut m) in [(0usize, m0), (16, m1), (32, m2), (48, m3)] {
                    let c = m.count_ones() as usize;
                    if c < rem {
                        rem -= c;
                        continue;
                    }
                    while rem > 1 {
                        m &= m - 1;
                        rem -= 1;
                    }
                    let rel = (m.trailing_zeros() >> 2) as usize;
                    return (pos + lane + rel + 1, 0);
                }
            }
            while pos + 16 <= end {
                let eq = vceqq_u8(vld1q_u8(ptr.add(pos)), v_nl);
                if vmaxvq_u8(eq) != 0 {
                    let mut m = neon_mask(eq);
                    let count = m.count_ones() as usize;
                    if count < rem {
                        rem -= count;
                        pos += 16;
                        continue;
                    }
                    while rem > 1 {
                        m &= m - 1;
                        rem -= 1;
                    }
                    let rel = (m.trailing_zeros() >> 2) as usize;
                    return (pos + rel + 1, 0);
                }
                pos += 16;
            }
        }
        while pos < end {
            if data[pos] == b'\n' {
                pos += 1;
                rem -= 1;
                if rem == 0 {
                    return (pos, 0);
                }
            } else {
                pos += 1;
            }
        }
        (pos, rem)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let base = pos;
        for i in memchr_iter(b'\n', &data[base..end]) {
            pos = base + i + 1;
            rem -= 1;
            if rem == 0 {
                return (pos, 0);
            }
        }
        (pos, rem)
    }
}

fn scan_initial_prefix(
    data: &[u8],
    start: usize,
    format: Format,
    max_rows: usize,
) -> (Vec<Checkpoint>, usize, usize, bool) {
    let mut checkpoints: Vec<Checkpoint> = Vec::with_capacity(max_rows / STRIDE + 1);
    let mut pos = start;
    let mut rows = 0usize;
    let mut span_start = start;
    while pos < data.len() && rows < max_rows {
        if rows % STRIDE == 0 {
            if let Some(prev) = checkpoints.last_mut() {
                let no_quotes = format
                    .quote
                    .is_none_or(|q| memchr(q, &data[span_start..pos]).is_none());
                *prev = Checkpoint::new(prev.row, prev.offset(), no_quotes);
            }
            checkpoints.push(Checkpoint::new(rows, pos, false));
            span_start = pos;
        }
        pos = format.row_end(data, pos);
        rows += 1;
    }
    let has_quotes = format
        .quote
        .is_some_and(|q| memchr(q, &data[start..pos]).is_some());
    if let Some(last) = checkpoints.last_mut() {
        let no_quotes = if !has_quotes {
            true
        } else {
            format
                .quote
                .is_none_or(|q| memchr(q, &data[span_start..pos]).is_none())
        };
        *last = Checkpoint::new(last.row, last.offset(), no_quotes);
    }
    (checkpoints, rows, pos, has_quotes)
}

struct ChunkResult {
    checkpoints: Vec<Checkpoint>,
    rows: usize,
    end_in_quote: bool,
    has_quotes: bool,
    /// Byte offsets where the first 4 optimistic rows cleanly ended (in_quote == false),
    /// allowing O(1) resynchronization when a multiline quoted field crosses a chunk boundary.
    sync_ends: [usize; 4],
}

impl Index {
    fn build_rest(&self, data: &[u8], start: usize, initial_rows: usize, format: Format) {
        if let Some(q) = format.quote
            && (q == format.delimiter || q == b'\n' || format.delimiter == b'\n')
        {
            self.build_sequential_fallback(data, start, initial_rows, format);
            return;
        }

        let remaining = data.len().saturating_sub(start);
        let threads = if remaining >= PARALLEL_THRESHOLD_BYTES {
            thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(1)
                .clamp(1, MAX_INDEX_THREADS)
        } else {
            1
        };

        // Size chunks so files up to ~160 MB finish in a single parallel wave (1 thread spawn),
        // while multi-GB files stream checkpoints progressively every ~128-160 MB.
        let chunk_bytes = if threads > 1 {
            remaining
                .div_ceil(threads)
                .clamp(MIN_CHUNK_BYTES, MAX_CHUNK_BYTES)
        } else {
            MAX_CHUNK_BYTES
        };

        self.build_chunked(data, start, initial_rows, format, chunk_bytes, threads);
    }

    fn build_chunked(
        &self,
        data: &[u8],
        start: usize,
        initial_rows: usize,
        format: Format,
        chunk_bytes: usize,
        threads: usize,
    ) {
        let chunks = split_chunks(data, start, chunk_bytes);
        let mut total_rows = initial_rows;
        let mut prev_in_quote = false;
        let batch_size = threads.max(1);

        for batch in chunks.chunks(batch_size) {
            if self.cancelled.load(Ordering::Relaxed) {
                return;
            }
            if batch.len() == 1 || threads <= 1 {
                let mut out = Vec::with_capacity(batch.len());
                for range in batch {
                    out.push(scan_chunk(data, range.clone(), format, prev_in_quote));
                    prev_in_quote = out.last().unwrap().end_in_quote;
                }
                let batch_end = batch.last().unwrap().end;
                self.commit_batch(&mut total_rows, out, batch_end);
                continue;
            }

            // Current thread processes chunk 0 while spawning `batch.len() - 1` workers.
            let results: Vec<ChunkResult> = thread::scope(|scope| {
                let handles: Vec<_> = batch[1..]
                    .iter()
                    .map(|range| {
                        let range = range.clone();
                        scope.spawn(move || scan_chunk(data, range, format, false))
                    })
                    .collect();
                let first = scan_chunk(data, batch[0].clone(), format, prev_in_quote);
                let mut all = Vec::with_capacity(batch.len());
                all.push(first);
                for h in handles {
                    all.push(h.join().unwrap());
                }
                all
            });

            let mut fixed = Vec::with_capacity(results.len());
            for (i, (range, res)) in batch.iter().zip(results).enumerate() {
                let assumed = if i == 0 { prev_in_quote } else { false };
                let res = if assumed == prev_in_quote {
                    res
                } else if !res.has_quotes && prev_in_quote {
                    ChunkResult {
                        checkpoints: Vec::new(),
                        rows: 0,
                        end_in_quote: true,
                        has_quotes: false,
                        sync_ends: [0; 4],
                    }
                } else {
                    resync_chunk(data, range.clone(), format, res)
                };
                prev_in_quote = res.end_in_quote;
                fixed.push(res);
            }

            let batch_end = batch.last().unwrap().end;
            self.commit_batch(&mut total_rows, fixed, batch_end);
        }

        self.rows.store(total_rows, Ordering::Release);
        self.scanned.store(data.len(), Ordering::Relaxed);
        self.done.store(true, Ordering::Release);
    }

    fn commit_batch(&self, total_rows: &mut usize, results: Vec<ChunkResult>, batch_end: usize) {
        let mut any_quotes = false;
        let extra_cps: usize = results.iter().map(|r| r.checkpoints.len()).sum();
        {
            let mut checkpoints = self.checkpoints.write().unwrap();
            checkpoints.reserve(extra_cps);
            for res in results {
                any_quotes |= res.has_quotes;
                let base_row = *total_rows;
                for cp in res.checkpoints {
                    checkpoints.push(Checkpoint::new(
                        base_row + cp.row,
                        cp.offset(),
                        cp.no_quotes(),
                    ));
                }
                *total_rows += res.rows;
            }
        }
        if any_quotes {
            self.any_quotes.store(true, Ordering::Relaxed);
        }
        self.rows.store(*total_rows, Ordering::Release);
        self.scanned.store(batch_end, Ordering::Relaxed);
    }

    fn build_sequential_fallback(
        &self,
        data: &[u8],
        start: usize,
        initial_rows: usize,
        format: Format,
    ) {
        let mut pos = start;
        let mut rows = initial_rows;
        let mut batch = Vec::with_capacity(256);
        while pos < data.len() {
            if self.cancelled.load(Ordering::Relaxed) {
                return;
            }
            if rows % STRIDE == 0 {
                batch.push(Checkpoint::new(rows, pos, false));
                if batch.len() >= 256 {
                    self.checkpoints.write().unwrap().append(&mut batch);
                    self.rows.store(rows, Ordering::Release);
                    self.scanned.store(pos, Ordering::Relaxed);
                }
            }
            pos = format.row_end(data, pos);
            rows += 1;
        }
        if !batch.is_empty() {
            self.checkpoints.write().unwrap().append(&mut batch);
        }
        self.any_quotes.store(true, Ordering::Relaxed);
        self.rows.store(rows, Ordering::Release);
        self.scanned.store(data.len(), Ordering::Relaxed);
        self.done.store(true, Ordering::Release);
    }
}

/// Splits `data[start..]` into chunks ending immediately after `\n` (or at EOF),
/// ensuring a chunk boundary never splits a `""` escaped quote pair.
fn split_chunks(data: &[u8], start: usize, chunk_bytes: usize) -> Vec<Range<usize>> {
    let chunk_bytes = chunk_bytes.max(1);
    let mut chunks = Vec::new();
    let mut cur = start;
    while cur < data.len() {
        let target = cur.saturating_add(chunk_bytes).min(data.len());
        let end = if target >= data.len() {
            data.len()
        } else {
            match memchr(b'\n', &data[target..]) {
                Some(i) => target + i + 1,
                None => data.len(),
            }
        };
        chunks.push(cur..end);
        cur = end;
    }
    chunks
}

fn scan_chunk_no_quotes(chunk: &[u8], base_offset: usize) -> ChunkResult {
    let mut checkpoints = Vec::with_capacity(chunk.len() / (STRIDE * 40) + 2);
    checkpoints.push(Checkpoint::new(0, base_offset, true));
    let mut rows = 1usize;
    let mut next_cp = STRIDE;
    let len = chunk.len();

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        let ptr = chunk.as_ptr();
        let mut pos = 0usize;
        // Scan all bytes except the very last byte if it's '\n' (since a trailing '\n'
        // ends the last row of the chunk without starting a new row inside this chunk).
        let scan_len = if chunk.last() == Some(&b'\n') {
            len - 1
        } else {
            len
        };
        unsafe {
            let v_nl = vdupq_n_u8(b'\n');
            while pos + 64 <= scan_len {
                let c0 = vceqq_u8(vld1q_u8(ptr.add(pos)), v_nl);
                let c1 = vceqq_u8(vld1q_u8(ptr.add(pos + 16)), v_nl);
                let c2 = vceqq_u8(vld1q_u8(ptr.add(pos + 32)), v_nl);
                let c3 = vceqq_u8(vld1q_u8(ptr.add(pos + 48)), v_nl);
                let any = vorrq_u8(vorrq_u8(c0, c1), vorrq_u8(c2, c3));
                if vmaxvq_u8(any) == 0 {
                    pos += 64;
                    continue;
                }
                let m0 = neon_mask(c0);
                let m1 = neon_mask(c1);
                let m2 = neon_mask(c2);
                let m3 = neon_mask(c3);
                let count =
                    (m0.count_ones() + m1.count_ones() + m2.count_ones() + m3.count_ones())
                        as usize;
                if rows + count <= next_cp {
                    rows += count;
                    pos += 64;
                    continue;
                }
                for (lane, mut m) in [(0usize, m0), (16, m1), (32, m2), (48, m3)] {
                    while m != 0 {
                        let rel = (m.trailing_zeros() >> 2) as usize;
                        if rows == next_cp {
                            checkpoints.push(Checkpoint::new(
                                rows,
                                base_offset + pos + lane + rel + 1,
                                true,
                            ));
                            next_cp += STRIDE;
                        }
                        rows += 1;
                        m &= m - 1;
                    }
                }
                pos += 64;
            }
            while pos + 16 <= scan_len {
                let eq = vceqq_u8(vld1q_u8(ptr.add(pos)), v_nl);
                if vmaxvq_u8(eq) != 0 {
                    let mut m = neon_mask(eq);
                    let count = m.count_ones() as usize;
                    if rows + count <= next_cp {
                        rows += count;
                    } else {
                        while m != 0 {
                            let rel = (m.trailing_zeros() >> 2) as usize;
                            if rows == next_cp {
                                checkpoints.push(Checkpoint::new(
                                    rows,
                                    base_offset + pos + rel + 1,
                                    true,
                                ));
                                next_cp += STRIDE;
                            }
                            rows += 1;
                            m &= m - 1;
                        }
                    }
                }
                pos += 16;
            }
        }
        while pos < scan_len {
            if chunk[pos] == b'\n' {
                if rows == next_cp {
                    checkpoints.push(Checkpoint::new(rows, base_offset + pos + 1, true));
                    next_cp += STRIDE;
                }
                rows += 1;
            }
            pos += 1;
        }
    }

    #[cfg(not(target_arch = "aarch64"))]
    {
        for i in memchr_iter(b'\n', chunk) {
            let next = i + 1;
            if next < len {
                if rows == next_cp {
                    checkpoints.push(Checkpoint::new(rows, base_offset + next, true));
                    next_cp += STRIDE;
                }
                rows += 1;
            }
        }
    }

    ChunkResult {
        checkpoints,
        rows,
        end_in_quote: false,
        has_quotes: false,
        sync_ends: [0; 4],
    }
}

/// Resynchronizes an optimistic (`start_in_quote = false`) chunk result when the previous
/// chunk actually ended inside a quoted multiline field. Usually matches one of the first
/// 4 row boundaries in O(1) without re-scanning the chunk; falls back to full re-scan if not.
fn resync_chunk(
    data: &[u8],
    range: Range<usize>,
    format: Format,
    mut opt: ChunkResult,
) -> ChunkResult {
    let Some(quote) = format.quote else {
        return opt;
    };
    let end = range.end;
    let Some(after_quote) = skip_quoted_bounded(data, range.start, end, quote) else {
        return ChunkResult {
            checkpoints: Vec::new(),
            rows: 0,
            end_in_quote: true,
            has_quotes: true,
            sync_ends: [0; 4],
        };
    };
    match finish_row_outside_quote(data, after_quote, end, format.delimiter, quote, None) {
        RowScan::HitEnd { in_quote } => ChunkResult {
            checkpoints: Vec::new(),
            rows: 0,
            end_in_quote: in_quote,
            has_quotes: true,
            sync_ends: [0; 4],
        },
        RowScan::EndedAt(sync_pos) => {
            if let Some(j) = opt.sync_ends.iter().position(|&p| p == sync_pos) {
                let drop_rows = j + 1;
                opt.rows -= drop_rows;
                if opt.rows == 0 {
                    opt.checkpoints.clear();
                } else {
                    debug_assert!(opt.checkpoints[0].row == 0);
                    opt.checkpoints[0] = Checkpoint::new(0, sync_pos, false);
                    for cp in &mut opt.checkpoints[1..] {
                        cp.row -= drop_rows;
                    }
                }
                opt
            } else {
                scan_chunk(data, range, format, true)
            }
        }
    }
}

fn scan_chunk(
    data: &[u8],
    range: Range<usize>,
    format: Format,
    start_in_quote: bool,
) -> ChunkResult {
    let chunk = &data[range.start..range.end];
    debug_assert!(!chunk.is_empty());

    let Some(quote) = format.quote.filter(|&q| memchr(q, chunk).is_some()) else {
        if start_in_quote {
            return ChunkResult {
                checkpoints: Vec::new(),
                rows: 0,
                end_in_quote: true,
                has_quotes: false,
                sync_ends: [0; 4],
            };
        }
        return scan_chunk_no_quotes(chunk, range.start);
    };

    let delim = format.delimiter;
    let end = range.end;
    let mut pos = range.start;

    if start_in_quote {
        let Some(after_quote) = skip_quoted_bounded(data, pos, end, quote) else {
            return ChunkResult {
                checkpoints: Vec::new(),
                rows: 0,
                end_in_quote: true,
                has_quotes: true,
                sync_ends: [0; 4],
            };
        };
        pos = after_quote;
        match finish_row_outside_quote(data, pos, end, delim, quote, None) {
            RowScan::EndedAt(next_pos) => pos = next_pos,
            RowScan::HitEnd { in_quote } => {
                return ChunkResult {
                    checkpoints: Vec::new(),
                    rows: 0,
                    end_in_quote: in_quote,
                    has_quotes: true,
                    sync_ends: [0; 4],
                };
            }
        }
    }

    let mut checkpoints = Vec::with_capacity((end - pos) / (STRIDE * 64) + 2);
    let mut rows = 0usize;
    let mut next_cp = 0usize;
    let mut sync_ends = [0usize; 4];
    while pos < end {
        if rows == next_cp {
            checkpoints.push(Checkpoint::new(rows, pos, false));
            next_cp += STRIDE;
        }
        let row_idx = rows;
        rows += 1;
        match finish_row_outside_quote(data, pos, end, delim, quote, Some(pos)) {
            RowScan::EndedAt(next_pos) => {
                if row_idx < sync_ends.len() {
                    sync_ends[row_idx] = next_pos;
                }
                pos = next_pos;
            }
            RowScan::HitEnd { in_quote } => {
                return ChunkResult {
                    checkpoints,
                    rows,
                    end_in_quote: in_quote,
                    has_quotes: true,
                    sync_ends,
                };
            }
        }
    }
    ChunkResult {
        checkpoints,
        rows,
        end_in_quote: false,
        has_quotes: true,
        sync_ends,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::CSV;
    use std::fs;

    fn open_bytes(bytes: &[u8]) -> (tempfile::NamedTempFile, Source) {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), bytes).unwrap();
        let src = Source::open(file.path(), None, Some(b'"')).unwrap();
        src.wait_until_indexed();
        (file, src)
    }

    #[test]
    fn rejects_utf16_le_and_be() {
        for bom in [b"\xff\xfea\0,\0b\0\n\0".as_slice(), b"\xfe\xff\0a\0,\0b\0\n"] {
            let file = tempfile::NamedTempFile::new().unwrap();
            fs::write(file.path(), bom).unwrap();
            let err = Source::open(file.path(), None, Some(b'"'))
                .err()
                .expect("should reject UTF-16");
            assert!(err.to_string().contains("UTF-16"), "{err}");
        }
    }

    #[test]
    fn handles_empty_and_bom_only_files() {
        for content in [b"".as_slice(), BOM] {
            let (_f, src) = open_bytes(content);
            assert!(src.is_indexed());
            assert_eq!(src.rows(), 0);
            assert_eq!(
                src.percent_indexed(),
                100.min(content.len() * 100 / content.len().max(1))
            );
            assert_eq!(src.row(0), b"");
            assert_eq!(src.row_start(0), content.len());
            assert_eq!(src.checkpoint_for_offset(0), (0, content.len()));
            assert_eq!(
                src.checkpoint_for_offset(content.len()),
                (0, content.len())
            );
            assert_eq!(src.rows_from(0).count(), 0);
            assert_eq!(src.line_ending(), b"\n");
            assert_eq!(src.bom(), content);
        }
    }

    #[test]
    fn stride_boundaries_and_offset_apis() {
        let mut content = String::from("\u{feff}");
        let mut expected_starts = Vec::new();
        for i in 0..600 {
            expected_starts.push(content.len());
            content.push_str(&format!("{i},row_{i}\r\n"));
        }
        let (_f, src) = open_bytes(content.as_bytes());
        assert_eq!(src.bom(), BOM);
        assert_eq!(src.line_ending(), b"\r\n");
        assert_eq!(src.rows(), 600);
        assert_eq!(src.data(), content.as_bytes());

        for r in [0, 1, 63, 64, 65, 127, 128, 255, 256, 257, 511, 512, 599] {
            assert_eq!(src.row_start(r), expected_starts[r], "row {r}");
            let row = src.row(r);
            assert_eq!(row, format!("{r},row_{r}\r\n").as_bytes());
            let (cp_row, cp_off) = src.checkpoint_for_offset(expected_starts[r] + 2);
            assert!(cp_off <= expected_starts[r] + 2);
            assert!(cp_row <= r);
            assert_eq!(src.row_start(cp_row), cp_off);
        }
        assert_eq!(src.row_start(600), content.len());
        assert_eq!(src.row_start(9999), content.len());
        assert_eq!(src.row(600), b"");
        assert_eq!(src.checkpoint_for_offset(0), (0, BOM.len()));
        assert_eq!(src.checkpoint_for_offset(BOM.len()), (0, BOM.len()));
    }

    #[test]
    fn parallel_chunked_indexing_matches_sequential_on_tricky_boundaries() {
        let mut s = String::new();
        for i in 0..120 {
            match i % 6 {
                0 => s.push_str(&format!("{i},plain,row\n")),
                1 => s.push_str(&format!(
                    "{i},\"multi\nline\n\"\"escaped\"\"\nfield\",z\r\n"
                )),
                2 => s.push_str(&format!("{i},5\" pipe,6\" pipe\n")),
                3 => s.push_str(&format!(
                    "{i},\"very long quoted\n{}\n{}\nend\",\"second\nquoted\"\n",
                    "line_a_".repeat(20),
                    "line_b_".repeat(20),
                )),
                4 => s.push_str(&format!("{i},\"a\"b\"c,\"d\ne\"f\n")),
                _ => s.push_str(&format!("{i},\"\"\"\",\"\"\n")),
            }
        }
        s.push_str("last,no_newline");
        let data = s.as_bytes();

        let mut expected_starts = Vec::new();
        let mut pos = 0;
        while pos < data.len() {
            expected_starts.push(pos);
            pos = CSV.row_end(data, pos);
        }

        for chunk_bytes in [16, 37, 64, 128, 512] {
            for threads in [1, 4] {
                let index = Index::default();
                index.build_chunked(data, 0, 0, CSV, chunk_bytes, threads);
                assert!(index.done.load(Ordering::Acquire));
                assert_eq!(
                    index.rows.load(Ordering::Acquire),
                    expected_starts.len(),
                    "chunk_bytes={chunk_bytes} threads={threads}"
                );
                let cps = index.checkpoints.read().unwrap();
                assert!(!cps.is_empty());
                for w in cps.windows(2) {
                    assert!(w[0].row < w[1].row);
                    assert!(w[0].offset() < w[1].offset());
                }
                for cp in cps.iter() {
                    assert_eq!(
                        expected_starts[cp.row],
                        cp.offset(),
                        "bad checkpoint at row {} (chunk_bytes={chunk_bytes}, threads={threads})",
                        cp.row
                    );
                }
            }
        }
    }

    #[test]
    fn no_quotes_neon_chunk_matches_sequential_across_alignments() {
        // Test empty lines, 1-byte lines, CRLF, missing final LF, and exact STRIDE multiples.
        let mut s = String::new();
        for i in 0..300 {
            if i % 7 == 0 {
                s.push('\n');
            } else {
                s.push_str(&format!("r{i},{}\n", "x".repeat(i % 23)));
            }
        }
        s.push_str("tail_no_nl");
        let data = s.as_bytes();
        let mut expected_starts = Vec::new();
        let mut pos = 0;
        while pos < data.len() {
            expected_starts.push(pos);
            pos = CSV.row_end(data, pos);
        }
        let res = scan_chunk_no_quotes(data, 0);
        assert_eq!(res.rows, expected_starts.len());
        for cp in &res.checkpoints {
            assert_eq!(expected_starts[cp.row], cp.offset(), "row {}", cp.row);
        }
    }

    #[test]
    fn concurrent_reads_while_indexing_large_file() {
        let mut content = String::with_capacity(6 * 1024 * 1024);
        for i in 0..100_000 {
            if i % 50 == 0 {
                content.push_str(&format!("{i},\"multi\nline {i}\",5\" pipe\n"));
            } else {
                content.push_str(&format!(
                    "{i},alpha_{i},beta_{i},gamma_{i},delta_{i}\n"
                ));
            }
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), &content).unwrap();

        let src = Source::open(file.path(), None, Some(b'"')).unwrap();
        assert!(src.rows() >= SYNC_INITIAL_ROWS);
        assert_eq!(src.row(0), b"0,\"multi\nline 0\",5\" pipe\n");

        thread::scope(|scope| {
            for t in 0..4 {
                let src = &src;
                scope.spawn(move || {
                    for k in 0..200 {
                        let known = src.rows();
                        let target = (t * 997 + k * 37) % known.max(1);
                        let row = src.row(target);
                        assert!(!row.is_empty());
                        let prefix = format!("{target},");
                        assert!(row.starts_with(prefix.as_bytes()));
                    }
                });
            }
        });

        src.wait_until_indexed();
        assert_eq!(src.rows(), 100_000);
        assert_eq!(src.percent_indexed(), 100);
        assert_eq!(
            src.row(99_999),
            b"99999,alpha_99999,beta_99999,gamma_99999,delta_99999\n"
        );
    }
}
