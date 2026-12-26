//! Streaming search over a confined, already-open descriptor.
use super::{CHUNK, MAX, Result, check, err, grep_regex};
use std::{collections::VecDeque, fs::File, os::unix::fs::FileExt};

struct Line {
    number: usize,
    text: String,
    shortened: bool,
    hit: bool,
}

struct Lines<'a> {
    file: &'a File,
    abort: &'a dyn Fn() -> bool,
    offset: u64,
    buf: [u8; CHUNK + 3],
    carry: usize,
    text: String,
    pos: usize,
    previous_cr: bool,
    number: usize,
    done: bool,
}

impl<'a> Lines<'a> {
    fn new(file: &'a File, abort: &'a dyn Fn() -> bool) -> Self {
        Self {
            file,
            abort,
            offset: 0,
            buf: [0; CHUNK + 3],
            carry: 0,
            text: String::new(),
            pos: 0,
            previous_cr: false,
            number: 0,
            done: false,
        }
    }

    // UTF-8 errors are skipped as in open(..., errors="ignore"). An
    // incomplete final scalar is decoded together with the next read.
    fn refill(&mut self) -> Result<bool> {
        self.text.clear();
        self.pos = 0;
        while self.text.is_empty() {
            check(self.abort)?;
            let n = self
                .file
                .read_at(&mut self.buf[self.carry..self.carry + CHUNK], self.offset)
                .map_err(err)?;
            if n == 0 {
                return Ok(false);
            }
            self.offset += n as u64;
            let end = self.carry + n;
            let mut start = 0;
            while start < end {
                match std::str::from_utf8(&self.buf[start..end]) {
                    Ok(s) => {
                        self.text.push_str(s);
                        start = end;
                    }
                    Err(e) => {
                        let valid = start + e.valid_up_to();
                        self.text
                            .push_str(std::str::from_utf8(&self.buf[start..valid]).unwrap());
                        start = valid;
                        if let Some(len) = e.error_len() {
                            start += len;
                        } else {
                            break;
                        }
                    }
                }
            }
            self.carry = end - start;
            self.buf.copy_within(start..end, 0);
        }
        Ok(true)
    }

    fn next(
        &mut self,
        matches: &mut dyn FnMut(&str, bool) -> Result<bool>,
    ) -> Result<Option<Line>> {
        if self.done {
            return Ok(None);
        }
        check(self.abort)?;
        self.number += 1;
        let mut text = String::new();
        let mut remaining = 500;
        let mut shortened = false;
        loop {
            if self.pos == self.text.len() && !self.refill()? {
                self.done = true;
            }
            if std::mem::take(&mut self.previous_cr) && self.text[self.pos..].starts_with('\n') {
                self.pos += 1;
                continue;
            }
            let s = &self.text[self.pos..];
            let cut = s.find(['\r', '\n']);
            let part = &s[..cut.unwrap_or(s.len())];
            let end = cut.is_some() || self.done;
            // Retain only the display prefix even when the match is later.
            if !shortened {
                for c in part.chars() {
                    if remaining == 0 {
                        shortened = true;
                        text.push_str("... [truncated]");
                        break;
                    }
                    text.push(c);
                    remaining -= 1;
                }
            }
            let hit = matches(part, end)?;
            self.pos += part.len();
            if end {
                if cut.is_some() {
                    self.previous_cr = self.text.as_bytes()[self.pos] == b'\r';
                    self.pos += 1;
                }
                return Ok(Some(Line {
                    number: self.number,
                    text,
                    shortened,
                    hit,
                }));
            }
        }
    }
}

// KMP continues through arbitrary chunk boundaries in O(pattern) space.
// Literal mode lowercases as Python does. An ordinary regex with no
// metacharacters uses simple folding, even on the substring fast path.
pub(super) struct Needle {
    text: String,
    fail: Vec<usize>,
    literal: bool,
    insensitive: bool,
}

impl Needle {
    pub(super) fn new(pattern: &str, literal: bool, insensitive: bool) -> Self {
        let mut needle = Self {
            text: String::new(),
            fail: Vec::new(),
            literal,
            insensitive,
        };
        needle.text = needle.case(pattern).into_owned();
        let bytes = needle.text.as_bytes();
        needle.fail.resize(bytes.len(), 0);
        let mut n = 0;
        for i in 1..bytes.len() {
            while n > 0 && bytes[i] != bytes[n] {
                n = needle.fail[n - 1];
            }
            if bytes[i] == bytes[n] {
                n += 1;
            }
            needle.fail[i] = n;
        }
        needle
    }
    fn case<'a>(&self, s: &'a str) -> std::borrow::Cow<'a, str> {
        if !self.insensitive {
            s.into()
        } else if self.literal {
            s.to_lowercase().into()
        } else {
            s.chars().map(grep_regex::fold).collect::<String>().into()
        }
    }
    fn advance(&self, mut at: usize, part: &str) -> usize {
        let bytes = self.text.as_bytes();
        if at < bytes.len() {
            for &b in part.as_bytes() {
                while at > 0 && b != bytes[at] {
                    at = self.fail[at - 1];
                }
                if b == bytes[at] {
                    at += 1;
                    if at == bytes.len() {
                        break;
                    }
                }
            }
        }
        at
    }

    fn scanner(&self) -> impl FnMut(&str, bool) -> Result<bool> + '_ {
        let sigma = self.literal && self.insensitive && self.text.contains(['σ', 'ς']);
        let mut at = 0;
        let mut before_cased = 0;
        let mut previous_cased = false;
        move |part, end| {
            if sigma && (!end || previous_cased) {
                // Final sigma depends on the nearest non-ignorable letters
                // on both sides. Keep two KMP offsets instead of buffering a
                // potentially unbounded run of combining marks. A leading AΣ
                // models a cased predecessor. Its σ/ς selects the prior offset.
                let prefix = if previous_cased { "AΣ" } else { "" };
                let mut framed = format!("{prefix}{part}");
                let lower = framed.to_lowercase();
                // A trailing Σ models a cased successor. It becomes ς exactly
                // when the last significant character before it was cased.
                framed.push('Σ');
                let continued = framed.to_lowercase();
                let scan = |s: &str| {
                    let offset = if previous_cased && s.starts_with("aσ") {
                        before_cased
                    } else {
                        at
                    };
                    self.advance(offset, &s[prefix.len()..])
                };
                let next = scan(&lower);
                before_cased = scan(&continued[..continued.len() - 'Σ'.len_utf8()]);
                previous_cased = continued.ends_with('ς');
                at = next;
            } else if at < self.text.len() {
                at = self.advance(at, &self.case(part));
            }
            let matched = at == self.text.len();
            if end {
                at = 0;
                before_cased = 0;
                previous_cased = false;
            }
            Ok(matched)
        }
    }
}

impl Line {
    // The separators ':' and '-' have equal widths. Include one newline
    // per row so adjacent windows can be added without special casing gaps.
    fn bytes_with_newline(&self, path: &str) -> usize {
        let digits = self.number.ilog10() as usize + 1;
        path.len() + digits + self.text.len() + 4
    }
}

#[derive(Default)]
pub(super) struct Hits {
    pub count: usize,
    pub shortened: bool,
    pub lines: usize,
    pub bytes: usize,
    display_bytes: usize,
}
impl Hits {
    fn record(&mut self, lines: usize, bytes_with_newlines: usize) {
        // The complete joined output has no leading or trailing newline.
        let first = usize::from(self.lines == 0);
        self.lines = self.lines.saturating_add(lines);
        self.bytes = self
            .bytes
            .saturating_add(bytes_with_newlines.saturating_sub(first));
    }

    // Keep only the prefix and the first overflowing row. The shared
    // truncator uses that last row to determine the exact display boundary.
    fn display(&mut self, rows: &mut Vec<String>, path: &str, line: &Line, hit: usize) {
        if self.display_bytes > MAX {
            return;
        }
        let sep = if line.number == hit { ':' } else { '-' };
        let row = format!("{path}{sep}{}{sep} {}", line.number, line.text);
        self.display_bytes += row.len() + usize::from(!rows.is_empty());
        rows.push(row);
    }
}

pub(super) struct Search<'a> {
    pub context: usize,
    pub limit: usize,
    pub needle: Needle,
    pub regex: Option<grep_regex::Regex>,
    pub abort: &'a dyn Fn() -> bool,
}
impl Search<'_> {
    // Both ends of each context window advance monotonically. Subtracting
    // the two prefix sizes counts repeated rows even after the display fills,
    // without retaining or rescanning an arbitrarily large overlap.
    pub fn file(
        &self,
        file: &File,
        path: &str,
        rows: &mut Vec<String>,
        hits: &mut Hits,
    ) -> Result<bool> {
        // A Unix filename may contain LF. Python counts physical lines
        // after formatting, so the path contributes to every emitted row.
        let lines_per_row = path.split('\n').count();
        let mut input = Lines::new(file, self.abort);
        let mut before = Lines::new(file, self.abort);
        let mut through = Lines::new(file, self.abort);
        let (mut before_bytes, mut through_bytes) = (0usize, 0usize);
        let mut overlap: VecDeque<Line> = VecDeque::new();
        let mut plain = self.needle.scanner();
        let mut regex = self.regex.as_ref().map(|r| r.scanner(self.abort));
        let matches: &mut dyn FnMut(&str, bool) -> Result<bool> = match &mut regex {
            Some(scan) => scan,
            None => &mut plain,
        };
        while let Some(line) = input.next(matches)? {
            if !line.hit {
                continue;
            }
            hits.count += 1;
            if self.context == 0 {
                hits.shortened |= line.shortened;
                hits.record(lines_per_row, line.bytes_with_newline(path));
                hits.display(rows, path, &line, line.number);
            } else {
                let first = line.number.saturating_sub(self.context).max(1);
                let last = line.number.saturating_add(self.context);
                while before.number < first - 1 {
                    let Some(row) = before.next(&mut |_, _| Ok(false))? else {
                        break;
                    };
                    before_bytes += row.bytes_with_newline(path);
                }
                while overlap.front().is_some_and(|row| row.number < first) {
                    overlap.pop_front();
                }
                for row in &overlap {
                    if hits.display_bytes > MAX {
                        break;
                    }
                    hits.display(rows, path, row, line.number);
                }
                while through.number < last {
                    let Some(row) = through.next(&mut |_, _| Ok(false))? else {
                        break;
                    };
                    through_bytes += row.bytes_with_newline(path);
                    if row.number >= first {
                        hits.shortened |= row.shortened;
                        hits.display(rows, path, &row, line.number);
                        if hits.display_bytes <= MAX {
                            overlap.push_back(row);
                        }
                    }
                }
                hits.record(
                    through
                        .number
                        .saturating_sub(before.number)
                        .saturating_mul(lines_per_row),
                    through_bytes.saturating_sub(before_bytes),
                );
            }
            if hits.count >= self.limit {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grep_aborts_after_a_single_fragment_of_an_unterminated_line() {
        let file = tempfile::tempfile().unwrap();
        file.set_len((CHUNK * 8) as u64).unwrap();
        let delivered = std::cell::Cell::new(0);
        let abort = || delivered.get() != 0;
        let mut input = Lines::new(&file, &abort);
        let result = input.next(&mut |part, end| {
            assert!(!end);
            delivered.set(part.len());
            Ok(false)
        });
        assert!(matches!(result, Err(e) if e == "Operation aborted"));
        assert_eq!(delivered.get(), CHUNK);
        assert_eq!(input.offset, CHUNK as u64);
    }
}
