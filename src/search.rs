use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use memchr::{memchr, memchr2, memmem, memrchr, memrchr2};
use regex::bytes::{Regex, RegexBuilder};

use crate::app::Pos;
use crate::format::{Format, split_ending};
use crate::source::Source;
use crate::table::{Id, RowEdits, RunKind, RunSlice, Table};

const SLICE: Duration = Duration::from_millis(30);
const MAX_SEARCH_THREADS: usize = 10;
const LOCAL_PROBE_ROWS: usize = 4096;
const PARALLEL_MIN_BYTES: usize = 256 * 1024;
const CHECK_STEP_BYTES: usize = 512 * 1024;
const REGEX_BACKWARD_BLOCK_BYTES: usize = 256 * 1024;
const PREFILTER_WAVE_ROWS: usize = 2_000_000;
const FALLBACK_WAVE_ROWS: usize = 64 * 1024;

/// A compiled search pattern supporting SIMD literal, ASCII case-insensitive,
/// anchored literal, and general regex matching.
#[derive(Clone)]
pub struct Pattern {
    inner: Arc<CompiledPattern>,
}

enum CompiledPattern {
    LiteralCs {
        needle: Vec<u8>,
        finder: memmem::Finder<'static>,
        finder_rev: memmem::FinderRev<'static>,
        anchor_start: bool,
        anchor_end: bool,
    },
    AsciiCi {
        ci: AsciiCiFinder,
        anchor_start: bool,
        anchor_end: bool,
        anchored_regex: Option<Regex>,
    },
    Regex {
        regex: Regex,
        can_raw_always: bool,
        can_raw_no_quotes: bool,
    },
}

/// Fast ASCII case-insensitive substring matcher with exact Unicode `k`/`s` (`K`/`ſ`) parity.
struct AsciiCiFinder {
    needle: Vec<u8>, // already ASCII lowercase
    idx1: usize,
    idx2: Option<usize>,
    has_k_or_s: bool,
    extra_prefix_bytes: usize,
    extra_suffix_bytes: usize,
    fallback_regex: Option<Regex>,
}

impl AsciiCiFinder {
    fn build(lower: Vec<u8>, fallback_regex: Option<Regex>) -> Option<Self> {
        if lower.is_empty() {
            return None;
        }
        let has_k_or_s = lower.iter().any(|&b| b == b'k' || b == b's');
        let (idx1, idx2) = pick_ci_anchors(&lower)?;

        let extra_for = |slice: &[u8]| -> usize {
            slice
                .iter()
                .map(|&b| match b {
                    b'k' => 2, // U+212A Kelvin sign is 3 bytes (+2)
                    b's' => 1, // U+017F long s is 2 bytes (+1)
                    _ => 0,
                })
                .sum()
        };
        let extra_prefix_bytes = extra_for(&lower[..idx1]);
        let extra_suffix_bytes = extra_for(&lower[idx1 + 1..]);

        Some(Self {
            needle: lower,
            idx1,
            idx2,
            has_k_or_s,
            extra_prefix_bytes,
            extra_suffix_bytes,
            fallback_regex,
        })
    }

    #[inline]
    fn max_match_len(&self) -> usize {
        self.needle.len() + self.extra_prefix_bytes + self.extra_suffix_bytes
    }

    #[inline]
    fn is_match(&self, haystack: &[u8]) -> bool {
        self.find(haystack).is_some()
    }

    #[inline]
    fn match_offset_at(&self, haystack: &[u8], anchor_pos: usize) -> Option<usize> {
        let start = anchor_pos - self.idx1;
        let end = start + self.needle.len();
        if end <= haystack.len() && haystack[start..end].eq_ignore_ascii_case(&self.needle) {
            return Some(start);
        }
        if !self.has_k_or_s {
            return None;
        }
        let win_start = anchor_pos.saturating_sub(self.idx1 + self.extra_prefix_bytes);
        let win_end = (anchor_pos + (self.needle.len() - self.idx1) + self.extra_suffix_bytes)
            .min(haystack.len());
        let window = &haystack[win_start..win_end];
        if window.iter().any(|&b| b >= 0x80) {
            return self
                .fallback_regex
                .as_ref()
                .and_then(|re| re.find(window))
                .map(|m| win_start + m.start());
        }
        None
    }

    /// Returns a byte offset within `haystack` belonging to the earliest match.
    fn find(&self, haystack: &[u8]) -> Option<usize> {
        let nlen = self.needle.len();
        if haystack.len() < nlen {
            return None;
        }
        let min_pos = self.idx1;
        let max_pos_excl = haystack.len() - (nlen - 1 - self.idx1);
        if min_pos >= max_pos_excl {
            return None;
        }

        #[cfg(target_arch = "aarch64")]
        if let Some(idx2) = self.idx2 {
            return self.find_neon_pair(haystack, min_pos, max_pos_excl, idx2 - self.idx1);
        }

        let b1 = self.needle[self.idx1];
        let delta = self.idx2.map(|i2| i2 - self.idx1);
        let b2 = self.idx2.map(|i2| self.needle[i2]);
        let mut pos = min_pos;

        if b1.is_ascii_lowercase() {
            let u1 = b1 - 0x20;
            while pos < max_pos_excl {
                let rel = memchr2(b1, u1, &haystack[pos..max_pos_excl])?;
                let hit = pos + rel;
                let pair_ok = match (delta, b2) {
                    (Some(d), Some(target2)) => eq_ascii_ci_byte(haystack[hit + d], target2),
                    _ => true,
                };
                if pair_ok
                    && let Some(off) = self.match_offset_at(haystack, hit)
                {
                    return Some(off);
                }
                pos = hit + 1;
            }
        } else {
            while pos < max_pos_excl {
                let rel = memchr(b1, &haystack[pos..max_pos_excl])?;
                let hit = pos + rel;
                let pair_ok = match (delta, b2) {
                    (Some(d), Some(target2)) => eq_ascii_ci_byte(haystack[hit + d], target2),
                    _ => true,
                };
                if pair_ok
                    && let Some(off) = self.match_offset_at(haystack, hit)
                {
                    return Some(off);
                }
                pos = hit + 1;
            }
        }
        None
    }

    /// Returns a byte offset within `haystack` belonging to the latest match.
    fn rfind(&self, haystack: &[u8]) -> Option<usize> {
        let nlen = self.needle.len();
        if haystack.len() < nlen {
            return None;
        }
        let min_pos = self.idx1;
        let max_pos_excl = haystack.len() - (nlen - 1 - self.idx1);
        if min_pos >= max_pos_excl {
            return None;
        }

        #[cfg(target_arch = "aarch64")]
        if let Some(idx2) = self.idx2 {
            return self.rfind_neon_pair(haystack, min_pos, max_pos_excl, idx2 - self.idx1);
        }

        let b1 = self.needle[self.idx1];
        let delta = self.idx2.map(|i2| i2 - self.idx1);
        let b2 = self.idx2.map(|i2| self.needle[i2]);
        let mut end = max_pos_excl;

        if b1.is_ascii_lowercase() {
            let u1 = b1 - 0x20;
            while end > min_pos {
                let rel = memrchr2(b1, u1, &haystack[min_pos..end])?;
                let hit = min_pos + rel;
                let pair_ok = match (delta, b2) {
                    (Some(d), Some(target2)) => eq_ascii_ci_byte(haystack[hit + d], target2),
                    _ => true,
                };
                if pair_ok
                    && let Some(off) = self.match_offset_at(haystack, hit)
                {
                    return Some(off);
                }
                end = hit;
            }
        } else {
            while end > min_pos {
                let rel = memrchr(b1, &haystack[min_pos..end])?;
                let hit = min_pos + rel;
                let pair_ok = match (delta, b2) {
                    (Some(d), Some(target2)) => eq_ascii_ci_byte(haystack[hit + d], target2),
                    _ => true,
                };
                if pair_ok
                    && let Some(off) = self.match_offset_at(haystack, hit)
                {
                    return Some(off);
                }
                end = hit;
            }
        }
        None
    }

    #[cfg(target_arch = "aarch64")]
    fn find_neon_pair(
        &self,
        haystack: &[u8],
        min_pos: usize,
        max_pos_excl: usize,
        delta: usize,
    ) -> Option<usize> {
        use crate::format::neon_mask;
        use std::arch::aarch64::*;

        let b1 = self.needle[self.idx1];
        let b2 = self.needle[self.idx1 + delta];
        let m1 = if b1.is_ascii_lowercase() { 0x20 } else { 0 };
        let m2 = if b2.is_ascii_lowercase() { 0x20 } else { 0 };
        let ptr = haystack.as_ptr();
        let mut pos = min_pos;

        // SAFETY: `max_pos_excl + delta <= haystack.len()` is guaranteed by construction:
        // `max_pos_excl = len - (nlen - 1 - idx1)` and `delta = idx2 - idx1 <= nlen - 1 - idx1`.
        unsafe {
            let v_m1 = vdupq_n_u8(m1);
            let v_t1 = vdupq_n_u8(b1);
            let v_m2 = vdupq_n_u8(m2);
            let v_t2 = vdupq_n_u8(b2);

            while pos + 64 <= max_pos_excl {
                let c0 = vandq_u8(
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos)), v_m1), v_t1),
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + delta)), v_m2), v_t2),
                );
                let c1 = vandq_u8(
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + 16)), v_m1), v_t1),
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + 16 + delta)), v_m2), v_t2),
                );
                let c2 = vandq_u8(
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + 32)), v_m1), v_t1),
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + 32 + delta)), v_m2), v_t2),
                );
                let c3 = vandq_u8(
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + 48)), v_m1), v_t1),
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + 48 + delta)), v_m2), v_t2),
                );
                let any = vorrq_u8(vorrq_u8(c0, c1), vorrq_u8(c2, c3));
                if vmaxvq_u8(any) != 0 {
                    for (lane, vec) in [(0usize, c0), (16, c1), (32, c2), (48, c3)] {
                        let mut mask = neon_mask(vec);
                        while mask != 0 {
                            let rel = (mask.trailing_zeros() >> 2) as usize;
                            let hit = pos + lane + rel;
                            if let Some(off) = self.match_offset_at(haystack, hit) {
                                return Some(off);
                            }
                            mask &= mask - 1;
                        }
                    }
                }
                pos += 64;
            }

            while pos + 16 <= max_pos_excl {
                let c = vandq_u8(
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos)), v_m1), v_t1),
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + delta)), v_m2), v_t2),
                );
                if vmaxvq_u8(c) != 0 {
                    let mut mask = neon_mask(c);
                    while mask != 0 {
                        let rel = (mask.trailing_zeros() >> 2) as usize;
                        let hit = pos + rel;
                        if let Some(off) = self.match_offset_at(haystack, hit) {
                            return Some(off);
                        }
                        mask &= mask - 1;
                    }
                }
                pos += 16;
            }
        }

        while pos < max_pos_excl {
            if (haystack[pos] | m1) == b1
                && (haystack[pos + delta] | m2) == b2
                && let Some(off) = self.match_offset_at(haystack, pos)
            {
                return Some(off);
            }
            pos += 1;
        }
        None
    }

    #[cfg(target_arch = "aarch64")]
    fn rfind_neon_pair(
        &self,
        haystack: &[u8],
        min_pos: usize,
        max_pos_excl: usize,
        delta: usize,
    ) -> Option<usize> {
        use crate::format::neon_mask;
        use std::arch::aarch64::*;

        let b1 = self.needle[self.idx1];
        let b2 = self.needle[self.idx1 + delta];
        let m1 = if b1.is_ascii_lowercase() { 0x20 } else { 0 };
        let m2 = if b2.is_ascii_lowercase() { 0x20 } else { 0 };
        let ptr = haystack.as_ptr();
        let mut end = max_pos_excl;

        unsafe {
            let v_m1 = vdupq_n_u8(m1);
            let v_t1 = vdupq_n_u8(b1);
            let v_m2 = vdupq_n_u8(m2);
            let v_t2 = vdupq_n_u8(b2);

            while end >= min_pos + 64 {
                let pos = end - 64;
                let c0 = vandq_u8(
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos)), v_m1), v_t1),
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + delta)), v_m2), v_t2),
                );
                let c1 = vandq_u8(
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + 16)), v_m1), v_t1),
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + 16 + delta)), v_m2), v_t2),
                );
                let c2 = vandq_u8(
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + 32)), v_m1), v_t1),
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + 32 + delta)), v_m2), v_t2),
                );
                let c3 = vandq_u8(
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + 48)), v_m1), v_t1),
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + 48 + delta)), v_m2), v_t2),
                );
                let any = vorrq_u8(vorrq_u8(c0, c1), vorrq_u8(c2, c3));
                if vmaxvq_u8(any) != 0 {
                    for (lane, vec) in [(48usize, c3), (32, c2), (16, c1), (0, c0)] {
                        let mut mask = neon_mask(vec);
                        while mask != 0 {
                            let bit = 63 - mask.leading_zeros();
                            let rel = (bit >> 2) as usize;
                            let hit = pos + lane + rel;
                            if let Some(off) = self.match_offset_at(haystack, hit) {
                                return Some(off);
                            }
                            mask &= !(1u64 << bit);
                        }
                    }
                }
                end = pos;
            }

            while end >= min_pos + 16 {
                let pos = end - 16;
                let c = vandq_u8(
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos)), v_m1), v_t1),
                    vceqq_u8(vorrq_u8(vld1q_u8(ptr.add(pos + delta)), v_m2), v_t2),
                );
                if vmaxvq_u8(c) != 0 {
                    let mut mask = neon_mask(c);
                    while mask != 0 {
                        let bit = 63 - mask.leading_zeros();
                        let rel = (bit >> 2) as usize;
                        let hit = pos + rel;
                        if let Some(off) = self.match_offset_at(haystack, hit) {
                            return Some(off);
                        }
                        mask &= !(1u64 << bit);
                    }
                }
                end = pos;
            }
        }

        while end > min_pos {
            end -= 1;
            if (haystack[end] | m1) == b1
                && (haystack[end + delta] | m2) == b2
                && let Some(off) = self.match_offset_at(haystack, end)
            {
                return Some(off);
            }
        }
        None
    }
}

#[inline]
fn eq_ascii_ci_byte(hay: u8, lower_target: u8) -> bool {
    if lower_target.is_ascii_lowercase() {
        (hay | 0x20) == lower_target
    } else {
        hay == lower_target
    }
}

fn byte_rarity(b: u8) -> u16 {
    match b {
        b'q' | b'z' | b'x' | b'j' => 250,
        b'v' | b'w' | b'y' | b'b' | b'f' | b'g' | b'p' | b'm' => 200,
        b'h' | b'c' | b'd' | b'u' => 150,
        b'_' | b'3'..=b'9' => 120,
        b'l' | b'r' | b'n' | b'i' | b'o' => 80,
        b't' | b'a' | b'e' => 40,
        b'0' | b'1' | b'2' | b'-' | b':' | b'.' | b',' | b' ' | b'"' => 20,
        _ => 240,
    }
}

/// Picks 1 or 2 anchor indices in `lower` that contain no `k`/`s` (nor between them),
/// so their distance is invariant under Unicode case folding (`K`, `ſ`).
fn pick_ci_anchors(lower: &[u8]) -> Option<(usize, Option<usize>)> {
    let mut best_pair: Option<(u16, usize, usize)> = None;
    let mut best_single: Option<(u16, usize)> = None;

    let mut seg_start = 0usize;
    while seg_start < lower.len() {
        if lower[seg_start] == b'k' || lower[seg_start] == b's' {
            seg_start += 1;
            continue;
        }
        let mut seg_end = seg_start + 1;
        while seg_end < lower.len() && lower[seg_end] != b'k' && lower[seg_end] != b's' {
            seg_end += 1;
        }
        // Track best single anchor across all k/s-free segments.
        for (i, &b) in lower[seg_start..seg_end].iter().enumerate() {
            let idx = seg_start + i;
            let score = byte_rarity(b);
            if best_single.is_none_or(|(s, _)| score > s) {
                best_single = Some((score, idx));
            }
        }
        // Track best pair within this k/s-free segment.
        if seg_end - seg_start >= 2 {
            let r0 = byte_rarity(lower[seg_start]);
            let r1 = byte_rarity(lower[seg_start + 1]);
            let (mut top1, mut top2) = if r0 >= r1 {
                ((r0, seg_start), (r1, seg_start + 1))
            } else {
                ((r1, seg_start + 1), (r0, seg_start))
            };
            for (offset, &b) in lower[seg_start + 2..seg_end].iter().enumerate() {
                let idx = seg_start + 2 + offset;
                let r = byte_rarity(b);
                if r > top1.0 {
                    top2 = top1;
                    top1 = (r, idx);
                } else if r > top2.0 {
                    top2 = (r, idx);
                }
            }
            let (i1, i2) = if top1.1 < top2.1 {
                (top1.1, top2.1)
            } else {
                (top2.1, top1.1)
            };
            let pair_score = top1.0 + top2.0;
            if best_pair.is_none_or(|(s, _, _)| pair_score > s) {
                best_pair = Some((pair_score, i1, i2));
            }
        }
        seg_start = seg_end;
    }

    if let Some((_, i1, i2)) = best_pair {
        Some((i1, Some(i2)))
    } else {
        best_single.map(|(_, i1)| (i1, None))
    }
}

fn is_plain_literal(s: &str) -> bool {
    !s.bytes().any(|b| {
        matches!(
            b,
            b'.' | b'+'
                | b'*'
                | b'?'
                | b'('
                | b')'
                | b'|'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'^'
                | b'$'
                | b'\\'
        )
    })
}

fn regex_has_anchors(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'^' || b == b'$' {
            return true;
        }
        if b == b'\\'
            && let Some(&next) = bytes.get(i + 1)
            && matches!(next, b'A' | b'z' | b'b' | b'B')
        {
            return true;
        }
    }
    false
}

/// Conservative check: returns `false` if the regex definitely cannot match ASCII quote `q`
/// (so any match in a decoded quoted field must appear verbatim in raw bytes).
fn regex_may_match_quote(pattern: &str, quote: u8) -> bool {
    let bytes = pattern.as_bytes();
    let mut in_class = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_class > 0 {
            if b == b'\\' {
                // Any escape inside `[...]` (e.g. `[\t-~]`, `[\x22]`, `[\W]`, `[\"]`) may cover `quote`.
                return true;
            }
            if b == b']' {
                in_class -= 1;
            } else if b == b'[' {
                in_class += 1;
            } else if b == b':' || b == b'^' || b <= quote {
                // POSIX classes (`[:punct:]`, etc.), negated classes, or ASCII ranges starting
                // at/below `quote` (e.g. `[ -~]`, `[!-#]`) may match `quote`.
                return true;
            }
            i += 1;
            continue;
        }
        if b == quote || b == b'.' {
            return true;
        }
        if b == b'[' {
            in_class = 1;
            i += 1;
            continue;
        }
        if b == b'\\' {
            if let Some(&next) = bytes.get(i + 1)
                && (next == quote
                    || matches!(
                        next,
                        b'W' | b'S' | b'D' | b'p' | b'P' | b'x' | b'u' | b'U' | b'0'..=b'7'
                    ))
            {
                return true;
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    false
}

fn ignores_case(pattern: &str) -> bool {
    !pattern.chars().any(char::is_uppercase)
}

/// Matches the same text as `compile`, for replacing rather than finding.
pub fn compile_for_replace(pattern: &str) -> Result<regex::Regex> {
    Ok(regex::RegexBuilder::new(pattern)
        .case_insensitive(ignores_case(pattern))
        .build()?)
}

/// Case-insensitive unless the pattern contains a capital.
pub fn compile(pattern: &str) -> Result<Pattern> {
    let ignore_case = ignores_case(pattern);

    let (anchor_start, rest) = match pattern.strip_prefix('^') {
        Some(r) => (true, r),
        None => (false, pattern),
    };
    let (anchor_end, core) = match rest.strip_suffix('$') {
        Some(r) => (true, r),
        None => (false, rest),
    };

    if !core.is_empty() && is_plain_literal(core) {
        if !ignore_case {
            let needle = core.as_bytes().to_vec();
            let finder = memmem::Finder::new(&needle).into_owned();
            let finder_rev = memmem::FinderRev::new(&needle).into_owned();
            return Ok(Pattern {
                inner: Arc::new(CompiledPattern::LiteralCs {
                    needle,
                    finder,
                    finder_rev,
                    anchor_start,
                    anchor_end,
                }),
            });
        }
        if core.is_ascii() {
            let lower = core.as_bytes().to_ascii_lowercase();
            let has_k_or_s = lower.iter().any(|&b| b == b'k' || b == b's');
            let fallback_regex = if has_k_or_s {
                Some(
                    RegexBuilder::new(&regex::escape(core))
                        .case_insensitive(true)
                        .build()?,
                )
            } else {
                None
            };
            let anchored_regex = if has_k_or_s && (anchor_start || anchor_end) {
                Some(
                    RegexBuilder::new(pattern)
                        .case_insensitive(true)
                        .build()?,
                )
            } else {
                None
            };
            if let Some(ci) = AsciiCiFinder::build(lower, fallback_regex) {
                return Ok(Pattern {
                    inner: Arc::new(CompiledPattern::AsciiCi {
                        ci,
                        anchor_start,
                        anchor_end,
                        anchored_regex,
                    }),
                });
            }
        }
    }

    let regex = RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .build()?;
    let matches_empty = regex.is_match(b"");
    let unanchored = !regex_has_anchors(pattern);
    let can_raw_no_quotes = !matches_empty && unanchored;
    let can_raw_always = can_raw_no_quotes && !regex_may_match_quote(pattern, b'"');
    Ok(Pattern {
        inner: Arc::new(CompiledPattern::Regex {
            regex,
            can_raw_always,
            can_raw_no_quotes,
        }),
    })
}

/// Per-thread matcher & raw-slice prefilter built for a specific `Format`.
enum RawPrefilter<'a> {
    None,
    BorrowedLiteral {
        finder: &'a memmem::Finder<'static>,
        finder_rev: &'a memmem::FinderRev<'static>,
        len: usize,
    },
    OwnedLiteral {
        finder: memmem::Finder<'static>,
        finder_rev: memmem::FinderRev<'static>,
        len: usize,
    },
    BorrowedAsciiCi(&'a AsciiCiFinder),
    OwnedAsciiCi(AsciiCiFinder),
    Regex {
        regex: Regex,
        /// If true, only sound on slices containing no `quote` bytes.
        requires_quote_free: bool,
        quote: Option<u8>,
    },
}

impl RawPrefilter<'_> {
    #[inline]
    fn is_available(&self) -> bool {
        !matches!(self, RawPrefilter::None)
    }

    #[inline]
    fn max_match_len(&self) -> Option<usize> {
        match self {
            RawPrefilter::None => None,
            RawPrefilter::BorrowedLiteral { len, .. } | RawPrefilter::OwnedLiteral { len, .. } => {
                Some(*len)
            }
            RawPrefilter::BorrowedAsciiCi(ci) => Some(ci.max_match_len()),
            RawPrefilter::OwnedAsciiCi(ci) => Some(ci.max_match_len()),
            RawPrefilter::Regex { .. } => None,
        }
    }

    #[inline]
    fn find(&self, haystack: &[u8]) -> Option<usize> {
        match self {
            RawPrefilter::None => None,
            RawPrefilter::BorrowedLiteral { finder, .. } => finder.find(haystack),
            RawPrefilter::OwnedLiteral { finder, .. } => finder.find(haystack),
            RawPrefilter::BorrowedAsciiCi(ci) => ci.find(haystack),
            RawPrefilter::OwnedAsciiCi(ci) => ci.find(haystack),
            RawPrefilter::Regex { regex, .. } => regex.find(haystack).map(|m| m.start()),
        }
    }

    #[inline]
    fn rfind(&self, haystack: &[u8]) -> Option<usize> {
        match self {
            RawPrefilter::None => None,
            RawPrefilter::BorrowedLiteral { finder_rev, .. } => finder_rev.rfind(haystack),
            RawPrefilter::OwnedLiteral { finder_rev, .. } => finder_rev.rfind(haystack),
            RawPrefilter::BorrowedAsciiCi(ci) => ci.rfind(haystack),
            RawPrefilter::OwnedAsciiCi(ci) => ci.rfind(haystack),
            RawPrefilter::Regex { .. } => None,
        }
    }

    #[inline]
    fn is_regex(&self) -> bool {
        matches!(self, RawPrefilter::Regex { .. })
    }

    #[inline]
    fn can_prefilter_slice(&self, slice: &[u8]) -> bool {
        match self {
            RawPrefilter::None => false,
            RawPrefilter::Regex {
                requires_quote_free: true,
                quote: Some(q),
                ..
            } => memchr(*q, slice).is_none(),
            _ => true,
        }
    }
}

struct ThreadMatcher<'a> {
    pattern: &'a CompiledPattern,
    /// Per-thread clone of `Regex` so threads never contend for regex scratch space.
    regex_local: Option<Regex>,
    prefilter: RawPrefilter<'a>,
}

impl<'a> ThreadMatcher<'a> {
    fn new(pattern: &'a CompiledPattern, format: Format) -> Self {
        let quote = format.quote;
        match pattern {
            CompiledPattern::LiteralCs {
                needle,
                finder,
                finder_rev,
                ..
            } => {
                let prefilter = match quote {
                    Some(q) if needle.contains(&q) => {
                        let piece = longest_quote_free_piece(needle, q);
                        if !piece.is_empty() {
                            RawPrefilter::OwnedLiteral {
                                finder: memmem::Finder::new(piece).into_owned(),
                                finder_rev: memmem::FinderRev::new(piece).into_owned(),
                                len: piece.len(),
                            }
                        } else {
                            // Needle consists solely of quote characters; any match has at least one `q`.
                            let single = [q];
                            RawPrefilter::OwnedLiteral {
                                finder: memmem::Finder::new(&single).into_owned(),
                                finder_rev: memmem::FinderRev::new(&single).into_owned(),
                                len: 1,
                            }
                        }
                    }
                    _ => RawPrefilter::BorrowedLiteral {
                        finder,
                        finder_rev,
                        len: needle.len(),
                    },
                };
                Self {
                    pattern,
                    regex_local: None,
                    prefilter,
                }
            }
            CompiledPattern::AsciiCi {
                ci, anchored_regex, ..
            } => {
                let prefilter = match quote {
                    Some(q) if ci.needle.contains(&q.to_ascii_lowercase()) => {
                        let q_lower = q.to_ascii_lowercase();
                        let piece = longest_quote_free_piece(&ci.needle, q_lower);
                        if let Some(sub_ci) = AsciiCiFinder::build(piece.to_vec(), None)
                            && !sub_ci.has_k_or_s
                        {
                            RawPrefilter::OwnedAsciiCi(sub_ci)
                        } else if !piece.is_empty() {
                            let piece_str = std::str::from_utf8(piece).unwrap_or("");
                            let sub_re = RegexBuilder::new(&regex::escape(piece_str))
                                .case_insensitive(true)
                                .build()
                                .ok();
                            match AsciiCiFinder::build(piece.to_vec(), sub_re) {
                                Some(sub_ci) => RawPrefilter::OwnedAsciiCi(sub_ci),
                                None => RawPrefilter::None,
                            }
                        } else if q.is_ascii_alphabetic() {
                            match AsciiCiFinder::build(vec![q_lower], None) {
                                Some(sub_ci) if !sub_ci.has_k_or_s => {
                                    RawPrefilter::OwnedAsciiCi(sub_ci)
                                }
                                _ => RawPrefilter::None,
                            }
                        } else {
                            let single = [q];
                            RawPrefilter::OwnedLiteral {
                                finder: memmem::Finder::new(&single).into_owned(),
                                finder_rev: memmem::FinderRev::new(&single).into_owned(),
                                len: 1,
                            }
                        }
                    }
                    _ => RawPrefilter::BorrowedAsciiCi(ci),
                };
                Self {
                    pattern,
                    regex_local: anchored_regex.clone(),
                    prefilter,
                }
            }
            CompiledPattern::Regex {
                regex,
                can_raw_always,
                can_raw_no_quotes,
                ..
            } => {
                let local = regex.clone();
                let prefilter = if quote.is_none() && *can_raw_no_quotes {
                    RawPrefilter::Regex {
                        regex: local.clone(),
                        requires_quote_free: false,
                        quote: None,
                    }
                } else if *can_raw_always && quote == Some(b'"') {
                    RawPrefilter::Regex {
                        regex: local.clone(),
                        requires_quote_free: false,
                        quote,
                    }
                } else if *can_raw_no_quotes {
                    RawPrefilter::Regex {
                        regex: local.clone(),
                        requires_quote_free: true,
                        quote,
                    }
                } else {
                    RawPrefilter::None
                };
                Self {
                    pattern,
                    regex_local: Some(local),
                    prefilter,
                }
            }
        }
    }

    #[inline]
    fn matches_cell(&self, bytes: &[u8]) -> bool {
        match self.pattern {
            CompiledPattern::LiteralCs {
                needle,
                finder,
                anchor_start,
                anchor_end,
                ..
            } => match (*anchor_start, *anchor_end) {
                (true, true) => bytes == needle.as_slice(),
                (true, false) => bytes.starts_with(needle),
                (false, true) => bytes.ends_with(needle),
                (false, false) => finder.find(bytes).is_some(),
            },
            CompiledPattern::AsciiCi {
                ci,
                anchor_start,
                anchor_end,
                ..
            } => match (*anchor_start, *anchor_end) {
                (true, true) => {
                    if bytes.len() == ci.needle.len() && bytes.eq_ignore_ascii_case(&ci.needle) {
                        return true;
                    }
                    if ci.has_k_or_s && bytes.iter().any(|&b| b >= 0x80) {
                        return self
                            .regex_local
                            .as_ref()
                            .is_some_and(|re| re.is_match(bytes));
                    }
                    false
                }
                (true, false) => {
                    if bytes.len() >= ci.needle.len()
                        && bytes[..ci.needle.len()].eq_ignore_ascii_case(&ci.needle)
                    {
                        return true;
                    }
                    if ci.has_k_or_s && bytes.iter().any(|&b| b >= 0x80) {
                        return self
                            .regex_local
                            .as_ref()
                            .is_some_and(|re| re.is_match(bytes));
                    }
                    false
                }
                (false, true) => {
                    if bytes.len() >= ci.needle.len()
                        && bytes[bytes.len() - ci.needle.len()..].eq_ignore_ascii_case(&ci.needle)
                    {
                        return true;
                    }
                    if ci.has_k_or_s && bytes.iter().any(|&b| b >= 0x80) {
                        return self
                            .regex_local
                            .as_ref()
                            .is_some_and(|re| re.is_match(bytes));
                    }
                    false
                }
                (false, false) => ci.is_match(bytes),
            },
            CompiledPattern::Regex { .. } => self
                .regex_local
                .as_ref()
                .expect("regex matcher has local regex")
                .is_match(bytes),
        }
    }
}

fn longest_quote_free_piece(needle: &[u8], quote: u8) -> &[u8] {
    needle
        .split(|&b| b == quote)
        .max_by_key(|piece| piece.len())
        .unwrap_or(&[])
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
    pattern: Pattern,
    scope: Scope,
    forward: bool,
    start: Pos,
    /// The next row to scan going forward, or one past it going backward.
    next: usize,
    /// Set once only the rows up to and including the starting row are left to scan.
    last_pass: bool,
}

impl Search {
    pub fn new(pattern: Pattern, forward: bool, start: Pos) -> Self {
        let next = if forward { start.row } else { start.row + 1 };
        Self {
            pattern,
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
        let wave_rows = self.wave_rows(table.source().format);
        while Instant::now() < deadline {
            // Read before `rows`, so that once indexed the row count is final.
            let indexed = table.source().is_indexed();
            let rows = table.rows();
            let chunk = match (self.forward, self.last_pass) {
                (true, false) => self.next..rows.min(self.next.saturating_add(wave_rows)),
                (true, true) => {
                    self.next..(self.start.row + 1).min(self.next.saturating_add(wave_rows))
                }
                (false, false) => self.next.saturating_sub(wave_rows)..self.next.min(rows),
                (false, true) => {
                    self.next.saturating_sub(wave_rows).max(self.start.row)..self.next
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

    fn wave_rows(&self, format: Format) -> usize {
        if self.scope == Scope::Row {
            return 1;
        }
        let has_prefilter = match &*self.pattern.inner {
            CompiledPattern::LiteralCs { .. } | CompiledPattern::AsciiCi { .. } => true,
            CompiledPattern::Regex {
                can_raw_always,
                can_raw_no_quotes,
                ..
            } => *can_raw_always || (format.quote.is_none() && *can_raw_no_quotes),
        };
        if has_prefilter {
            PREFILTER_WAVE_ROWS
        } else {
            FALLBACK_WAVE_ROWS
        }
    }

    /// Scans `rows` (with a local inline probe for nearby hits, then parallel partitions
    /// with shared early cancellation) and returns the match nearest the starting point.
    fn scan(&self, table: &Table, rows: Range<usize>) -> Option<Pos> {
        if rows.is_empty() {
            return None;
        }
        let format = table.source().format;
        let len = rows.end - rows.start;

        // Small range or single-row scope: run inline with zero thread-spawn overhead.
        if len <= LOCAL_PROBE_ROWS || self.scope == Scope::Row {
            let best = AtomicUsize::new(if self.forward { usize::MAX } else { 0 });
            let matcher = ThreadMatcher::new(&self.pattern.inner, format);
            let mut fields = Vec::new();
            return self.scan_part(table, rows, &matcher, &best, &mut fields);
        }

        // Probe the nearest `LOCAL_PROBE_ROWS` inline so nearby hits (like `n`/`N` or
        // `backward_early`) return in microseconds without paying thread-spawn latency.
        let (probe, rest) = if self.forward {
            let mid = rows.start + LOCAL_PROBE_ROWS;
            (rows.start..mid, mid..rows.end)
        } else {
            let mid = rows.end - LOCAL_PROBE_ROWS;
            (mid..rows.end, rows.start..mid)
        };
        {
            let best = AtomicUsize::new(if self.forward { usize::MAX } else { 0 });
            let matcher = ThreadMatcher::new(&self.pattern.inner, format);
            let mut fields = Vec::new();
            if let Some(hit) = self.scan_part(table, probe, &matcher, &best, &mut fields) {
                return Some(hit);
            }
        }

        // Check if remaining bytes warrant spawning worker threads.
        let est_bytes = estimate_range_bytes(table, rest.clone());
        let max_threads = thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .clamp(1, MAX_SEARCH_THREADS);
        let rest_len = rest.end - rest.start;
        let workers = if est_bytes < PARALLEL_MIN_BYTES || max_threads <= 1 {
            1
        } else {
            (est_bytes / PARALLEL_MIN_BYTES)
                .clamp(1, max_threads)
                .min(rest_len)
        };

        if workers <= 1 {
            let best = AtomicUsize::new(if self.forward { usize::MAX } else { 0 });
            let matcher = ThreadMatcher::new(&self.pattern.inner, format);
            let mut fields = Vec::new();
            return self.scan_part(table, rest, &matcher, &best, &mut fields);
        }

        let best_row = AtomicUsize::new(if self.forward { usize::MAX } else { 0 });
        let per_worker = rest_len.div_ceil(workers);
        let mut ranges: Vec<Range<usize>> = (0..workers)
            .map(|w| {
                let s = rest.start + w * per_worker;
                s.min(rest.end)..(s + per_worker).min(rest.end)
            })
            .filter(|r| !r.is_empty())
            .collect();
        if !self.forward {
            // Order partitions nearest-first so partition 0 runs on the calling thread.
            ranges.reverse();
        }

        let best_ref = &best_row;
        thread::scope(|scope| {
            let handles: Vec<_> = ranges[1..]
                .iter()
                .cloned()
                .map(|part| {
                    scope.spawn(move || {
                        let matcher = ThreadMatcher::new(&self.pattern.inner, format);
                        let mut fields = Vec::new();
                        self.scan_part(table, part, &matcher, best_ref, &mut fields)
                    })
                })
                .collect();

            let matcher = ThreadMatcher::new(&self.pattern.inner, format);
            let mut fields = Vec::new();
            let first = self.scan_part(table, ranges[0].clone(), &matcher, best_ref, &mut fields);

            let mut winner = first;
            for h in handles {
                if let Some(pos) = h.join().unwrap() {
                    winner = Some(match winner {
                        None => pos,
                        Some(cur) => self.pick_nearer(cur, pos),
                    });
                }
            }
            winner
        })
    }

    #[inline]
    fn pick_nearer(&self, a: Pos, b: Pos) -> Pos {
        let a_key = (a.row, a.col);
        let b_key = (b.row, b.col);
        if self.forward {
            if b_key < a_key { b } else { a }
        } else if b_key > a_key {
            b
        } else {
            a
        }
    }

    #[inline]
    fn is_past_best(&self, row: usize, best_row: &AtomicUsize) -> bool {
        let best = best_row.load(Ordering::Relaxed);
        if self.forward { row >= best } else { row < best }
    }

    #[inline]
    fn record_best(&self, row: usize, best_row: &AtomicUsize) {
        if self.forward {
            best_row.fetch_min(row, Ordering::Relaxed);
        } else {
            best_row.fetch_max(row + 1, Ordering::Relaxed);
        }
    }

    fn scan_part<'a>(
        &self,
        table: &'a Table,
        rows: Range<usize>,
        matcher: &ThreadMatcher<'_>,
        best_row: &AtomicUsize,
        fields: &mut Vec<&'a [u8]>,
    ) -> Option<Pos> {
        if rows.is_empty() {
            return None;
        }
        let slices = table.run_slices(rows);
        if self.forward {
            for slice in slices {
                if slice.table_rows.start >= best_row.load(Ordering::Relaxed) {
                    return None;
                }
                if let Some(pos) = self.scan_run_slice(table, slice, matcher, best_row, fields) {
                    return Some(pos);
                }
            }
        } else {
            for slice in slices.into_iter().rev() {
                if slice.table_rows.end <= best_row.load(Ordering::Relaxed) {
                    return None;
                }
                if let Some(pos) = self.scan_run_slice(table, slice, matcher, best_row, fields) {
                    return Some(pos);
                }
            }
        }
        None
    }

    fn scan_run_slice<'a>(
        &self,
        table: &'a Table,
        slice: RunSlice,
        matcher: &ThreadMatcher<'_>,
        best_row: &AtomicUsize,
        fields: &mut Vec<&'a [u8]>,
    ) -> Option<Pos> {
        match slice.kind {
            RunKind::New { first } => {
                let count = slice.table_rows.end - slice.table_rows.start;
                if self.forward {
                    for i in 0..count {
                        let tr = slice.table_rows.start + i;
                        if self.is_past_best(tr, best_row) {
                            return None;
                        }
                        let edits = table.row_edits(Id::New(first + i));
                        if let Some(col) =
                            self.verify_row(table, tr, &[], edits, matcher, fields, false)
                        {
                            self.record_best(tr, best_row);
                            return Some(Pos { row: tr, col });
                        }
                    }
                } else {
                    for i in (0..count).rev() {
                        let tr = slice.table_rows.start + i;
                        if self.is_past_best(tr, best_row) {
                            return None;
                        }
                        let edits = table.row_edits(Id::New(first + i));
                        if let Some(col) =
                            self.verify_row(table, tr, &[], edits, matcher, fields, false)
                        {
                            self.record_best(tr, best_row);
                            return Some(Pos { row: tr, col });
                        }
                    }
                }
                None
            }
            RunKind::Source { first } => {
                let count = slice.table_rows.end - slice.table_rows.start;
                let src_start = first;
                let src_end = first + count;
                let tbl_start = slice.table_rows.start;

                if !table.has_source_edits() {
                    return self.scan_unedited_source(
                        table,
                        src_start..src_end,
                        tbl_start,
                        first,
                        matcher,
                        best_row,
                        fields,
                    );
                }

                if self.forward {
                    let mut cur = src_start;
                    for (&er, row_edits) in table.source_edits_in(src_start..src_end) {
                        if cur < er
                            && let Some(pos) = self.scan_unedited_source(
                                table,
                                cur..er,
                                tbl_start,
                                first,
                                matcher,
                                best_row,
                                fields,
                            )
                        {
                            return Some(pos);
                        }
                        let tr = tbl_start + (er - first);
                        if self.is_past_best(tr, best_row) {
                            return None;
                        }
                        let raw = table.source().row(er);
                        if let Some(col) = self.verify_row(
                            table,
                            tr,
                            raw,
                            Some(row_edits),
                            matcher,
                            fields,
                            true,
                        ) {
                            self.record_best(tr, best_row);
                            return Some(Pos { row: tr, col });
                        }
                        cur = er + 1;
                    }
                    if cur < src_end {
                        return self.scan_unedited_source(
                            table,
                            cur..src_end,
                            tbl_start,
                            first,
                            matcher,
                            best_row,
                            fields,
                        );
                    }
                } else {
                    let mut cur = src_end;
                    for (&er, row_edits) in table.source_edits_in(src_start..src_end).rev() {
                        if er + 1 < cur
                            && let Some(pos) = self.scan_unedited_source(
                                table,
                                (er + 1)..cur,
                                tbl_start,
                                first,
                                matcher,
                                best_row,
                                fields,
                            )
                        {
                            return Some(pos);
                        }
                        let tr = tbl_start + (er - first);
                        if self.is_past_best(tr, best_row) {
                            return None;
                        }
                        let raw = table.source().row(er);
                        if let Some(col) = self.verify_row(
                            table,
                            tr,
                            raw,
                            Some(row_edits),
                            matcher,
                            fields,
                            true,
                        ) {
                            self.record_best(tr, best_row);
                            return Some(Pos { row: tr, col });
                        }
                        cur = er;
                    }
                    if src_start < cur {
                        return self.scan_unedited_source(
                            table,
                            src_start..cur,
                            tbl_start,
                            first,
                            matcher,
                            best_row,
                            fields,
                        );
                    }
                }
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_unedited_source<'a>(
        &self,
        table: &'a Table,
        src_rows: Range<usize>,
        tbl_start: usize,
        run_src_first: usize,
        matcher: &ThreadMatcher<'_>,
        best_row: &AtomicUsize,
        fields: &mut Vec<&'a [u8]>,
    ) -> Option<Pos> {
        let src_a = src_rows.start;
        let src_b = src_rows.end;
        if src_a >= src_b {
            return None;
        }
        if self.forward {
            if tbl_start + (src_a - run_src_first) >= best_row.load(Ordering::Relaxed) {
                return None;
            }
        } else if tbl_start + (src_b - run_src_first) <= best_row.load(Ordering::Relaxed) {
            return None;
        }

        let source = table.source();
        let data = source.data();
        let byte_a = source.row_start(src_a);
        let byte_b = source.row_start(src_b);
        if byte_a >= byte_b {
            return None;
        }

        if matcher.prefilter.is_available()
            && matcher.prefilter.can_prefilter_slice(&data[byte_a..byte_b])
        {
            if self.forward {
                return self.scan_unedited_prefilter_forward(
                    table,
                    source,
                    data,
                    src_a..src_b,
                    byte_a..byte_b,
                    tbl_start,
                    run_src_first,
                    matcher,
                    best_row,
                    fields,
                );
            } else if !matcher.prefilter.is_regex() {
                return self.scan_unedited_prefilter_backward(
                    table,
                    source,
                    data,
                    src_a..src_b,
                    byte_a..byte_b,
                    tbl_start,
                    run_src_first,
                    matcher,
                    best_row,
                    fields,
                );
            } else {
                return self.scan_unedited_regex_backward(
                    table,
                    source,
                    data,
                    src_a..src_b,
                    byte_a..byte_b,
                    tbl_start,
                    run_src_first,
                    matcher,
                    best_row,
                    fields,
                );
            }
        }

        // Per-row zero-alloc fallback (for empty-matching / anchored general regexes
        // or quote-containing slices with quote-capable regexes).
        self.scan_unedited_row_by_row(
            table,
            source,
            data,
            src_a..src_b,
            byte_a..byte_b,
            tbl_start,
            run_src_first,
            matcher,
            best_row,
            fields,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_unedited_prefilter_forward<'a>(
        &self,
        table: &'a Table,
        source: &'a Source,
        data: &'a [u8],
        src_rows: Range<usize>,
        bytes: Range<usize>,
        tbl_start: usize,
        run_src_first: usize,
        matcher: &ThreadMatcher<'_>,
        best_row: &AtomicUsize,
        fields: &mut Vec<&'a [u8]>,
    ) -> Option<Pos> {
        let format = source.format;
        let max_len = matcher.prefilter.max_match_len();
        let mut cur_byte = bytes.start;
        let mut cur_src_row = src_rows.start;

        while cur_byte < bytes.end {
            if tbl_start + (cur_src_row - run_src_first) >= best_row.load(Ordering::Relaxed) {
                return None;
            }
            let (win_end, search_end) = match max_len {
                Some(ml) => {
                    let we = (cur_byte + CHECK_STEP_BYTES).min(bytes.end);
                    let se = we.saturating_add(ml.saturating_sub(1)).min(bytes.end);
                    (we, se)
                }
                None => (bytes.end, bytes.end),
            };

            let Some(rel) = matcher.prefilter.find(&data[cur_byte..search_end]) else {
                if search_end >= bytes.end {
                    return None;
                }
                cur_byte = win_end;
                let (cp_row, _) = source.checkpoint_for_offset(cur_byte);
                cur_src_row = cur_src_row.max(cp_row);
                continue;
            };

            let abs_off = cur_byte + rel;
            let (r, r_start, r_end) = resolve_row(
                source,
                data,
                format,
                abs_off,
                src_rows.start,
                bytes.start,
            );
            if r >= src_rows.end {
                return None;
            }
            let tr = tbl_start + (r - run_src_first);
            if tr >= best_row.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(col) =
                self.verify_row(table, tr, &data[r_start..r_end], None, matcher, fields, true)
            {
                self.record_best(tr, best_row);
                return Some(Pos { row: tr, col });
            }
            cur_byte = r_end;
            cur_src_row = r + 1;
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_unedited_prefilter_backward<'a>(
        &self,
        table: &'a Table,
        source: &'a Source,
        data: &'a [u8],
        src_rows: Range<usize>,
        bytes: Range<usize>,
        tbl_start: usize,
        run_src_first: usize,
        matcher: &ThreadMatcher<'_>,
        best_row: &AtomicUsize,
        fields: &mut Vec<&'a [u8]>,
    ) -> Option<Pos> {
        let format = source.format;
        let max_len = matcher.prefilter.max_match_len().unwrap_or(1);
        let mut cur_end = bytes.end;
        let mut cur_end_row = src_rows.end;

        while cur_end > bytes.start {
            if tbl_start + (cur_end_row - run_src_first) <= best_row.load(Ordering::Relaxed) {
                return None;
            }
            let win_start = cur_end.saturating_sub(CHECK_STEP_BYTES).max(bytes.start);
            let search_start = win_start
                .saturating_sub(max_len.saturating_sub(1))
                .max(bytes.start);

            let Some(rel) = matcher.prefilter.rfind(&data[search_start..cur_end]) else {
                if search_start <= bytes.start {
                    return None;
                }
                cur_end = win_start;
                continue;
            };

            let abs_off = search_start + rel;
            let (r, r_start, r_end) = resolve_row(
                source,
                data,
                format,
                abs_off,
                src_rows.start,
                bytes.start,
            );
            let tr = tbl_start + (r - run_src_first);
            if tr < best_row.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(col) =
                self.verify_row(table, tr, &data[r_start..r_end], None, matcher, fields, true)
            {
                self.record_best(tr, best_row);
                return Some(Pos { row: tr, col });
            }
            cur_end = r_start;
            cur_end_row = r;
        }
        None
    }

    /// Backward general-regex prefiltering using checkpoint-snapped blocks (so no cell match
    /// can ever straddle a block boundary).
    #[allow(clippy::too_many_arguments)]
    fn scan_unedited_regex_backward<'a>(
        &self,
        table: &'a Table,
        source: &'a Source,
        data: &'a [u8],
        src_rows: Range<usize>,
        bytes: Range<usize>,
        tbl_start: usize,
        run_src_first: usize,
        matcher: &ThreadMatcher<'_>,
        best_row: &AtomicUsize,
        fields: &mut Vec<&'a [u8]>,
    ) -> Option<Pos> {
        let format = source.format;
        let RawPrefilter::Regex { regex, .. } = &matcher.prefilter else {
            unreachable!();
        };
        let mut cur_end = bytes.end;
        let mut cur_end_row = src_rows.end;

        while cur_end > bytes.start {
            if tbl_start + (cur_end_row - run_src_first) <= best_row.load(Ordering::Relaxed) {
                return None;
            }
            let target = cur_end
                .saturating_sub(REGEX_BACKWARD_BLOCK_BYTES)
                .max(bytes.start);
            let (mut blk_row, mut blk_start) = source.checkpoint_for_offset(target);
            if blk_start < bytes.start {
                blk_row = src_rows.start;
                blk_start = bytes.start;
            }
            // Ensure progress even if a single checkpoint span exceeds REGEX_BACKWARD_BLOCK_BYTES.
            if blk_start >= cur_end {
                blk_row = src_rows.start;
                blk_start = bytes.start;
            }

            if regex.is_match(&data[blk_start..cur_end]) {
                // Collect rows in this small block that match the regex and verify from the end.
                let mut pos = blk_start;
                let mut r = blk_row;
                let mut block_hits: Vec<(usize, usize, usize)> = Vec::new();
                while pos < cur_end && r < cur_end_row {
                    let end = format.row_end(data, pos);
                    if regex.is_match(&data[pos..end]) {
                        block_hits.push((r, pos, end));
                    }
                    pos = end;
                    r += 1;
                }
                for (hr, rs, re) in block_hits.into_iter().rev() {
                    let tr = tbl_start + (hr - run_src_first);
                    if tr < best_row.load(Ordering::Relaxed) {
                        return None;
                    }
                    if let Some(col) =
                        self.verify_row(table, tr, &data[rs..re], None, matcher, fields, true)
                    {
                        self.record_best(tr, best_row);
                        return Some(Pos { row: tr, col });
                    }
                }
            }

            cur_end = blk_start;
            cur_end_row = blk_row;
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_unedited_row_by_row<'a>(
        &self,
        table: &'a Table,
        source: &'a Source,
        data: &'a [u8],
        src_rows: Range<usize>,
        bytes: Range<usize>,
        tbl_start: usize,
        run_src_first: usize,
        matcher: &ThreadMatcher<'_>,
        best_row: &AtomicUsize,
        fields: &mut Vec<&'a [u8]>,
    ) -> Option<Pos> {
        let format = source.format;
        if self.forward {
            let mut pos = bytes.start;
            for r in src_rows {
                let tr = tbl_start + (r - run_src_first);
                if (r & 63) == 0 && tr >= best_row.load(Ordering::Relaxed) {
                    return None;
                }
                if pos >= bytes.end {
                    break;
                }
                let end = format.row_end(data, pos);
                if let Some(col) =
                    self.verify_row(table, tr, &data[pos..end], None, matcher, fields, true)
                {
                    self.record_best(tr, best_row);
                    return Some(Pos { row: tr, col });
                }
                pos = end;
            }
            None
        } else {
            // Walk backward in checkpoint-sized blocks so we still terminate early on late matches!
            let mut cur_end = bytes.end;
            let mut cur_end_row = src_rows.end;
            let mut block_rows: Vec<(usize, usize, usize)> = Vec::with_capacity(64);
            while cur_end > bytes.start {
                if tbl_start + (cur_end_row - run_src_first) <= best_row.load(Ordering::Relaxed) {
                    return None;
                }
                let (mut blk_row, mut blk_start) =
                    source.checkpoint_for_offset(cur_end.saturating_sub(1));
                if blk_start < bytes.start {
                    blk_row = src_rows.start;
                    blk_start = bytes.start;
                }
                block_rows.clear();
                let mut pos = blk_start;
                let mut r = blk_row;
                while pos < cur_end && r < cur_end_row {
                    let end = format.row_end(data, pos);
                    block_rows.push((r, pos, end));
                    pos = end;
                    r += 1;
                }
                for &(hr, rs, re) in block_rows.iter().rev() {
                    let tr = tbl_start + (hr - run_src_first);
                    if tr < best_row.load(Ordering::Relaxed) {
                        return None;
                    }
                    if let Some(col) =
                        self.verify_row(table, tr, &data[rs..re], None, matcher, fields, true)
                    {
                        self.record_best(tr, best_row);
                        return Some(Pos { row: tr, col });
                    }
                }
                cur_end = blk_start;
                cur_end_row = blk_row;
            }
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_row<'a>(
        &self,
        table: &'a Table,
        table_row: usize,
        raw: &'a [u8],
        edits: Option<&RowEdits>,
        matcher: &ThreadMatcher<'_>,
        fields: &mut Vec<&'a [u8]>,
        parse_source: bool,
    ) -> Option<usize> {
        let cols = table.cols();
        if cols.is_empty() {
            return None;
        }
        let format = table.source().format;
        if parse_source {
            format.fields_into(split_ending(raw).0, fields);
        } else {
            fields.clear();
        }

        let check_col = |col_idx: usize| -> bool {
            let col_id = cols[col_idx];
            if let Some(text) = edits.and_then(|e| e.get(col_id)) {
                return matcher.matches_cell(text.as_bytes());
            }
            let raw_field = match col_id {
                Id::Source(n) => fields.get(n).copied().unwrap_or_default(),
                Id::New(_) => &[],
            };
            match format.decode_bytes(raw_field) {
                Cow::Borrowed(bytes) => matcher.matches_cell(bytes),
                Cow::Owned(bytes) => matcher.matches_cell(&bytes),
            }
        };

        if self.scope == Scope::Col {
            let c = self.start.col;
            if c < cols.len() && self.is_candidate(table_row, c) && check_col(c) {
                return Some(c);
            }
            return None;
        }

        if self.forward {
            for col in 0..cols.len() {
                if self.is_candidate(table_row, col) && check_col(col) {
                    return Some(col);
                }
            }
        } else {
            for col in (0..cols.len()).rev() {
                if self.is_candidate(table_row, col) && check_col(col) {
                    return Some(col);
                }
            }
        }
        None
    }

    #[inline]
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

#[inline]
fn resolve_row(
    source: &Source,
    data: &[u8],
    format: Format,
    abs_off: usize,
    min_src_row: usize,
    min_byte: usize,
) -> (usize, usize, usize) {
    let (mut r, mut r_start) = source.checkpoint_for_offset(abs_off);
    if r < min_src_row {
        r = min_src_row;
        r_start = min_byte;
    }
    loop {
        let r_end = format.row_end(data, r_start);
        if r_end > abs_off || r_end >= data.len() {
            return (r, r_start, r_end);
        }
        r += 1;
        r_start = r_end;
    }
}

fn estimate_range_bytes(table: &Table, rows: Range<usize>) -> usize {
    let slices = table.run_slices(rows);
    let source = table.source();
    let mut total = 0usize;
    for slice in slices {
        let count = slice.table_rows.end - slice.table_rows.start;
        match slice.kind {
            RunKind::Source { first } => {
                let s = source.row_start(first);
                let e = source.row_start(first + count);
                total += e.saturating_sub(s);
            }
            RunKind::New { .. } => {
                total += count * 32;
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::tests::table;

    fn find(
        table: &Table,
        pattern: &str,
        forward: bool,
        start: Pos,
        scope: Scope,
    ) -> Option<(Pos, bool)> {
        let pat = compile(pattern).unwrap();
        let mut search = Search::new(pat, forward, start).within(scope);
        loop {
            match search.advance(table) {
                Progress::Pending => {}
                Progress::Found { at, wrapped } => return Some((at, wrapped)),
                Progress::NotFound => return None,
            }
        }
    }

    #[test]
    fn matches_escaped_quotes_and_rejects_cross_delimiter_false_positives() {
        let t = table("a,b\nfoo,bar\n1,\"say \"\"hi\"\"\"\n5\" pipe,ok\n");
        // Cross-delimiter `o,b` exists in raw bytes `foo,bar` but NOT in any cell!
        assert_eq!(find(&t, "o,b", true, Pos { row: 0, col: 0 }, Scope::Table), None);
        assert_eq!(find(&t, "o,b", false, Pos { row: 3, col: 1 }, Scope::Table), None);

        // Escaped quote `say "hi"` (case-insensitive & case-sensitive, forward & backward).
        assert_eq!(
            find(&t, "say \"hi\"", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 2, col: 1 }, false))
        );
        assert_eq!(
            find(&t, "say \"hi\"", false, Pos { row: 3, col: 1 }, Scope::Table),
            Some((Pos { row: 2, col: 1 }, false))
        );
        assert_eq!(
            find(&t, "say \"HI\"", true, Pos { row: 0, col: 0 }, Scope::Table),
            None
        );
        // Unquoted mid-field quote `5" pipe`.
        assert_eq!(
            find(&t, "5\" pipe", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 3, col: 0 }, false))
        );
        // Quote-only pattern.
        assert_eq!(
            find(&t, "\"", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 2, col: 1 }, false))
        );
    }

    #[test]
    fn respects_deleted_columns_and_edited_cells() {
        let mut t = table("a,b,c\nold,secret,x\nkeep,other,y\n");
        t.delete_cols(1..2);
        // `secret` was in deleted column 1 -> must NOT match!
        assert_eq!(
            find(&t, "secret", true, Pos { row: 0, col: 0 }, Scope::Table),
            None
        );
        // Edit `old` -> `fresh`: `old` must no longer match, `fresh` must match!
        t.set(1, 0, "fresh".into());
        assert_eq!(
            find(&t, "old", true, Pos { row: 0, col: 0 }, Scope::Table),
            None
        );
        assert_eq!(
            find(&t, "fresh", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 1, col: 0 }, false))
        );
        assert_eq!(
            find(&t, "fresh", false, Pos { row: 2, col: 1 }, Scope::Table),
            Some((Pos { row: 1, col: 0 }, false))
        );
    }

    #[test]
    fn handles_empty_regex_anchors_and_unicode_case_folding() {
        let t = table("a,b\n,x\n1,café\n2,Kelvin \u{212a} and long \u{017f}\n3,foo\n");
        // Empty-matching regex `^$` matches empty cell (1, 0).
        assert_eq!(
            find(&t, "^$", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 1, col: 0 }, false))
        );
        // Non-ASCII case folding: `é` vs `É` (smart-case lowercase -> CI).
        assert_eq!(
            find(&t, "café", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 2, col: 1 }, false))
        );
        let t_upper = table("a\nCAFÉ\n");
        assert_eq!(
            find(&t_upper, "café", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 1, col: 0 }, false))
        );
        // Unicode folding of `k` -> U+212A (K) and `s` -> U+017F (ſ).
        assert_eq!(
            find(&t, "kelvin k", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 3, col: 1 }, false))
        );
        assert_eq!(
            find(&t, "long s", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 3, col: 1 }, false))
        );
        assert_eq!(
            find(&t, "long s", false, Pos { row: 4, col: 1 }, Scope::Table),
            Some((Pos { row: 3, col: 1 }, false))
        );
        // Regex `.`, ASCII ranges, and POSIX classes matching escaped quote inside quoted field!
        let t_q = table("a\n\"x\"\"y\"\n");
        for pat in [
            "x.y",
            "x[!-#]y",
            "x[ -~]y",
            "x[[:punct:]]y",
            "x[[:graph:]]y",
            "x[[:print:]]y",
            "x[[:ascii:]]y",
            "x[[:^digit:]]y",
            r"x[\t-~]y",
        ] {
            assert_eq!(
                find(&t_q, pat, true, Pos { row: 0, col: 0 }, Scope::Table),
                Some((Pos { row: 1, col: 0 }, false)),
                "pattern {pat} should match escaped quote"
            );
        }
        // Fast-path sanity check: `[A-Z]` still does not trigger quote-matching conservatism.
        assert!(!regex_may_match_quote("NEEDLE_[A-Z]+_ROW_TAG", b'"'));

        // Overlapping `anchor_end` with Unicode Kelvin `K` (non-overlapping `find_iter` bug).
        let t_overlap = table("a\naka\u{212a}a\n");
        assert_eq!(
            find(&t_overlap, "aka$", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 1, col: 0 }, false))
        );
        assert_eq!(
            find(&t_overlap, "aka$", false, Pos { row: 1, col: 0 }, Scope::Table),
            Some((Pos { row: 1, col: 0 }, true))
        );

        // Case-insensitive search with uppercase custom quote char (`-q A`).
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "h\nAhelloAAworldA\naa\n").unwrap();
        let src = Source::open(file.path(), Some(b','), Some(b'A')).unwrap();
        src.wait_until_indexed();
        let t_custom_q = Table::new(src);
        assert_eq!(
            find(&t_custom_q, "helloaworld", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 1, col: 0 }, false))
        );
        assert_eq!(
            find(&t_custom_q, "helloaworld", false, Pos { row: 2, col: 0 }, Scope::Table),
            Some((Pos { row: 1, col: 0 }, false))
        );
        assert_eq!(
            find(&t_custom_q, "aa", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 2, col: 0 }, false))
        );
    }

    #[test]
    fn same_row_forward_backward_wrap_and_scopes() {
        let t = table("a,b,c\nhit,mid,hit\nother,hit,end\n");
        // Forward from (1, 0) finds (1, 2) without wrapping.
        assert_eq!(
            find(&t, "hit", true, Pos { row: 1, col: 0 }, Scope::Table),
            Some((Pos { row: 1, col: 2 }, false))
        );
        // Forward from (2, 1) wraps to (1, 0).
        assert_eq!(
            find(&t, "hit", true, Pos { row: 2, col: 1 }, Scope::Table),
            Some((Pos { row: 1, col: 0 }, true))
        );
        // Backward from (1, 2) finds (1, 0) without wrapping.
        assert_eq!(
            find(&t, "hit", false, Pos { row: 1, col: 2 }, Scope::Table),
            Some((Pos { row: 1, col: 0 }, false))
        );
        // Backward from (1, 0) wraps to (2, 1).
        assert_eq!(
            find(&t, "hit", false, Pos { row: 1, col: 0 }, Scope::Table),
            Some((Pos { row: 2, col: 1 }, true))
        );
        // Scope::Row does not leave row 1 or wrap.
        assert_eq!(
            find(&t, "hit", true, Pos { row: 1, col: 2 }, Scope::Row),
            None
        );
        // Scope::Col checks only col 1, does not wrap.
        assert_eq!(
            find(&t, "hit", true, Pos { row: 0, col: 1 }, Scope::Col),
            Some((Pos { row: 2, col: 1 }, false))
        );
        assert_eq!(
            find(&t, "hit", true, Pos { row: 2, col: 1 }, Scope::Col),
            None
        );
    }

    #[test]
    fn parallel_search_returns_exact_nearest_match_in_both_directions() {
        // Large enough to trigger multi-threaded search (> 256 KB & > 4096 rows).
        let mut content = String::from("id,tag,text\n");
        for i in 0..30_000 {
            if i == 8_000 || i == 15_000 || i == 25_000 {
                content.push_str(&format!("{i},TARGET_ROW,padding_payload_bytes_here\n"));
            } else {
                content.push_str(&format!("{i},normal_{i},padding_payload_bytes_here\n"));
            }
        }
        let t = table(&content);
        // Forward from row 0 must return row 8_001 (header + 8000), not 15_001 or 25_001!
        assert_eq!(
            find(&t, "TARGET_ROW", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 8_001, col: 1 }, false))
        );
        assert_eq!(
            find(&t, "target_row", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 8_001, col: 1 }, false))
        );
        assert_eq!(
            find(&t, "TARGET_[A-Z]+", true, Pos { row: 0, col: 0 }, Scope::Table),
            Some((Pos { row: 8_001, col: 1 }, false))
        );
        // Backward from last row must return row 25_001, not 15_001 or 8_001!
        let last = t.rows() - 1;
        assert_eq!(
            find(&t, "TARGET_ROW", false, Pos { row: last, col: 2 }, Scope::Table),
            Some((Pos { row: 25_001, col: 1 }, false))
        );
        assert_eq!(
            find(&t, "target_row", false, Pos { row: last, col: 2 }, Scope::Table),
            Some((Pos { row: 25_001, col: 1 }, false))
        );
        assert_eq!(
            find(&t, "TARGET_[A-Z]+", false, Pos { row: last, col: 2 }, Scope::Table),
            Some((Pos { row: 25_001, col: 1 }, false))
        );
    }

    #[test]
    fn search_waits_while_indexing_is_incomplete() {
        let mut content = String::from("a,b\n");
        for i in 0..10_000 {
            content.push_str(&format!("{i},val_{i}\n"));
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &content).unwrap();
        let source = Source::open(file.path(), None, Some(b'"')).unwrap();
        let t = Table::new(source);
        let pat = compile("val_9999").unwrap();
        let mut search = Search::new(pat, true, Pos { row: 0, col: 0 });
        loop {
            match search.advance(&t) {
                Progress::Pending => std::thread::yield_now(),
                Progress::Found { at, wrapped } => {
                    assert_eq!(at, Pos { row: 10_000, col: 1 });
                    assert!(!wrapped);
                    break;
                }
                Progress::NotFound => panic!("should find val_9999 once indexed"),
            }
        }
    }
}
