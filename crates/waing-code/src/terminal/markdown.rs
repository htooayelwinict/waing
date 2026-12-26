//! Rendering for the full-screen assistant transcript.
use super::{Display, tokens, truncate, visible_width};

/// Render only complete inline tokens. A fence can stay open while streaming.
/// Only the renderer may introduce terminal controls.
pub fn render(text: &str, width: usize, display: &Display) -> Vec<String> {
    let width = width.max(1);
    let clean: String = text
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    let clean = clean.replace('\t', "   ");
    let lines: Vec<_> = clean.lines().collect();
    let mut view = View {
        display,
        width,
        rows: vec![],
    };
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if line.trim_start().starts_with("```") {
            let start = i;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                view.code(lines[i]);
                i += 1;
            }
            if start == i {
                view.code("");
            }
            i += 1;
        } else if line.contains('|') && lines.get(i).is_some_and(|s| separator(s)) {
            i += 1;
            let start = i;
            while i < lines.len() && lines[i].contains('|') {
                i += 1;
            }
            let rows = &lines[start..i];
            // Stacking repeats the entire header for every row. Keep sparse
            // tables as source if those labels would dominate the transcript.
            let source = rows.iter().map(|s| s.len()).sum::<usize>() + line.len();
            if line.len().saturating_mul(rows.len()) > source.saturating_mul(16) {
                for raw in &lines[start - 2..i] {
                    view.push(String::new(), view.style("text", raw));
                }
            } else {
                view.table(line, rows);
            }
        } else {
            view.block(line);
        }
    }
    if lines.is_empty() {
        view.rows.push(String::new());
    }
    view.rows
}

struct View<'a> {
    display: &'a Display,
    width: usize,
    rows: Vec<String>,
}

fn cells(line: &str) -> impl Iterator<Item = &str> {
    line.trim().trim_matches('|').split('|').map(str::trim)
}

fn separator(line: &str) -> bool {
    line.contains('|')
        && cells(line).all(|s| {
            let s = s.replace(' ', "");
            let s = s.strip_prefix(':').unwrap_or(&s);
            let s = s.strip_suffix(':').unwrap_or(s);
            s.len() >= 3 && s.bytes().all(|b| b == b'-')
        })
}

impl View<'_> {
    fn style(&self, role: &str, text: &str) -> String {
        if text.is_empty() {
            String::new()
        } else {
            self.display.paint(role, text)
        }
    }

    fn emphasis(&self, code: u8, text: String) -> String {
        if self.display.color == "none" {
            text
        } else {
            format!(
                "\x1b[{code}m{text}\x1b[{}m",
                code + if code == 1 { 21 } else { 20 }
            )
        }
    }

    fn inline(&self, text: &str, role: &str, depth: usize) -> String {
        if depth >= 12 {
            return self.style(role, text);
        }
        let mut out = String::new();
        let mut start = 0;
        for (i, c) in text.char_indices() {
            if i < start || !matches!(c, '[' | '`' | '*' | '_' | '~') {
                continue;
            }
            // Bound lookahead on unmatched punctuation in a streaming response.
            let rest = &text[i..text.floor_char_boundary(text.len().min(i + 8192))];
            if c == '[' {
                let Some((label, tail)) = rest[1..].split_once(']') else {
                    continue;
                };
                let Some((url, _)) = tail.strip_prefix('(').and_then(|s| s.split_once(')')) else {
                    continue;
                };
                if label.is_empty() || url.is_empty() {
                    continue;
                }
                out += &self.style(role, &text[start..i]);
                out += &self.style("mdLink", label);
                out += &self.style("mdLinkUrl", &format!(" ({})", url.trim()));
                start = i + label.len() + url.len() + 4;
                continue;
            }
            let word = |c: char| c == '_' || c.is_alphanumeric();
            let (marker, code) = match c {
                '`' => ("`", 0),
                '*' if rest.starts_with("**") => ("**", 1),
                '~' if rest.starts_with("~~") => ("~~", 9),
                '*' if !text[..i].ends_with('*') => ("*", 3),
                '_' if !text[..i].ends_with(word)
                    && !rest[1..].starts_with(|c: char| c == '_' || c.is_whitespace()) =>
                {
                    ("_", 3)
                }
                _ => continue,
            };
            let body = &rest[marker.len()..];
            let Some((end, _)) = body.match_indices(marker).find(|(j, _)| {
                if code == 0 {
                    return true;
                }
                if *j == 0 {
                    return false;
                }
                let after = &text[i + marker.len() * 2 + j..];
                match marker {
                    "_" => {
                        !body[..*j].ends_with(|c: char| c == '_' || c.is_whitespace())
                            && !after.starts_with(word)
                    }
                    "*" => !body[..*j].ends_with('*') && !after.starts_with('*'),
                    _ => true,
                }
            }) else {
                continue;
            };
            out += &self.style(role, &text[start..i]);
            let value = &body[..end];
            out += &if code == 0 {
                self.style("mdCode", value)
            } else {
                self.emphasis(code, self.inline(value, role, depth + 1))
            };
            start = i + marker.len() * 2 + end;
        }
        out + &self.style(role, &text[start..])
    }

    fn push(&mut self, prefix: String, content: String) {
        let indent = visible_width(&prefix);
        let width = self.width.saturating_sub(indent).max(1);
        let mut line = prefix;
        let continuation = " ".repeat(indent.min(self.width));
        let mut used = 0;
        let mut empty = true;
        for word in content.split(' ') {
            if !empty {
                if used + 1 + visible_width(word) <= width {
                    line.push(' ');
                    used += 1;
                } else {
                    self.rows.push(truncate(&line, self.width, "", false));
                    line.clone_from(&continuation);
                    used = 0;
                    empty = true;
                }
            }
            for (token, n) in tokens(word) {
                let (token, n) = match n {
                    Some(n) if n > width => ("?", 1),
                    _ => (token, n.unwrap_or(0)),
                };
                if used + n > width {
                    self.rows.push(truncate(&line, self.width, "", false));
                    line.clone_from(&continuation);
                    used = 0;
                }
                line.push_str(token);
                empty = false;
                used += n;
            }
        }
        self.rows.push(truncate(&line, self.width, "", false));
    }

    fn code(&mut self, line: &str) {
        let role = if line.starts_with('+') && !line.starts_with("+++") {
            "toolDiffAdded"
        } else if line.starts_with('-') && !line.starts_with("---") {
            "toolDiffRemoved"
        } else if line.starts_with(' ') {
            "toolDiffContext"
        } else {
            "mdCodeBlock"
        };
        self.push(
            self.style("mdCodeBlockBorder", "│ "),
            self.style(role, line),
        );
    }

    fn block(&mut self, line: &str) {
        let s = line.trim_start();
        let hashes = s.bytes().take_while(|&b| b == b'#').count();
        let digits = s.bytes().take_while(u8::is_ascii_digit).count();
        if s.is_empty() {
            self.rows.push(String::new());
        } else if line.len() - s.len() <= 3
            && (1..=6).contains(&hashes)
            && s[hashes..].starts_with(char::is_whitespace)
            && !s[hashes..].trim().is_empty()
        {
            self.push(
                String::new(),
                self.emphasis(1, self.inline(s[hashes..].trim(), "mdHeading", 0)),
            );
        } else if let Some(quote) = s.strip_prefix('>') {
            self.push(
                self.style("mdQuoteBorder", "│ "),
                self.inline(quote.strip_prefix(' ').unwrap_or(quote), "mdQuote", 0),
            );
        } else if let Some(item) = s
            .strip_prefix(['-', '*', '+'])
            .filter(|v| v.starts_with(char::is_whitespace) && !v.trim().is_empty())
        {
            self.push(
                self.style("mdListBullet", "• "),
                self.inline(item.trim_start(), "text", 0),
            );
        } else if digits > 0
            && let Some(item) = s[digits..]
                .strip_prefix(['.', ')'])
                .filter(|v| v.starts_with(char::is_whitespace) && !v.trim().is_empty())
        {
            self.push(
                self.style("mdListBullet", &format!("{}. ", &s[..digits])),
                self.inline(item.trim_start(), "text", 0),
            );
        } else if s.trim_end().len() >= 3
            && s.starts_with(['-', '*', '_'])
            && s.trim_end().bytes().all(|b| b == s.as_bytes()[0])
        {
            self.rows.push(self.style("mdHr", &"─".repeat(self.width)));
        } else {
            self.push(String::new(), self.inline(line, "text", 0));
        }
    }

    fn table(&mut self, header: &str, rows: &[&str]) {
        let labels: Vec<_> = cells(header).collect();
        let mut widths: Vec<_> = labels.iter().map(|s| visible_width(s)).collect();
        for row in rows {
            for (w, s) in widths.iter_mut().zip(cells(row)) {
                *w = (*w).max(visible_width(s));
            }
        }
        if widths.iter().sum::<usize>() + 3 * widths.len() + 1 <= self.width {
            let border = |s: &str| self.display.paint("mdCodeBlockBorder", s);
            for (i, row) in std::iter::once(header)
                .chain(rows.iter().copied())
                .enumerate()
            {
                let mut values = cells(row);
                let role = if i == 0 { "mdHeading" } else { "text" };
                let mut line = border("| ");
                for (j, w) in widths.iter().enumerate() {
                    if j > 0 {
                        line += &border(" | ");
                    }
                    let value = values.next().unwrap_or_default();
                    let pad = " ".repeat(w - visible_width(value));
                    line += &self.inline(&format!("{value}{pad}"), role, 0);
                }
                line += &border(" |");
                self.rows.push(truncate(&line, self.width, "", false));
            }
        } else {
            for (i, row) in rows.iter().enumerate() {
                if i > 0 {
                    self.rows.push(String::new());
                }
                let mut values = cells(row);
                for label in &labels {
                    self.push(
                        self.style("mdHeading", &format!("{label}: ")),
                        self.inline(values.next().unwrap_or_default(), "text", 0),
                    );
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::visible_width;
    use serde_json::Value;

    fn compare(fences: bool) {
        let samples: Vec<Value> =
            serde_json::from_str(include_str!("../../tests/fixtures/markdown.json")).unwrap();
        let mut seen = 0;
        for sample in samples {
            let text = sample["text"].as_str().unwrap();
            if text.contains("```") != fences {
                continue;
            }
            let theme = sample["theme"].as_str().unwrap();
            let term = match sample["mode"].as_str().unwrap() {
                "none" => "dumb",
                "256color" => "xterm-256color",
                "truecolor" => "xterm",
                other => panic!("unknown color mode {other}"),
            };
            let display =
                Display::detect(Some(theme), &|name| (name == "TERM").then(|| term.into()));
            let width = sample["width"].as_u64().unwrap() as usize;
            let got = render(text, width, &display);
            assert!(got.iter().all(|s| visible_width(s) <= width), "{sample:?}");
            assert_eq!(
                serde_json::json!(got),
                sample["lines"],
                "{} {theme} {term}",
                sample["case"]
            );
            seen += 1;
        }
        assert_eq!(seen, if fences { 20 } else { 42 });
    }

    #[test]
    fn python_code_fences_diff_roles_and_open_streams() {
        compare(true);
    }

    #[test]
    fn python_inline_blocks_and_responsive_tables() {
        compare(false);
    }

    #[test]
    fn model_text_cannot_supply_terminal_controls() {
        let rows = render(
            "a\x1b]52;c;data\x07\x1b[2J\n```\n\x1b[31mcolor",
            80,
            &Display::default(),
        );
        assert!(
            rows.iter().all(|row| !row.contains(char::is_control)),
            "{rows:?}"
        );
    }

    #[test]
    fn sparse_table_does_not_multiply_missing_columns_by_every_row() {
        let text = format!("{}b\n---|---\n{}", "a|".repeat(1024), "a|b\n".repeat(128));
        let rows = render(&text, 40, &Display::default());
        assert!(
            rows.len() < text.len(),
            "expanded into {} lines",
            rows.len()
        );
        assert!(rows.last().unwrap().contains('b'));
    }

    #[test]
    fn narrow_columns_keep_unicode_and_streamed_tokens_bounded() {
        let display = Display::detect(None, &|_| None);
        for width in 1..=12 {
            for text in [
                "\u{732b}**bold",
                "[guide](file",
                "```\n\u{1f9ed}wide\n",
                "- e\u{301}",
            ] {
                let rows = render(text, width, &display);
                assert!(
                    rows.iter().all(|row| visible_width(row) <= width),
                    "{rows:?}"
                );
            }
        }
    }
}
