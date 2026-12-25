use std::borrow::Cow;
use std::io::Write;

use anyhow::{Result, bail};
use memchr::{memchr, memchr2, memchr3, memchr_iter};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Format {
    pub delimiter: u8,
    pub quote: Option<u8>,
}

pub const CSV: Format = Format {
    delimiter: b',',
    quote: Some(b'"'),
};

const SNIFF_BYTES: usize = 64 * 1024;
const SNIFF_ROWS: usize = 50;

pub(crate) enum RowScan {
    EndedAt(usize),
    HitEnd { in_quote: bool },
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
pub(crate) unsafe fn neon_mask(cmp: std::arch::aarch64::uint8x16_t) -> u64 {
    use std::arch::aarch64::*;
    unsafe {
        let narrowed = vshrn_n_u16(vreinterpretq_u16_u8(cmp), 4);
        vget_lane_u64(vreinterpret_u64_u8(narrowed), 0) & 0x1111_1111_1111_1111
    }
}

impl Format {
    /// Picks the delimiter that splits the leading rows most consistently.
    pub fn sniff_delimiter(data: &[u8], quote: Option<u8>) -> u8 {
        let head = &data[..data.len().min(SNIFF_BYTES)];
        if head.is_empty() {
            return b',';
        }
        let mut best = (b',', (0usize, 0usize));
        for delimiter in *b",\t;|" {
            if memchr(delimiter, head).is_none() {
                continue;
            }
            let format = Format { delimiter, quote };
            let end0 = format.row_end(head, 0);
            let width = format.field_count(split_ending(&head[..end0]).0);
            if width < 2 {
                continue;
            }
            let mut matching = 1usize;
            let mut rows = 1usize;
            let mut pos = end0;
            while pos < head.len() && rows < SNIFF_ROWS {
                let end = format.row_end(head, pos);
                if end == head.len() && head.len() < data.len() {
                    break;
                }
                if format.field_count(split_ending(&head[pos..end]).0) == width {
                    matching += 1;
                }
                rows += 1;
                pos = end;
            }
            if (matching, width) > best.1 {
                best = (delimiter, (matching, width));
            }
        }
        best.0
    }

    /// Offset just past the row starting at `start`, including its line ending.
    #[inline]
    pub fn row_end(&self, data: &[u8], start: usize) -> usize {
        let Some(quote) = self.quote else {
            return memchr(b'\n', &data[start..]).map_or(data.len(), |i| start + i + 1);
        };
        if quote == self.delimiter || quote == b'\n' || self.delimiter == b'\n' {
            return self.row_end_fallback(data, start);
        }
        match finish_row_outside_quote(data, start, data.len(), self.delimiter, quote, Some(start))
        {
            RowScan::EndedAt(end) => end,
            RowScan::HitEnd { .. } => data.len(),
        }
    }

    fn row_end_fallback(&self, data: &[u8], start: usize) -> usize {
        let mut pos = start;
        loop {
            pos = self.field_end(data, pos);
            match data.get(pos) {
                None => return data.len(),
                Some(b'\n') => return pos + 1,
                Some(_) => pos += 1,
            }
        }
    }

    /// Splits a row (without its line ending) into raw, still-quoted fields.
    pub fn fields<'a>(&self, row: &'a [u8]) -> Vec<&'a [u8]> {
        let cap = (row.len() / 7 + 1).clamp(4, 256);
        let mut fields = Vec::with_capacity(cap);
        self.fields_into(row, &mut fields);
        fields
    }

    /// Splits a row (without its line ending) into `out`, reusing its allocation.
    pub fn fields_into<'a>(&self, row: &'a [u8], out: &mut Vec<&'a [u8]>) {
        out.clear();
        #[cfg(target_arch = "aarch64")]
        {
            self.fields_into_neon(row, out);
            return;
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let delim = self.delimiter;
            let Some(quote) = self.quote.filter(|&q| memchr(q, row).is_some()) else {
                let mut start = 0;
                for i in memchr_iter(delim, row) {
                    out.push(&row[start..i]);
                    start = i + 1;
                }
                out.push(&row[start..]);
                return;
            };
            let len = row.len();
            let mut pos = 0;
            loop {
                let start = pos;
                let end = field_end_in_row(row, pos, delim, quote);
                out.push(&row[start..end]);
                if end == len {
                    return;
                }
                pos = end + 1;
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn fields_into_neon<'a>(&self, row: &'a [u8], out: &mut Vec<&'a [u8]>) {
        use std::arch::aarch64::*;
        let delim = self.delimiter;
        let len = row.len();
        let ptr = row.as_ptr();
        let mut field_start = 0usize;
        let mut pos = 0usize;

        match self.quote {
            None => unsafe {
                let v_d = vdupq_n_u8(delim);
                while pos + 16 <= len {
                    let eq = vceqq_u8(vld1q_u8(ptr.add(pos)), v_d);
                    if vmaxvq_u8(eq) != 0 {
                        let mut m = neon_mask(eq);
                        while m != 0 {
                            let rel = (m.trailing_zeros() >> 2) as usize;
                            let idx = pos + rel;
                            out.push(std::slice::from_raw_parts(
                                ptr.add(field_start),
                                idx - field_start,
                            ));
                            field_start = idx + 1;
                            m &= m - 1;
                        }
                    }
                    pos += 16;
                }
                while pos < len {
                    if *ptr.add(pos) == delim {
                        out.push(std::slice::from_raw_parts(
                            ptr.add(field_start),
                            pos - field_start,
                        ));
                        field_start = pos + 1;
                    }
                    pos += 1;
                }
                out.push(&row[field_start..]);
            },
            Some(quote) => unsafe {
                let v_d = vdupq_n_u8(delim);
                'outer: while pos + 16 <= len {
                    if pos == field_start && *ptr.add(pos) == quote {
                        let after = skip_quoted_bounded(row, pos + 1, len, quote).unwrap_or(len);
                        pos = after;
                        if pos == len {
                            break 'outer;
                        }
                        if *ptr.add(pos) == delim {
                            out.push(std::slice::from_raw_parts(
                                ptr.add(field_start),
                                pos - field_start,
                            ));
                            pos += 1;
                            field_start = pos;
                        }
                        continue 'outer;
                    }
                    let eq_d = vceqq_u8(vld1q_u8(ptr.add(pos)), v_d);
                    if vmaxvq_u8(eq_d) == 0 {
                        pos += 16;
                        continue;
                    }
                    let mut m = neon_mask(eq_d);
                    while m != 0 {
                        let rel = (m.trailing_zeros() >> 2) as usize;
                        let idx = pos + rel;
                        out.push(std::slice::from_raw_parts(
                            ptr.add(field_start),
                            idx - field_start,
                        ));
                        field_start = idx + 1;
                        if field_start < len && *ptr.add(field_start) == quote {
                            pos = field_start;
                            continue 'outer;
                        }
                        m &= m - 1;
                    }
                    pos += 16;
                }
                while pos < len {
                    if pos == field_start && *ptr.add(pos) == quote {
                        pos = skip_quoted_bounded(row, pos + 1, len, quote).unwrap_or(len);
                        if pos == len {
                            break;
                        }
                    }
                    if *ptr.add(pos) == delim {
                        out.push(std::slice::from_raw_parts(
                            ptr.add(field_start),
                            pos - field_start,
                        ));
                        field_start = pos + 1;
                    }
                    pos += 1;
                }
                out.push(&row[field_start..]);
            },
        }
    }

    /// Counts fields in a row (without its line ending) without allocating.
    #[inline]
    pub fn field_count(&self, row: &[u8]) -> usize {
        #[cfg(target_arch = "aarch64")]
        {
            return self.field_count_neon(row);
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let delim = self.delimiter;
            let Some(quote) = self.quote.filter(|&q| memchr(q, row).is_some()) else {
                return memchr_iter(delim, row).count() + 1;
            };
            let len = row.len();
            let mut count = 0;
            let mut pos = 0;
            loop {
                let end = field_end_in_row(row, pos, delim, quote);
                count += 1;
                if end == len {
                    return count;
                }
                pos = end + 1;
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn field_count_neon(&self, row: &[u8]) -> usize {
        use std::arch::aarch64::*;
        let delim = self.delimiter;
        let len = row.len();
        let ptr = row.as_ptr();
        let mut count = 1usize;
        let mut pos = 0usize;
        let mut field_start = 0usize;

        match self.quote {
            None => memchr_iter(delim, row).count() + 1,
            Some(quote) => unsafe {
                let v_d = vdupq_n_u8(delim);
                'outer: while pos + 16 <= len {
                    if pos == field_start && *ptr.add(pos) == quote {
                        pos = skip_quoted_bounded(row, pos + 1, len, quote).unwrap_or(len);
                        if pos == len {
                            return count;
                        }
                        if *ptr.add(pos) == delim {
                            count += 1;
                            pos += 1;
                            field_start = pos;
                        }
                        continue 'outer;
                    }
                    let eq_d = vceqq_u8(vld1q_u8(ptr.add(pos)), v_d);
                    if vmaxvq_u8(eq_d) == 0 {
                        pos += 16;
                        continue;
                    }
                    let mut m = neon_mask(eq_d);
                    while m != 0 {
                        let rel = (m.trailing_zeros() >> 2) as usize;
                        count += 1;
                        field_start = pos + rel + 1;
                        if field_start < len && *ptr.add(field_start) == quote {
                            pos = field_start;
                            continue 'outer;
                        }
                        m &= m - 1;
                    }
                    pos += 16;
                }
                while pos < len {
                    if pos == field_start && *ptr.add(pos) == quote {
                        pos = skip_quoted_bounded(row, pos + 1, len, quote).unwrap_or(len);
                        if pos == len {
                            return count;
                        }
                    }
                    if *ptr.add(pos) == delim {
                        count += 1;
                        field_start = pos + 1;
                    }
                    pos += 1;
                }
                count
            },
        }
    }

    fn field_end(&self, data: &[u8], start: usize) -> usize {
        let mut pos = start;
        if let Some(quote) = self.quote
            && data.get(pos) == Some(&quote)
        {
            pos = skip_quoted_bounded(data, pos + 1, data.len(), quote).unwrap_or(data.len());
        }
        memchr2(self.delimiter, b'\n', &data[pos..]).map_or(data.len(), |i| pos + i)
    }

    /// Unquotes a raw field into bytes without UTF-8 validation.
    #[inline]
    pub fn decode_bytes<'a>(&self, raw: &'a [u8]) -> Cow<'a, [u8]> {
        let Some(quote) = self.quote.filter(|q| raw.first() == Some(q)) else {
            return Cow::Borrowed(raw);
        };
        let rest = &raw[1..];
        match memchr(quote, rest) {
            None => Cow::Borrowed(rest),
            Some(i) if i + 1 == rest.len() => Cow::Borrowed(&rest[..i]),
            Some(first) => Cow::Owned(unescape_quoted(rest, first, quote)),
        }
    }

    #[inline]
    pub fn decode<'a>(&self, raw: &'a [u8]) -> Cow<'a, str> {
        match self.decode_bytes(raw) {
            Cow::Borrowed(bytes) => String::from_utf8_lossy(bytes),
            Cow::Owned(bytes) => match String::from_utf8(bytes) {
                Ok(s) => Cow::Owned(s),
                Err(err) => Cow::Owned(String::from_utf8_lossy(err.as_bytes()).into_owned()),
            },
        }
    }

    /// Decodes a raw field, borrowing directly when possible or reusing `buf`.
    pub fn decode_into<'a>(&self, raw: &'a [u8], buf: &'a mut String) -> &'a str {
        let Some(quote) = self.quote.filter(|q| raw.first() == Some(q)) else {
            return lossy_into(raw, buf);
        };
        let rest = &raw[1..];
        match memchr(quote, rest) {
            None => lossy_into(rest, buf),
            Some(i) if i + 1 == rest.len() => lossy_into(&rest[..i], buf),
            Some(first) => {
                buf.clear();
                if quote.is_ascii() {
                    buf.reserve(rest.len());
                    push_lossy(buf, &rest[..first]);
                    let mut tail = &rest[first + 1..];
                    if tail.first() == Some(&quote) {
                        buf.push(quote as char);
                        tail = &tail[1..];
                        while let Some(i) = memchr(quote, tail) {
                            push_lossy(buf, &tail[..i]);
                            tail = &tail[i + 1..];
                            if tail.first() != Some(&quote) {
                                break;
                            }
                            buf.push(quote as char);
                            tail = &tail[1..];
                        }
                    }
                    push_lossy(buf, tail);
                } else {
                    let bytes = unescape_quoted(rest, first, quote);
                    push_lossy(buf, &bytes);
                }
                buf.as_str()
            }
        }
    }

    #[inline]
    pub fn encode<'a>(&self, value: &'a str) -> Result<Cow<'a, [u8]>> {
        let bytes = value.as_bytes();
        let (needs_quote, first_quote) = self.needs_quoting(bytes);
        if !needs_quote {
            return Ok(Cow::Borrowed(bytes));
        }
        let Some(quote) = self.quote else {
            bail!("{value:?} contains a delimiter or newline, but quoting is off");
        };
        let mut out = Vec::with_capacity(bytes.len() + 2 + usize::from(first_quote.is_some()) * 2);
        out.push(quote);
        match first_quote {
            None => out.extend_from_slice(bytes),
            Some(first) => {
                out.extend_from_slice(&bytes[..first]);
                out.push(quote);
                out.push(quote);
                let mut rest = &bytes[first + 1..];
                while let Some(i) = memchr(quote, rest) {
                    out.extend_from_slice(&rest[..i]);
                    out.push(quote);
                    out.push(quote);
                    rest = &rest[i + 1..];
                }
                out.extend_from_slice(rest);
            }
        }
        out.push(quote);
        Ok(Cow::Owned(out))
    }

    /// Streams an encoded field directly into `out` without intermediate allocations.
    #[inline]
    pub fn encode_to(&self, value: &str, out: &mut impl Write) -> Result<()> {
        let bytes = value.as_bytes();
        let (needs_quote, first_quote) = self.needs_quoting(bytes);
        if !needs_quote {
            out.write_all(bytes)?;
            return Ok(());
        }
        let Some(quote) = self.quote else {
            bail!("{value:?} contains a delimiter or newline, but quoting is off");
        };
        let q = [quote];
        let qq = [quote, quote];
        out.write_all(&q)?;
        match first_quote {
            None => out.write_all(bytes)?,
            Some(first) => {
                out.write_all(&bytes[..first])?;
                out.write_all(&qq)?;
                let mut rest = &bytes[first + 1..];
                while let Some(i) = memchr(quote, rest) {
                    out.write_all(&rest[..i])?;
                    out.write_all(&qq)?;
                    rest = &rest[i + 1..];
                }
                out.write_all(rest)?;
            }
        }
        out.write_all(&q)?;
        Ok(())
    }

    #[inline]
    fn needs_quoting(&self, bytes: &[u8]) -> (bool, Option<usize>) {
        if memchr3(self.delimiter, b'\n', b'\r', bytes).is_some() {
            let first_quote = self.quote.and_then(|q| memchr(q, bytes));
            (true, first_quote)
        } else if let Some(q) = self.quote {
            match memchr(q, bytes) {
                Some(i) => (true, Some(i)),
                None => (false, None),
            }
        } else {
            (false, None)
        }
    }

    pub fn parse(&self, text: &str) -> Vec<Vec<String>> {
        let data = text.as_bytes();
        let mut rows = Vec::new();
        let mut fields = Vec::new();
        let mut pos = 0;
        while pos < data.len() {
            let end = self.row_end(data, pos);
            self.fields_into(split_ending(&data[pos..end]).0, &mut fields);
            rows.push(fields.iter().map(|f| self.decode(f).into_owned()).collect());
            pos = end;
        }
        rows
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
pub(crate) fn skip_quoted_bounded(
    data: &[u8],
    mut pos: usize,
    end: usize,
    quote: u8,
) -> Option<usize> {
    use std::arch::aarch64::*;
    let ptr = data.as_ptr();
    unsafe {
        let v_q = vdupq_n_u8(quote);
        while pos + 16 <= end {
            let eq = vceqq_u8(vld1q_u8(ptr.add(pos)), v_q);
            if vmaxvq_u8(eq) != 0 {
                let mut m = neon_mask(eq);
                loop {
                    let rel = (m.trailing_zeros() >> 2) as usize;
                    let after = pos + rel + 1;
                    if after >= end {
                        return Some(end);
                    }
                    if *ptr.add(after) != quote {
                        return Some(after);
                    }
                    let next_rel = rel + 2;
                    if next_rel >= 16 {
                        pos += next_rel;
                        break;
                    }
                    m &= !0u64 << (next_rel << 2);
                    if m == 0 {
                        pos += 16;
                        break;
                    }
                }
                continue;
            }
            pos += 16;
            while pos + 64 <= end {
                let c0 = vceqq_u8(vld1q_u8(ptr.add(pos)), v_q);
                let c1 = vceqq_u8(vld1q_u8(ptr.add(pos + 16)), v_q);
                let c2 = vceqq_u8(vld1q_u8(ptr.add(pos + 32)), v_q);
                let c3 = vceqq_u8(vld1q_u8(ptr.add(pos + 48)), v_q);
                let any = vorrq_u8(vorrq_u8(c0, c1), vorrq_u8(c2, c3));
                if vmaxvq_u8(any) != 0 {
                    break;
                }
                pos += 64;
            }
        }
    }
    while pos < end {
        if data[pos] == quote {
            pos += 1;
            if pos >= end || data[pos] != quote {
                return Some(pos);
            }
        }
        pos += 1;
    }
    None
}

#[cfg(not(target_arch = "aarch64"))]
#[inline]
pub(crate) fn skip_quoted_bounded(
    data: &[u8],
    mut pos: usize,
    end: usize,
    quote: u8,
) -> Option<usize> {
    loop {
        let i = memchr(quote, &data[pos..end])?;
        pos += i + 1;
        if pos >= end || data[pos] != quote {
            return Some(pos);
        }
        pos += 1;
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
pub(crate) fn finish_row_outside_quote(
    data: &[u8],
    mut pos: usize,
    end: usize,
    delim: u8,
    quote: u8,
    row_start: Option<usize>,
) -> RowScan {
    use std::arch::aarch64::*;
    let ptr = data.as_ptr();
    let init_pos = pos;
    unsafe {
        let v_nl = vdupq_n_u8(b'\n');
        let v_q = vdupq_n_u8(quote);
        'outer: while pos + 16 <= end {
            while pos + 64 <= end {
                let v0 = vld1q_u8(ptr.add(pos));
                let v1 = vld1q_u8(ptr.add(pos + 16));
                let v2 = vld1q_u8(ptr.add(pos + 32));
                let v3 = vld1q_u8(ptr.add(pos + 48));
                let n0 = vceqq_u8(v0, v_nl);
                let n1 = vceqq_u8(v1, v_nl);
                let n2 = vceqq_u8(v2, v_nl);
                let n3 = vceqq_u8(v3, v_nl);
                let q0 = vceqq_u8(v0, v_q);
                let q1 = vceqq_u8(v1, v_q);
                let q2 = vceqq_u8(v2, v_q);
                let q3 = vceqq_u8(v3, v_q);
                let nl_any = vorrq_u8(vorrq_u8(n0, n1), vorrq_u8(n2, n3));
                let q_any = vorrq_u8(vorrq_u8(q0, q1), vorrq_u8(q2, q3));
                if vmaxvq_u8(vorrq_u8(nl_any, q_any)) == 0 {
                    pos += 64;
                    continue;
                }
                if vmaxvq_u8(q_any) == 0 {
                    let m0 = neon_mask(n0);
                    if m0 != 0 {
                        return RowScan::EndedAt(pos + (m0.trailing_zeros() >> 2) as usize + 1);
                    }
                    let m1 = neon_mask(n1);
                    if m1 != 0 {
                        return RowScan::EndedAt(
                            pos + 16 + (m1.trailing_zeros() >> 2) as usize + 1,
                        );
                    }
                    let m2 = neon_mask(n2);
                    if m2 != 0 {
                        return RowScan::EndedAt(
                            pos + 32 + (m2.trailing_zeros() >> 2) as usize + 1,
                        );
                    }
                    let m3 = neon_mask(n3);
                    return RowScan::EndedAt(pos + 48 + (m3.trailing_zeros() >> 2) as usize + 1);
                }
                break;
            }
            if pos + 16 > end {
                break;
            }
            let v = vld1q_u8(ptr.add(pos));
            let eq_nl = vceqq_u8(v, v_nl);
            let eq_q = vceqq_u8(v, v_q);
            let any = vorrq_u8(eq_nl, eq_q);
            if vmaxvq_u8(any) == 0 {
                pos += 16;
                continue;
            }
            let nl_m = neon_mask(eq_nl);
            let mut q_m = neon_mask(eq_q);
            let nl_rel = if nl_m != 0 {
                (nl_m.trailing_zeros() >> 2) as usize
            } else {
                16
            };
            while q_m != 0 {
                let q_rel = (q_m.trailing_zeros() >> 2) as usize;
                if q_rel >= nl_rel {
                    break;
                }
                let idx = pos + q_rel;
                let at_field_start = match row_start {
                    Some(rs) => idx == rs || *ptr.add(idx - 1) == delim,
                    None => idx > init_pos && *ptr.add(idx - 1) == delim,
                };
                if at_field_start {
                    pos = idx + 1;
                    loop {
                        let Some(after) = skip_quoted_bounded(data, pos, end, quote) else {
                            return RowScan::HitEnd { in_quote: true };
                        };
                        pos = after;
                        if pos >= end {
                            return RowScan::HitEnd { in_quote: false };
                        }
                        let next = *ptr.add(pos);
                        if next == b'\n' {
                            return RowScan::EndedAt(pos + 1);
                        }
                        if next == b'\r' && pos + 1 < end && *ptr.add(pos + 1) == b'\n' {
                            return RowScan::EndedAt(pos + 2);
                        }
                        if next == delim && pos + 1 < end && *ptr.add(pos + 1) == quote {
                            pos += 2;
                            continue;
                        }
                        continue 'outer;
                    }
                }
                q_m &= q_m - 1;
            }
            if nl_rel < 16 {
                return RowScan::EndedAt(pos + nl_rel + 1);
            }
            pos += 16;
        }
    }
    while pos < end {
        let b = data[pos];
        if b == b'\n' {
            return RowScan::EndedAt(pos + 1);
        }
        if b == quote {
            let at_field_start = match row_start {
                Some(rs) => pos == rs || data[pos - 1] == delim,
                None => pos > init_pos && data[pos - 1] == delim,
            };
            if at_field_start {
                let Some(after) = skip_quoted_bounded(data, pos + 1, end, quote) else {
                    return RowScan::HitEnd { in_quote: true };
                };
                pos = after;
                continue;
            }
        }
        pos += 1;
    }
    RowScan::HitEnd { in_quote: false }
}

#[cfg(not(target_arch = "aarch64"))]
#[inline]
pub(crate) fn finish_row_outside_quote(
    data: &[u8],
    mut pos: usize,
    end: usize,
    delim: u8,
    quote: u8,
    row_start: Option<usize>,
) -> RowScan {
    let init_pos = pos;
    while pos < end {
        let Some(i) = memchr2(quote, b'\n', &data[pos..end]) else {
            return RowScan::HitEnd { in_quote: false };
        };
        let idx = pos + i;
        if data[idx] == b'\n' {
            return RowScan::EndedAt(idx + 1);
        }
        let at_field_start = match row_start {
            Some(rs) => idx == rs || data[idx - 1] == delim,
            None => idx > init_pos && data[idx - 1] == delim,
        };
        if at_field_start {
            pos = idx + 1;
            loop {
                let Some(after) = skip_quoted_bounded(data, pos, end, quote) else {
                    return RowScan::HitEnd { in_quote: true };
                };
                pos = after;
                if pos >= end {
                    return RowScan::HitEnd { in_quote: false };
                }
                let next = data[pos];
                if next == b'\n' {
                    return RowScan::EndedAt(pos + 1);
                }
                if next == b'\r' && pos + 1 < end && data[pos + 1] == b'\n' {
                    return RowScan::EndedAt(pos + 2);
                }
                if next == delim && pos + 1 < end && data[pos + 1] == quote {
                    pos += 2;
                    continue;
                }
                break;
            }
        } else {
            pos = idx + 1;
        }
    }
    RowScan::HitEnd { in_quote: false }
}

#[cfg(not(target_arch = "aarch64"))]
#[inline]
fn field_end_in_row(row: &[u8], start: usize, delim: u8, quote: u8) -> usize {
    let mut pos = start;
    if row.get(pos) == Some(&quote) {
        pos = skip_quoted_bounded(row, pos + 1, row.len(), quote).unwrap_or(row.len());
        if pos == row.len() || row[pos] == delim {
            return pos;
        }
    }
    memchr(delim, &row[pos..]).map_or(row.len(), |i| pos + i)
}

fn unescape_quoted(rest: &[u8], first: usize, quote: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(rest.len());
    out.extend_from_slice(&rest[..first]);
    let mut tail = &rest[first + 1..];
    if tail.first() == Some(&quote) {
        out.push(quote);
        tail = &tail[1..];
        while let Some(i) = memchr(quote, tail) {
            out.extend_from_slice(&tail[..i]);
            tail = &tail[i + 1..];
            if tail.first() != Some(&quote) {
                break;
            }
            out.push(quote);
            tail = &tail[1..];
        }
    }
    out.extend_from_slice(tail);
    out
}

#[inline]
fn lossy_into<'a>(bytes: &'a [u8], buf: &'a mut String) -> &'a str {
    match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => {
            buf.clear();
            push_lossy(buf, bytes);
            buf.as_str()
        }
    }
}

#[inline]
fn push_lossy(buf: &mut String, bytes: &[u8]) {
    match std::str::from_utf8(bytes) {
        Ok(s) => buf.push_str(s),
        Err(_) => {
            for chunk in bytes.utf8_chunks() {
                buf.push_str(chunk.valid());
                if !chunk.invalid().is_empty() {
                    buf.push('\u{FFFD}');
                }
            }
        }
    }
}

#[inline]
pub fn split_ending(row: &[u8]) -> (&[u8], &[u8]) {
    let len = if row.last() == Some(&b'\n') {
        if row.len() >= 2 && row[row.len() - 2] == b'\r' {
            2
        } else {
            1
        }
    } else {
        0
    };
    row.split_at(row.len() - len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quotes_newlines_and_empty_fields() {
        assert_eq!(
            CSV.parse("a,\"b,\"\"x\"\"\ny\",\r\n5\" pipe,,z"),
            vec![vec!["a", "b,\"x\"\ny", ""], vec!["5\" pipe", "", "z"]]
        );
    }

    #[test]
    fn quotes_are_literal_when_quoting_is_off() {
        let format = Format {
            delimiter: b'\t',
            quote: None,
        };
        assert_eq!(
            format.parse("\"a\tb\nc\td\n"),
            vec![vec!["\"a", "b"], vec!["c", "d"]]
        );
        assert!(format.encode("a\tb").is_err());
        assert!(format.encode("a\nb").is_err());
        assert!(format.encode("a\rb").is_err());
        let mut buf = Vec::new();
        assert!(format.encode_to("a\tb", &mut buf).is_err());
        assert!(format.encode_to("a\nb", &mut buf).is_err());
        assert!(format.encode_to("a\rb", &mut buf).is_err());
    }

    #[test]
    fn encode_round_trips() {
        for value in [
            "plain",
            "a,b",
            "say \"hi\"",
            "\"\"\"\"",
            "two\nlines",
            "cr\r\nlf",
            "",
        ] {
            let encoded = CSV.encode(value).unwrap();
            assert_eq!(CSV.decode(&encoded), value);
            let mut streamed = Vec::new();
            CSV.encode_to(value, &mut streamed).unwrap();
            assert_eq!(streamed, &*encoded);
            let mut buf = String::new();
            assert_eq!(CSV.decode_into(&encoded, &mut buf), value);
        }
    }

    #[test]
    fn sniffs_delimiters() {
        let sniff = |s: &str| Format::sniff_delimiter(s.as_bytes(), Some(b'"'));
        assert_eq!(sniff("a,b\n1,2\n"), b',');
        assert_eq!(sniff("a\tb\n1,5\t2\n"), b'\t');
        assert_eq!(sniff("a;b;c\n1,5;2;3\n1;2;3\n"), b';');
        assert_eq!(sniff("a|b\n\"x,y\"|2\n"), b'|');
        assert_eq!(sniff("single\ncolumn\n"), b',');
        assert_eq!(sniff(""), b',');
    }

    #[test]
    fn sniff_delimiter_handles_over_64kb_truncation() {
        let mut data = String::from("a;b;c\n1;2;3\n");
        data.push_str(&"x".repeat(SNIFF_BYTES));
        data.push_str(";y;z\n");
        assert_eq!(Format::sniff_delimiter(data.as_bytes(), Some(b'"')), b';');

        let mut wide_row0 = String::from("a|b|");
        wide_row0.push_str(&"x".repeat(SNIFF_BYTES + 100));
        wide_row0.push('\n');
        assert_eq!(
            Format::sniff_delimiter(wide_row0.as_bytes(), Some(b'"')),
            b'|'
        );
    }

    #[test]
    fn handles_trailing_chars_and_mid_field_quotes_across_simd_alignments() {
        let base_cases = [
            (
                "a,\"b\"c\"d,e\nnext,row\n",
                vec![vec!["a", "bc\"d", "e"], vec!["next", "row"]],
            ),
            ("\"a\"b,c\n", vec![vec!["ab", "c"]]),
            (
                "\"a\"\"b\"c\"d,\"e\nf\"\nx,y\n",
                vec![vec!["a\"bc\"d", "e\nf"], vec!["x", "y"]],
            ),
            ("\"\"\"\",x\n", vec![vec!["\"", "x"]]),
            (
                "5\" pipe,6\" pipe\n7\" pipe,\"a\nb\"\n",
                vec![vec!["5\" pipe", "6\" pipe"], vec!["7\" pipe", "a\nb"]],
            ),
            ("a,\"unclosed\nline2", vec![vec!["a", "unclosed\nline2"]]),
            ("a\rb,c\r\nd,e\r", vec![vec!["a\rb", "c"], vec!["d", "e\r"]]),
        ];

        // Also test every SIMD 16-byte offset alignment (0..20 prefix padding) for quotes,
        // escaped quotes, delimiters, and newlines straddling 16-byte vector boundaries.
        for pad in 0..20 {
            let prefix = "p".repeat(pad);
            for (input, expected) in &base_cases {
                let padded = format!("{prefix}{input}");
                let mut exp: Vec<Vec<String>> = expected
                    .iter()
                    .map(|row| row.iter().map(|s| (*s).to_string()).collect())
                    .collect();
                if let Some(first_row) = exp.first_mut()
                    && let Some(first_cell) = first_row.first_mut()
                {
                    // Only adjust expected if row 0 didn't start with a quote.
                    if !input.starts_with('"') {
                        *first_cell = format!("{prefix}{first_cell}");
                    } else {
                        // Adding non-quote prefix turns `"a"` into mid-field quote!
                        // Verify row_end and fields against scalar fallback instead.
                        let bytes = padded.as_bytes();
                        let mut pos = 0;
                        while pos < bytes.len() {
                            let fast = CSV.row_end(bytes, pos);
                            let slow = CSV.row_end_fallback(bytes, pos);
                            assert_eq!(fast, slow, "pad={pad} input={input:?}");
                            let body = split_ending(&bytes[pos..fast]).0;
                            let vec_fields = CSV.fields(body);
                            assert_eq!(CSV.field_count(body), vec_fields.len());
                            pos = fast;
                        }
                        continue;
                    }
                }
                assert_eq!(CSV.parse(&padded), exp, "pad={pad} input={input:?}");
                let bytes = padded.as_bytes();
                let mut pos = 0;
                while pos < bytes.len() {
                    let fast = CSV.row_end(bytes, pos);
                    let slow = CSV.row_end_fallback(bytes, pos);
                    assert_eq!(fast, slow, "pad={pad} pos={pos} input={input:?}");
                    let body = split_ending(&bytes[pos..fast]).0;
                    let vec_fields = CSV.fields(body);
                    assert_eq!(CSV.field_count(body), vec_fields.len());
                    pos = fast;
                }
            }
        }
    }

    #[test]
    fn escaped_quotes_straddling_16_byte_boundaries() {
        for pad in 0..32 {
            let p = "a".repeat(pad);
            let s = format!("\"{p}\"\"\"\"b\",\"c\"\"d\ne\",x\n");
            let parsed = CSV.parse(&s);
            assert_eq!(parsed, vec![vec![format!("{p}\"\"b"), "c\"d\ne".into(), "x".into()]]);
            let body = split_ending(s.as_bytes()).0;
            assert_eq!(CSV.field_count(body), 3);
        }
    }

    #[test]
    fn decode_handles_invalid_utf8_and_preview_truncation() {
        let raw_plain = b"ok\xff\xfeend";
        let expected = String::from_utf8_lossy(raw_plain);
        assert_eq!(CSV.decode(raw_plain), expected);
        let mut buf = String::new();
        assert_eq!(CSV.decode_into(raw_plain, &mut buf), &*expected);
        assert_eq!(&*CSV.decode_bytes(raw_plain), raw_plain);

        let raw_quoted = b"\"ok\xffend\"";
        let expected_q = String::from_utf8_lossy(b"ok\xffend");
        assert_eq!(CSV.decode(raw_quoted), expected_q);
        assert_eq!(CSV.decode_into(raw_quoted, &mut buf), &*expected_q);
        assert_eq!(&*CSV.decode_bytes(raw_quoted), b"ok\xffend");

        let raw_escaped = b"\"a\xff\"\"b\xfe\"";
        let expected_e = String::from_utf8_lossy(b"a\xff\"b\xfe");
        assert_eq!(CSV.decode(raw_escaped), expected_e);
        assert_eq!(CSV.decode_into(raw_escaped, &mut buf), &*expected_e);
        assert_eq!(&*CSV.decode_bytes(raw_escaped), b"a\xff\"b\xfe");

        let wide = "\"日本語テスト\"".as_bytes();
        for cut in 1..wide.len() {
            let truncated = &wide[..cut];
            let decoded = CSV.decode(truncated);
            assert_eq!(CSV.decode_into(truncated, &mut buf), &*decoded);
        }
    }

    #[test]
    fn decode_borrows_without_allocating_when_possible() {
        assert!(matches!(CSV.decode(b"plain"), Cow::Borrowed("plain")));
        assert!(matches!(
            CSV.decode(b"\"simple, quoted\""),
            Cow::Borrowed("simple, quoted")
        ));
        assert!(matches!(CSV.decode(b"\"\""), Cow::Borrowed("")));
        assert!(matches!(
            CSV.decode(b"\"unclosed"),
            Cow::Borrowed("unclosed")
        ));
        assert!(matches!(CSV.decode(b"\"say \"\"hi\"\"\""), Cow::Owned(_)));
    }

    #[test]
    fn degenerate_quote_equals_delimiter_still_works() {
        let fmt = Format {
            delimiter: b'"',
            quote: Some(b'"'),
        };
        let data = b"\"a\"\"b\"\n";
        assert_eq!(fmt.row_end(data, 0), fmt.row_end_fallback(data, 0));
    }

    #[test]
    fn split_ending_preserves_bare_cr() {
        assert_eq!(split_ending(b"a\r\n"), (b"a".as_slice(), b"\r\n".as_slice()));
        assert_eq!(split_ending(b"a\n"), (b"a".as_slice(), b"\n".as_slice()));
        assert_eq!(split_ending(b"a\r"), (b"a\r".as_slice(), b"".as_slice()));
        assert_eq!(split_ending(b""), (b"".as_slice(), b"".as_slice()));
    }
}
