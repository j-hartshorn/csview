use std::borrow::Cow;

use anyhow::{Result, bail};
use memchr::{memchr, memchr2};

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

impl Format {
    /// Picks the delimiter that splits the leading rows most consistently.
    pub fn sniff_delimiter(data: &[u8], quote: Option<u8>) -> u8 {
        let head = &data[..data.len().min(SNIFF_BYTES)];
        let mut best = (b',', (0, 0));
        for delimiter in *b",\t;|" {
            let format = Format { delimiter, quote };
            let mut counts = Vec::new();
            let mut pos = 0;
            while pos < head.len() && counts.len() < SNIFF_ROWS {
                let end = format.row_end(head, pos);
                if end == head.len() && head.len() < data.len() && !counts.is_empty() {
                    break;
                }
                counts.push(format.fields(split_ending(&head[pos..end]).0).len());
                pos = end;
            }
            let width = counts.first().copied().unwrap_or(1);
            if width < 2 {
                continue;
            }
            let matching = counts.iter().filter(|&&n| n == width).count();
            if (matching, width) > best.1 {
                best = (delimiter, (matching, width));
            }
        }
        best.0
    }

    /// Offset just past the row starting at `start`, including its line ending.
    pub fn row_end(&self, data: &[u8], start: usize) -> usize {
        let line_end = memchr(b'\n', &data[start..]).map_or(data.len(), |i| start + i + 1);
        let has_quote = |q| memchr(q, &data[start..line_end]).is_some();
        if !self.quote.is_some_and(has_quote) {
            return line_end;
        }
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
        let mut fields = Vec::new();
        let mut pos = 0;
        loop {
            let end = self.field_end(row, pos);
            fields.push(&row[pos..end]);
            if end == row.len() {
                return fields;
            }
            pos = end + 1;
        }
    }

    fn field_end(&self, data: &[u8], start: usize) -> usize {
        let mut pos = start;
        if self.quote.is_some() && data.get(pos).copied() == self.quote {
            let quote = data[pos];
            pos += 1;
            loop {
                match memchr(quote, &data[pos..]) {
                    None => return data.len(),
                    Some(i) => pos += i + 1,
                }
                if data.get(pos) != Some(&quote) {
                    break;
                }
                pos += 1;
            }
        }
        memchr2(self.delimiter, b'\n', &data[pos..]).map_or(data.len(), |i| pos + i)
    }

    pub fn decode<'a>(&self, raw: &'a [u8]) -> Cow<'a, str> {
        let Some(quote) = self.quote.filter(|q| raw.first() == Some(q)) else {
            return String::from_utf8_lossy(raw);
        };
        let mut out = Vec::with_capacity(raw.len());
        let mut rest = &raw[1..];
        while let Some(i) = memchr(quote, rest) {
            out.extend_from_slice(&rest[..i]);
            rest = &rest[i + 1..];
            if rest.first() != Some(&quote) {
                break;
            }
            out.push(quote);
            rest = &rest[1..];
        }
        out.extend_from_slice(rest);
        Cow::Owned(String::from_utf8_lossy(&out).into_owned())
    }

    pub fn encode<'a>(&self, value: &'a str) -> Result<Cow<'a, [u8]>> {
        let special =
            |b: u8| b == self.delimiter || b == b'\n' || b == b'\r' || Some(b) == self.quote;
        if !value.bytes().any(special) {
            return Ok(Cow::Borrowed(value.as_bytes()));
        }
        let Some(quote) = self.quote else {
            bail!("{value:?} contains a delimiter or newline, but quoting is off");
        };
        let mut out = vec![quote];
        for b in value.bytes() {
            if b == quote {
                out.push(quote);
            }
            out.push(b);
        }
        out.push(quote);
        Ok(Cow::Owned(out))
    }

    pub fn parse(&self, text: &str) -> Vec<Vec<String>> {
        let data = text.as_bytes();
        let mut rows = Vec::new();
        let mut pos = 0;
        while pos < data.len() {
            let end = self.row_end(data, pos);
            let fields = self.fields(split_ending(&data[pos..end]).0);
            rows.push(fields.iter().map(|f| self.decode(f).into_owned()).collect());
            pos = end;
        }
        rows
    }
}

pub fn split_ending(row: &[u8]) -> (&[u8], &[u8]) {
    let len = if row.ends_with(b"\r\n") {
        2
    } else if row.ends_with(b"\n") {
        1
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
    }

    #[test]
    fn encode_round_trips() {
        for value in ["plain", "a,b", "say \"hi\"", "two\nlines", ""] {
            let encoded = CSV.encode(value).unwrap();
            assert_eq!(CSV.decode(&encoded), value);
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
    }
}
