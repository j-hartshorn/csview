use std::ops::Range;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use regex::bytes::{Regex, RegexBuilder};

use crate::app::Pos;
use crate::table::Table;

const ROWS_PER_THREAD: usize = 16 * 1024;
const CHUNK_ROWS: usize = 8 * ROWS_PER_THREAD;
const SLICE: Duration = Duration::from_millis(30);

/// Case-insensitive unless the pattern contains a capital.
pub fn compile(pattern: &str) -> Result<Regex> {
    let ignore_case = !pattern.chars().any(char::is_uppercase);
    Ok(RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .build()?)
}

pub enum Progress {
    Found { at: Pos, wrapped: bool },
    NotFound,
    Pending,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Scope {
    /// Every cell, wrapping round once.
    Table,
    /// Only the starting row.
    Row,
    /// Only the starting column.
    Col,
}

/// A search from the cursor that runs in short slices to keep the UI live.
pub struct Search {
    regex: Regex,
    scope: Scope,
    forward: bool,
    start: Pos,
    /// The next row to scan going forward, or one past it going backward.
    next: usize,
    /// Set once only the rows up to and including the starting row are left to scan.
    last_pass: bool,
}

impl Search {
    pub fn new(regex: Regex, forward: bool, start: Pos) -> Self {
        let next = if forward { start.row } else { start.row + 1 };
        Self {
            regex,
            scope: Scope::Table,
            forward,
            start,
            next,
            last_pass: false,
        }
    }

    pub fn within(self, scope: Scope) -> Self {
        Self {
            scope,
            last_pass: scope == Scope::Row,
            ..self
        }
    }

    /// Scans for up to `SLICE`. The table's layout must not change between calls.
    pub fn advance(&mut self, table: &Table) -> Progress {
        let deadline = Instant::now() + SLICE;
        while Instant::now() < deadline {
            // Read before `rows`, so that once indexed the row count is final.
            let indexed = table.source().is_indexed();
            let rows = table.rows();
            let chunk = match (self.forward, self.last_pass) {
                (true, false) => self.next..rows.min(self.next + CHUNK_ROWS),
                (true, true) => self.next..(self.start.row + 1).min(self.next + CHUNK_ROWS),
                (false, false) => self.next.saturating_sub(CHUNK_ROWS)..self.next.min(rows),
                (false, true) => {
                    self.next.saturating_sub(CHUNK_ROWS).max(self.start.row)..self.next
                }
            };
            if chunk.is_empty() {
                if self.last_pass || (self.scope == Scope::Col && !self.forward) {
                    return Progress::NotFound;
                }
                if !indexed {
                    return Progress::Pending;
                }
                if self.scope == Scope::Col {
                    return Progress::NotFound;
                }
                self.last_pass = true;
                self.next = if self.forward { 0 } else { rows };
                continue;
            }
            self.next = if self.forward { chunk.end } else { chunk.start };
            let found = self.scan(table, chunk);
            if let Some(at) = found {
                return Progress::Found {
                    at,
                    wrapped: self.last_pass && self.scope == Scope::Table,
                };
            }
        }
        Progress::Pending
    }

    /// Splits the rows across threads and returns the match nearest the starting point.
    fn scan(&self, table: &Table, rows: Range<usize>) -> Option<Pos> {
        thread::scope(|scope| {
            let parts: Vec<_> = rows
                .clone()
                .step_by(ROWS_PER_THREAD)
                .map(|from| {
                    let part = from..rows.end.min(from + ROWS_PER_THREAD);
                    scope.spawn(move || self.scan_part(table, part))
                })
                .collect();
            let mut found = parts.into_iter().filter_map(|part| part.join().unwrap());
            if self.forward {
                found.next()
            } else {
                found.last()
            }
        })
    }

    fn scan_part(&self, table: &Table, rows: Range<usize>) -> Option<Pos> {
        // Threads sharing one Regex contend for its scratch space.
        let regex = self.regex.clone();
        let cols = table.cols();
        let mut matches = table
            .rows_in(rows.clone())
            .zip(rows)
            .filter_map(|(row, index)| {
                let is_match =
                    |&col: &usize| self.is_candidate(index, col) && row.is_match(cols[col], &regex);
                let mut range = 0..cols.len();
                let col = if self.forward {
                    range.find(is_match)
                } else {
                    range.rfind(is_match)
                };
                col.map(|col| Pos { row: index, col })
            });
        if self.forward {
            matches.next()
        } else {
            matches.last()
        }
    }

    fn is_candidate(&self, row: usize, col: usize) -> bool {
        let is_past_start = if self.forward {
            col > self.start.col
        } else {
            col < self.start.col
        };
        match self.scope {
            Scope::Table => self.last_pass || row != self.start.row || is_past_start,
            Scope::Row => is_past_start,
            Scope::Col => col == self.start.col && row != self.start.row,
        }
    }
}
