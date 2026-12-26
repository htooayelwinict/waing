//! Terminal adapters. Editor offsets count Unicode scalars, display positions count cells.
pub mod markdown;
use std::fmt::Write as _;

const MARKER: &str = "\x1b_waing:c\x07";

fn properties(c: char) -> (usize, bool) {
    let i = CELLS.partition_point(|&(start, _, _)| start <= c as u32);
    let (_, width, extend) = CELLS[i - 1];
    (width as usize, extend)
}

/// Whether a scalar joins the preceding grapheme, such as a combining mark.
pub(crate) fn extends(c: char) -> bool {
    properties(c).1
}

// Yield complete ANSI controls separately so clipping never splits an escape.
fn tokens(mut s: &str) -> impl Iterator<Item = (&str, Option<usize>)> {
    std::iter::from_fn(move || {
        let c = s.chars().next()?;
        let end = if let Some(rest) = s.strip_prefix("\x1b[") {
            rest.bytes()
                .position(|b| (0x40..=0x7e).contains(&b))
                .map(|i| i + 3)
        } else if s.starts_with("\x1b]") || s.starts_with("\x1b_") {
            s.find('\x07')
                .map(|i| i + 1)
                .into_iter()
                .chain(s.find("\x1b\\").map(|i| i + 2))
                .min()
        } else {
            None
        };
        let (token, rest) = s.split_at(end.unwrap_or(c.len_utf8()));
        s = rest;
        Some((token, end.is_none().then(|| properties(c).0)))
    })
}

pub fn visible_width(s: &str) -> usize {
    tokens(s).filter_map(|(_, w)| w).sum()
}

fn prefix(s: &str, width: usize) -> (&str, usize) {
    let (mut end, mut used, mut offset) = (0, 0, 0);
    for (t, w) in tokens(s) {
        offset += t.len();
        if let Some(n) = w {
            if used + n > width {
                break;
            }
            used += n;
            end = offset;
        }
    }
    (&s[..end], used)
}

pub fn truncate(s: &str, w: usize, ellipsis: &str, pad: bool) -> String {
    if w == 0 {
        return String::new();
    }
    let (head, n) = prefix(s, w);
    let (mut out, used) = if head.len() == s.len()
        || !tokens(&s[head.len()..]).any(|(_, n)| n.is_some_and(|n| n > 0))
    {
        (s.to_owned(), n)
    } else {
        let (suffix, m) = prefix(ellipsis, w);
        let (body, k) = if visible_width(ellipsis) >= w {
            if m == 0 {
                return if pad { " ".repeat(w) } else { String::new() };
            }
            ("", 0)
        } else {
            prefix(s, w - m)
        };
        let mut out = format!("{body}\x1b[0m");
        if !suffix.is_empty() {
            out.push_str(suffix);
            out.push_str("\x1b[0m")
        }
        (out, k + m)
    };
    if pad {
        out.push_str(&" ".repeat(w - used))
    }
    out
}

struct Cell<'a> {
    glyph: &'a str,
    start: usize,
    end: usize,
    width: usize,
}

fn cells(mut text: &str) -> impl Iterator<Item = Cell<'_>> {
    let mut start = 0;
    std::iter::from_fn(move || {
        let mut chars = text.char_indices().peekable();
        let (_, first) = chars.next()?;
        let regional = |c| matches!(c, '🇦'..='🇿');
        if regional(first) && chars.peek().is_some_and(|&(_, c)| regional(c)) {
            chars.next();
        } else if first != '\n' {
            loop {
                while chars.next_if(|&(_, c)| properties(c).1).is_some() {}
                if chars.next_if(|&(_, c)| c == '\u{200d}').is_none()
                    || chars.next_if(|&(_, c)| c != '\n').is_none()
                {
                    break;
                }
            }
        }
        let len = chars.peek().map_or(text.len(), |&(i, _)| i);
        let (glyph, rest) = text.split_at(len);
        text = rest;
        let end = start + glyph.chars().count();
        let cell = Cell {
            glyph,
            start,
            end,
            width: visible_width(glyph),
        };
        start = end;
        Some(cell)
    })
}

pub fn horizontal(s: &str, c: usize, right: bool) -> usize {
    let offset = if right {
        c
    } else if c == 0 {
        return 0;
    } else {
        c - 1
    };
    cells(s).find(|x| offset < x.end).map_or_else(
        || s.chars().count(),
        |x| if right { x.end } else { x.start },
    )
}

/// Preserve the visual column across lines. Reset sticky after horizontal edits.
pub fn vertical(s: &str, c: usize, d: isize, sticky: &mut Option<usize>) -> usize {
    let lines: Vec<_> = s.split('\n').collect();
    let mut starts = vec![0];
    for (i, ch) in s.chars().enumerate() {
        if ch == '\n' {
            starts.push(i + 1)
        }
    }
    let row = starts.partition_point(|&x| x <= c) - 1;
    let col = *sticky.get_or_insert_with(|| {
        cells(lines[row])
            .take_while(|x| x.end <= c - starts[row])
            .map(|x| x.width)
            .sum()
    });
    let target = row.saturating_add_signed(d).min(lines.len() - 1);
    let mut used = 0;
    for x in cells(lines[target]) {
        used += x.width;
        if used > col {
            return starts[target] + x.start;
        }
    }
    starts[target] + lines[target].chars().count()
}

/// Wrap the focused editor body, retaining the row containing the insertion offset.
pub fn editor_rows(s: &str, c: usize, width: usize, height: usize) -> Vec<String> {
    let w = width.max(1);
    let mut rows = vec![String::new()];
    let (mut col, mut focus) = (0, 0);
    let end = s.chars().count();
    let tail = Cell {
        glyph: " ",
        start: end,
        end: end + 1,
        width: 1,
    };
    for cell in cells(s).chain((c == end).then_some(tail)) {
        let newline = cell.glyph == "\n";
        let selected = (cell.start..cell.end).contains(&c);
        if !newline || selected {
            let (glyph, n) = if newline {
                (" ", 1)
            } else if cell.width > w {
                ("?", 1)
            } else {
                (cell.glyph, cell.width)
            };
            if col + n > w {
                rows.push(String::new());
                col = 0;
            }
            if selected {
                focus = rows.len() - 1;
                write!(rows[focus], "{MARKER}\x1b[7m{glyph}\x1b[27m").unwrap();
            } else {
                rows.last_mut().unwrap().push_str(glyph)
            }
            col += n;
        }
        if newline {
            rows.push(String::new());
            col = 0;
        }
    }
    let start = (focus + 1).saturating_sub(height);
    rows.into_iter().skip(start).take(height).collect()
}

/// Draw control characters as symbols, one for one, so offsets stay valid and
/// pasted text cannot command the terminal.
pub(crate) fn inert(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\n' => c,
            '\0'..='\x1f' => char::from_u32(0x2400 + c as u32).unwrap(),
            '\x7f' => '\u{2421}',
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect()
}

/// Wrap plain text to the terminal width, one entry per screen row.
pub(crate) fn wrap(s: &str, width: usize) -> Vec<String> {
    let w = width.max(1);
    let s = s.replace('\t', "   ");
    let mut rows = vec![String::new()];
    let mut col = 0;
    for cell in cells(&s) {
        let (glyph, n) = if cell.width > w {
            ("?", 1)
        } else {
            (cell.glyph, cell.width)
        };
        if glyph == "\n" || col + n > w {
            rows.push(String::new());
            col = 0;
        }
        if glyph != "\n" {
            rows.last_mut().unwrap().push_str(glyph);
            col += n;
        }
    }
    rows
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Key(String),
    Paste(String),
}
#[derive(Default)]
pub struct Input {
    pending: Vec<u8>,
    paste: Option<Vec<u8>>,
    /// How much of the paste marker the latest bytes spell. Neither a timeout
    /// nor the keys those bytes were read as may reset it. Otherwise a slow
    /// link could turn pasted lines into submitted ones.
    marker: usize,
    duplicate: Option<char>,
}

fn sequence_len(b: &[u8]) -> Option<usize> {
    if b[0] != 27 {
        let n = match b[0] {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => 1,
        };
        return match std::str::from_utf8(&b[..n.min(b.len())]) {
            Ok(_) => Some(n),
            Err(e) => e.error_len(),
        };
    }
    match *b.get(1)? {
        b'[' if b.starts_with(b"\x1b[M") => (b.len() >= 6).then_some(6),
        b'[' => {
            let start = if b.get(2) == Some(&b'[') { 3 } else { 2 };
            b[start..]
                .iter()
                .position(|x| (0x40..=0x7e).contains(x) || *x == b'$')
                .map(|i| start + i + 1)
        }
        b']' | b'P' | b'_' => (2..b.len())
            .find(|&i| (b[i] == 7 && b[1] == b']') || b[i - 1..=i] == *b"\x1b\\")
            .map(|i| i + 1),
        b'O' => (b.len() >= 3).then_some(3),
        27 => Some(1),
        _ => sequence_len(&b[1..]).map(|n| n + 1),
    }
}

impl Input {
    /// A read boundary inside a paste or escape sequence is not an Enter key.
    pub(crate) fn incomplete(&self) -> bool {
        self.paste.is_some() || !self.pending.is_empty()
    }

    /// Feed one read. Keep incomplete UTF-8, escape sequences and pastes between reads.
    pub fn feed(&mut self, b: &[u8]) -> Vec<Event> {
        const PASTE: &[u8] = b"\x1b[200~";
        let mut events = vec![];
        for &byte in b {
            if let Some(paste) = &mut self.paste {
                paste.push(byte);
                if paste.ends_with(b"\x1b[201~") {
                    paste.truncate(paste.len() - 6);
                    events.push(Event::Paste(String::from_utf8_lossy(paste).into_owned()));
                    self.paste = None;
                }
                continue;
            }
            self.pending.push(byte);
            self.marker = if byte == PASTE[self.marker] {
                self.marker + 1
            } else {
                usize::from(byte == PASTE[0])
            };
            if self.marker == PASTE.len() {
                self.marker = 0;
                self.pending.clear();
                self.duplicate = None;
                self.paste = Some(vec![]);
                continue;
            }
            while !self.pending.is_empty() {
                let Some(n) = sequence_len(&self.pending) else {
                    break;
                };
                let s = String::from_utf8_lossy(&self.pending[..n]).into_owned();
                self.pending.drain(..n);
                if self.duplicate.take().is_some_and(|c| s == c.to_string()) {
                    continue;
                }
                self.duplicate = s
                    .strip_prefix("\x1b[")
                    .and_then(|s| s.strip_suffix('u'))
                    .and_then(|s| s.split(':').next()?.parse().ok())
                    .and_then(char::from_u32)
                    .filter(|&c| c >= ' ');
                events.push(Event::Key(s));
            }
        }
        events
    }
    /// Called by the input owner after the escape ambiguity timeout (10 ms).
    pub fn timeout(&mut self) -> Vec<Event> {
        if self.pending.first() != Some(&27) {
            return vec![];
        }
        vec![Event::Key(
            String::from_utf8_lossy(&std::mem::take(&mut self.pending)).into_owned(),
        )]
    }
}

/// Canonical chord and Kitty event kind (1 press, 2 repeat, 3 release).
pub fn chord(s: &str) -> (String, u8) {
    let plain = match s {
        "\x1b" => "escape",
        "\r" | "\n" => "enter",
        "\t" => "tab",
        "\x7f" => "backspace",
        "\x1bOH" => "home",
        "\x1bOF" => "end",
        _ if s.len() == 1 && (1..=26).contains(&s.as_bytes()[0]) => {
            return (format!("ctrl+{}", (s.as_bytes()[0] + 96) as char), 1);
        }
        _ if s.len() == 2 && s.starts_with('\x1b') && s.as_bytes()[1].is_ascii_alphanumeric() => {
            return (format!("alt+{}", s[1..].to_ascii_lowercase()), 1);
        }
        _ => return csi_chord(s).unwrap_or_else(|| (s.to_ascii_lowercase(), 1)),
    };
    (plain.into(), 1)
}

fn csi_chord(s: &str) -> Option<(String, u8)> {
    let body = s.strip_prefix("\x1b[")?;
    if body.is_empty() || !body.is_ascii() {
        return None;
    }
    let (args, end) = body.split_at(body.len() - 1);
    let (code, mods) = args.split_once(';').unwrap_or((args, "1"));
    let (mods, kind) = mods.split_once(':').unwrap_or((mods, "1"));
    let mask = match end {
        "$" => 1,
        "^" => 4,
        _ => mods.parse::<u16>().ok()?.checked_sub(1)?,
    };
    let key = match end {
        "A" => "up",
        "B" => "down",
        "C" => "right",
        "D" => "left",
        "H" => "home",
        "F" => "end",
        "~" | "$" | "^" => match code.trim_start_matches('[') {
            "1" | "7" => "home",
            "4" | "8" => "end",
            "2" => "insert",
            "3" => "delete",
            "5" => "pageUp",
            "6" => "pageDown",
            _ => return None,
        },
        "u" => match code.split(':').next()?.parse().ok()? {
            57421 => "pageUp",
            57422 => "pageDown",
            57423 => "home",
            57424 => "end",
            57425 => "insert",
            57426 => "delete",
            n => &char::from_u32(n)?.to_ascii_lowercase().to_string(),
        },
        _ => return None,
    };
    let mut name = String::new();
    for (bit, prefix) in [(4, "ctrl+"), (2, "alt+"), (1, "shift+"), (8, "super+")] {
        if mask & bit != 0 {
            name.push_str(prefix)
        }
    }
    name.push_str(key);
    Some((name, kind.parse().ok()?))
}

pub fn background(s: &str) -> Option<[u8; 3]> {
    let s = s.strip_prefix("\x1b]11;")?;
    let s = s
        .strip_suffix('\x07')
        .or_else(|| s.strip_suffix("\x1b\\"))?
        .trim();
    fn scale(c: &str) -> Option<u8> {
        if c.is_empty() || c.len() > 8 || !c.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let max = (1u64 << (4 * c.len())) - 1;
        Some(((u64::from_str_radix(c, 16).ok()? * 255 + max / 2) / max) as u8)
    }
    if let Some(hex) = s.strip_prefix('#') {
        if !hex.is_ascii() || !matches!(hex.len(), 6 | 12) {
            return None;
        }
        let n = hex.len() / 3;
        return Some([
            scale(&hex[..n])?,
            scale(&hex[n..2 * n])?,
            scale(&hex[2 * n..])?,
        ]);
    }
    let lower = s.to_ascii_lowercase();
    let mut parts = lower
        .strip_prefix("rgb:")
        .or_else(|| lower.strip_prefix("rgba:"))
        .unwrap_or(s)
        .split('/');
    Some([
        scale(parts.next()?)?,
        scale(parts.next()?)?,
        scale(parts.next()?)?,
    ])
}

pub fn foreground(theme: &str, role: &str, text: &str, mode: &str) -> String {
    let Some(i) = THEMES.iter().position(|&name| name == theme) else {
        return text.into();
    };
    let role = if role == "thinkingMax" {
        "thinkingXhigh"
    } else {
        role
    };
    let Some((_, colors)) = PALETTE.iter().find(|(key, _)| *key == role) else {
        return text.into();
    };
    let (rgb, index) = colors[i];
    let [_, r, g, b] = rgb.to_be_bytes();
    match mode {
        "truecolor" => format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[39m"),
        "256color" => format!("\x1b[38;5;{index}m{text}\x1b[39m"),
        _ => text.into(),
    }
}

/// Input must be base64. Reject controls instead of embedding them in an APC.
pub fn kitty(data: &str, cols: u16, rows: u16, id: u32) -> Option<String> {
    if !image_payload(data) {
        return None;
    }
    let mut result = String::new();
    let mut rest = data;
    loop {
        let n = rest.len().min(4096);
        result.push_str("\x1b_G");
        if rest.len() == data.len() {
            write!(result, "a=T,f=100,q=2,C=1,c={cols},r={rows},i={id}").unwrap();
            if rest.len() > n {
                result.push(',')
            }
        }
        if data.len() > 4096 {
            result.push_str(if rest.len() > n { "m=1" } else { "m=0" })
        }
        result.push(';');
        result.push_str(&rest[..n]);
        result.push_str("\x1b\\");
        rest = &rest[n..];
        if rest.is_empty() {
            break;
        }
    }
    Some(result)
}

fn image_payload(data: &str) -> bool {
    data.bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'='))
}

fn encoded_name(name: &str) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for bytes in name.as_bytes().chunks(3) {
        let mut word = [0; 4];
        word[1..=bytes.len()].copy_from_slice(bytes);
        let word = u32::from_be_bytes(word);
        for i in 0..4 {
            out.push(if i > bytes.len() {
                '='
            } else {
                DIGITS[((word >> (18 - 6 * i)) & 63) as usize] as char
            })
        }
    }
    out
}

pub fn iterm(data: &str, cols: u16, name: &str, preserve_aspect: bool) -> Option<String> {
    if !image_payload(data) {
        return None;
    }
    let mut out = format!("\x1b]1337;File=inline=1;width={cols};height=auto");
    if !name.is_empty() {
        write!(out, ";name={}", encoded_name(name)).unwrap()
    }
    if !preserve_aspect {
        out.push_str(";preserveAspectRatio=0")
    }
    write!(out, ":{data}\x07").unwrap();
    Some(out)
}

/// Fit pixel dimensions into columns and rows without distorting the aspect ratio.
pub fn image_size(pixels: (u32, u32), cell: (u16, u16), limits: (u16, u16)) -> (u16, u16) {
    let x = u64::from(pixels.0.max(1)) * u64::from(cell.1.max(1));
    let y = u64::from(pixels.1.max(1)) * u64::from(cell.0.max(1));
    let cols = limits.0.max(1);
    let rows = limits.1.max(1);
    if x * u64::from(rows) > y * u64::from(cols) {
        (cols, (y * u64::from(cols)).div_ceil(x) as u16)
    } else {
        ((x * u64::from(rows)).div_ceil(y) as u16, rows)
    }
}

/// Python's `image_fallback`. A picture without a file name has none.
pub fn fallback(mime: &str, name: &str, width: u32, height: u32) -> String {
    let name = if name.is_empty() {
        String::new()
    } else {
        format!("{name} ")
    };
    format!("[Image: {name}[{mime}] {width}x{height}]")
}

/// How a terminal draws a picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Images {
    Kitty,
    Iterm,
}

/// What this terminal is drawn with: the theme, the colour mode and the
/// picture protocol. The program that owns the environment decides it once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Display {
    theme: &'static str,
    /// `truecolor`, `256color` or `none`.
    color: &'static str,
    pub images: Option<Images>,
}
impl Default for Display {
    /// No colour and no pictures: plain text on any terminal.
    fn default() -> Self {
        Self {
            theme: THEMES[0],
            color: "none",
            images: None,
        }
    }
}
impl Display {
    pub fn themes() -> &'static [&'static str] { &THEMES }

    pub fn select_theme(&mut self,name:&str) -> bool {
        let Some(theme)=THEMES.iter().copied().find(|s| *s==name) else { return false; };
        self.theme=theme;
        true
    }

    /// Python's choices. The theme is the saved one when it is a built-in
    /// theme, else Signal Glass (`ThemeController.select_persisted`). The
    /// colour mode is `_terminal_color_mode`. The picture protocol is the
    /// `images` answer of `detect_capabilities`. `env` reads one variable.
    pub fn detect(theme: Option<&str>, env: &dyn Fn(&str) -> Option<String>) -> Self {
        let set = |name: &str| env(name).is_some_and(|v| !v.is_empty());
        let lower = |name: &str| env(name).unwrap_or_default().to_lowercase();
        let (term, program) = (lower("TERM"), lower("TERM_PROGRAM"));
        let color = if env("NO_COLOR").is_some() || term == "dumb" {
            "none"
        } else if term.contains("256color") {
            "256color"
        } else {
            "truecolor"
        };
        let images = if set("TMUX") || term.starts_with("tmux") || term.starts_with("screen") {
            None
        } else if set("KITTY_WINDOW_ID")
            || program == "kitty"
            || program == "ghostty"
            || term.contains("ghostty")
            || set("GHOSTTY_RESOURCES_DIR")
            || set("WEZTERM_PANE")
            || program == "wezterm"
        {
            Some(Images::Kitty)
        } else if set("ITERM_SESSION_ID") || program == "iterm.app" {
            Some(Images::Iterm)
        } else {
            None
        };
        let theme = THEMES
            .iter()
            .find(|&&name| Some(name) == theme)
            .unwrap_or(&THEMES[0]);
        Self {
            theme,
            color,
            images,
        }
    }
    /// `text` in the colour the theme gives `role`.
    pub fn paint(&self, role: &str, text: &str) -> String {
        foreground(self.theme, role, text, self.color)
    }
    /// The screen rows of one picture `width` columns wide at most, as
    /// Python's `Image.render` lays them out: the picture and the rows it
    /// covers, or one line of text where pictures cannot be drawn. `id` names
    /// a Kitty picture so that a repaint can delete it.
    pub fn picture(&self, data: &str, mime: &str, width: usize, id: u32) -> Vec<String> {
        let pixels = image_pixels(data, mime).unwrap_or((800, 600));
        // The row is written as it is, so nothing in it may move the cursor.
        let plain: String = mime.chars().filter(|c| !c.is_control()).collect();
        let text = || vec![fallback(&plain, "", pixels.0, pixels.1)];
        let Some(protocol) = self.images else {
            return text();
        };
        // Python's default cell, used until a terminal reports its own.
        let cell = (9u16, 18u16);
        let columns = width.saturating_sub(2).clamp(1, 60) as u16;
        let limit = (u32::from(columns) * u32::from(cell.0)).div_ceil(u32::from(cell.1)) as u16;
        let (cols, rows) = image_size(pixels, cell, (columns, limit.max(1)));
        let blank = (1..rows).map(|_| String::new());
        match protocol {
            Images::Kitty => match kitty(data, cols, rows, id) {
                Some(picture) => std::iter::once(picture).chain(blank).collect(),
                None => text(),
            },
            Images::Iterm => match iterm(data, cols, "", true) {
                Some(picture) if rows > 1 => blank
                    .chain([format!("\x1b[{}A{picture}", rows - 1)])
                    .collect(),
                Some(picture) => vec![picture],
                None => text(),
            },
        }
    }
}

/// The first `count` bytes of base64 text, or nothing when it is not base64.
fn decoded(data: &str, count: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut bits, mut held) = (0u32, 0);
    for c in data.trim_end().trim_end_matches('=').bytes() {
        if out.len() >= count {
            break;
        }
        let digit = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            // Python's decoder skips line ends.
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(digit);
        held += 6;
        if held >= 8 {
            held -= 8;
            out.push((bits >> held) as u8);
        }
    }
    Some(out)
}

/// The pixel size a PNG, JPEG, GIF or WebP file states, as Python's
/// `get_image_dimensions` reads it.
pub fn image_pixels(data: &str, mime: &str) -> Option<(u32, u32)> {
    let be = |b: &[u8]| b.iter().fold(0u32, |n, &x| (n << 8) | u32::from(x));
    let le = |b: &[u8]| b.iter().rev().fold(0u32, |n, &x| (n << 8) | u32::from(x));
    match mime {
        "image/png" => {
            let b = decoded(data, 24)?;
            (b.len() >= 24 && b.starts_with(b"\x89PNG")).then(|| (be(&b[16..20]), be(&b[20..24])))
        }
        "image/gif" => {
            let b = decoded(data, 10)?;
            (b.len() >= 10 && (b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a")))
                .then(|| (le(&b[6..8]), le(&b[8..10])))
        }
        "image/webp" => {
            let b = decoded(data, 30)?;
            if b.len() < 30 || &b[..4] != b"RIFF" || &b[8..12] != b"WEBP" {
                return None;
            }
            match &b[12..16] {
                b"VP8 " => Some((le(&b[26..28]) & 0x3fff, le(&b[28..30]) & 0x3fff)),
                b"VP8L" => {
                    let bits = le(&b[21..25]);
                    Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
                }
                b"VP8X" => Some((le(&b[24..27]) + 1, le(&b[27..30]) + 1)),
                _ => None,
            }
        }
        "image/jpeg" => {
            // The size is in the first frame header, after the other segments.
            let b = decoded(data, 1 << 20)?;
            if !b.starts_with(b"\xff\xd8") {
                return None;
            }
            let mut at = 2;
            while at + 9 < b.len() {
                if b[at] != 0xff {
                    at += 1;
                    continue;
                }
                if (0xc0..=0xc2).contains(&b[at + 1]) {
                    return Some((be(&b[at + 7..at + 9]), be(&b[at + 5..at + 7])));
                }
                let length = be(&b[at + 2..at + 4]) as usize;
                if length < 2 {
                    return None;
                }
                at += 2 + length;
            }
            None
        }
        _ => None,
    }
}

#[derive(Default)]
pub struct Screen {
    /// Logical row and visible cell column of the last viewport marker.
    pub cursor: Option<(usize, usize)>,
    previous: Vec<String>,
    width: Option<usize>,
    height: usize,
}

impl Screen {
    /// Render trusted, already laid out rows. Native scrollback owns off-screen lines.
    pub fn render(&mut self, lines: &[&str], height: usize, force: bool) -> String {
        let height = height.max(1);

        self.cursor = lines
            .iter()
            .enumerate()
            .rev()
            .take(height)
            .find_map(|(row, line)| {
                let (before, _) = line.split_once(MARKER)?;
                Some((row, visible_width(before)))
            });
        let cleaned;
        let lines = if let Some((row, _)) = self.cursor {
            cleaned = lines[row].replacen(MARKER, "", 1);
            let mut rows = lines.to_vec();
            rows[row] = &cleaned;
            std::borrow::Cow::Owned(rows)
        } else {
            std::borrow::Cow::Borrowed(lines)
        };
        let lines = lines.as_ref();
        let old = &self.previous;
        let changed = old.iter().zip(lines).take_while(|(a, b)| a == b).count();
        let initial = self.height == 0;
        let clear = force
            || !initial
                && (height != self.height
                    || lines.len() < old.len()
                    || changed < old.len().saturating_sub(height));
        if !initial && !clear && changed == old.len() && old.len() == lines.len() {
            return String::new();
        }
        let mut out = String::from("\x1b[?2026h");
        let stale = if clear { 0 } else { changed };
        for line in &old[stale..] {
            if let Some(header) = line
                .strip_prefix("\x1b_G")
                .and_then(|s| s.split_once(';'))
                .map(|p| p.0)
                && let Some(id) = header
                    .split(',')
                    .find_map(|s| s.strip_prefix("i=")?.parse::<u32>().ok())
            {
                write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\").unwrap();
            }
        }
        let start = if clear {
            out.push_str("\x1b[2J\x1b[H");
            lines.len().saturating_sub(height)
        } else {
            if !initial && !old.is_empty() {
                if changed == old.len() {
                    out.push_str("\r\n")
                } else {
                    let up = old.len() - 1 - changed;
                    if up > 0 {
                        write!(out, "\x1b[{up}A").unwrap()
                    }
                    out.push('\r');
                }
            }
            changed
        };
        for (i, line) in lines[start..].iter().enumerate() {
            if i > 0 {
                out.push_str("\r\n")
            }
            if !initial && !clear {
                out.push_str("\x1b[2K")
            }
            // A picture row is written as it is. An iTerm2 picture may
            // follow a cursor move to the top of its rows.
            if line.starts_with("\x1b_G") || line.contains("\x1b]1337;File=") {
                out.push_str(line)
            } else {
                out.push_str(&line.replace('ำ', "ํา").replace('ຳ', "ໍາ"));
                out.push_str("\x1b[0m\x1b]8;;\x07");
            }
        }
        out.push_str("\x1b[?2026l");
        self.previous.truncate(changed);
        self.previous
            .extend(lines[changed..].iter().map(|s| s.to_string()));
        self.height = height;
        out
    }
}
#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub use device::Session;
#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub(crate) use device::{Signals, gone, watch};
#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod device {
    use super::{Event, Input, Screen, truncate};
    use std::{
        borrow::Cow,
        ffi::{c_int, c_ulong},
        fs::File,
        io::{self, Read, Write},
        os::fd::AsRawFd,
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicI32, Ordering::SeqCst},
            mpsc::{Receiver, RecvTimeoutError::Timeout},
        },
        time::{Duration, Instant},
    };

    // The workspace enables rustix fs only. Keep the native ABI boundary here.
    #[cfg(target_os = "macos")]
    type Flag = c_ulong;
    #[cfg(target_os = "linux")]
    type Flag = u32;
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Attributes {
        input: Flag,
        output: Flag,
        control: Flag,
        local: Flag,
        #[cfg(target_os = "linux")]
        line: u8,
        #[cfg(target_os = "macos")]
        chars: [u8; 20],
        #[cfg(target_os = "linux")]
        chars: [u8; 32],
        input_speed: Flag,
        output_speed: Flag,
    }
    #[cfg(target_os = "macos")]
    const _: () = assert!(size_of::<Attributes>() == 72);
    #[cfg(target_os = "linux")]
    const _: () = assert!(size_of::<Attributes>() == 60);
    unsafe extern "C" {
        fn tcflush(fd: c_int, queue: c_int) -> c_int;
        fn tcgetattr(fd: c_int, attrs: *mut std::ffi::c_void) -> c_int;
        fn tcsetattr(fd: c_int, action: c_int, attrs: *const Attributes) -> c_int;
        fn cfmakeraw(attrs: *mut Attributes);
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
        fn select(
            count: c_int,
            read: *mut [u64; 16],
            write: *mut [u64; 16],
            error: *mut [u64; 16],
            timeout: *mut [i64; 2],
        ) -> c_int;
        fn signal(number: c_int, handler: usize) -> usize;
        fn raise(number: c_int) -> c_int;
        fn sigaction(number: c_int, new: *const Action, old: *mut Action) -> c_int;
    }

    static INTERRUPTED: AtomicBool = AtomicBool::new(false);
    /// The first terminating signal, kept until the last guard closes.
    static ENDING: AtomicI32 = AtomicI32::new(0);
    /// A native sigaction, saved and put back whole with its mask and flags.
    /// Nothing reads it, so only a sufficient size and alignment matter.
    type Action = [u64; 32];
    static SAVED: Mutex<(usize, [Action; 3])> = Mutex::new((0, [[0; 32]; 3]));
    const SIGINT: c_int = 2;
    const CAUGHT: [c_int; 3] = [1, SIGINT, 15]; // SIGHUP, SIGTERM
    const DEFAULT: usize = 0;
    const IGNORED: usize = 1;

    extern "C" fn record(number: c_int) {
        if number == SIGINT {
            INTERRUPTED.store(true, SeqCst);
        } else {
            let _ = ENDING.compare_exchange(0, number, SeqCst, SeqCst);
        }
    }

    /// Record terminating signals while a raw terminal is open, so that its
    /// owner can restore it. Dispositions are process-wide and shared by every
    /// open guard. The last one to close puts the previous handlers back.
    pub(crate) struct Signals(());
    impl Signals {
        pub(crate) fn catch() -> Self {
            let mut saved = SAVED.lock().unwrap_or_else(|e| e.into_inner());
            if saved.0 == 0 {
                INTERRUPTED.store(false, SeqCst);
                ENDING.store(0, SeqCst);
                for (i, number) in CAUGHT.into_iter().enumerate() {
                    // SAFETY: 256 aligned bytes exceed every supported sigaction,
                    // and the handler only touches lock-free atomics.
                    unsafe {
                        sigaction(number, std::ptr::null(), &mut saved.1[i]);
                        // A signal ignored by the parent, as with nohup, stays ignored.
                        if signal(number, record as *const () as usize) == IGNORED {
                            signal(number, IGNORED);
                        }
                    }
                }
            }
            saved.0 += 1;
            Self(())
        }
        pub(crate) fn interrupted(&self) -> bool {
            INTERRUPTED.swap(false, SeqCst)
        }
        pub(crate) fn ending(&self) -> Option<i32> {
            Some(ENDING.load(SeqCst)).filter(|&n| n != 0)
        }
    }
    impl Drop for Signals {
        fn drop(&mut self) {
            let mut saved = SAVED.lock().unwrap_or_else(|e| e.into_inner());
            saved.0 -= 1;
            if saved.0 == 0 {
                for (number, action) in CAUGHT.into_iter().zip(&saved.1) {
                    // SAFETY: sigaction filled this in for the same number.
                    unsafe { sigaction(number, action, std::ptr::null_mut()) };
                }
            }
        }
    }

    fn check(value: c_int) -> io::Result<()> {
        if value < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    /// Errors reported once the other end of a terminal has closed.
    pub(crate) fn gone(e: &io::Error) -> bool {
        const EIO: i32 = 5;
        const ENXIO: i32 = 6;
        matches!(e.raw_os_error(), Some(EIO | ENXIO))
    }
    /// Wait until a read, or a write, would not block.
    fn ready(file: &File, write: bool, limit: Duration) -> io::Result<bool> {
        let fd = file.as_raw_fd();
        let mut set = [0u64; 16];
        *set.get_mut(fd as usize / 64)
            .ok_or(io::ErrorKind::Unsupported)? |= 1 << (fd % 64);
        let mut time = [limit.as_secs() as i64, i64::from(limit.subsec_micros())];
        let none = std::ptr::null_mut();
        let (read, write) = if write {
            (none, &raw mut set)
        } else {
            (&raw mut set, none)
        };
        // SAFETY: both targets are little-endian, so this is a 1024-bit
        // fd_set, and the second word also holds Darwin's 32-bit microseconds.
        check(unsafe { select(fd + 1, read, write, none, &mut time) })?;
        Ok(set != [0; 16])
    }
    fn attributes(file: &File) -> io::Result<Attributes> {
        let mut attrs = Attributes::default();
        // SAFETY: writable, correctly aligned termios storage.
        check(unsafe { tcgetattr(file.as_raw_fd(), std::ptr::from_mut(&mut attrs).cast()) })?;
        Ok(attrs)
    }
    /// Prepare a watch on a terminal that is about to become raw. Run it beside
    /// the owner until the sender is dropped, which must follow the restore.
    /// The owner may be blocked by a stalled reader or a slow call when a
    /// terminating signal arrives. If the terminal is not restored in time, the
    /// watch restores it and lets the signal end the process.
    pub(crate) fn watch(file: &File) -> io::Result<impl FnOnce(Receiver<()>) + Send> {
        const GRACE: Duration = Duration::from_secs(1);
        let saved = attributes(file)?;
        Ok(move |released: Receiver<()>| {
            while released.recv_timeout(GRACE / 10) == Err(Timeout) {
                let number = ENDING.load(SeqCst);
                if number == 0 {
                    continue;
                }
                if released.recv_timeout(GRACE) == Err(Timeout) {
                    let _ = reset(file, &saved);
                    if matches!(ready(file, true, Duration::ZERO), Ok(true)) {
                        let _ = (&*file).write_all(RESTORE);
                    }
                    // SAFETY: restores the default action, then takes it.
                    unsafe {
                        signal(number, DEFAULT);
                        raise(number);
                    }
                }
                return;
            }
        })
    }
    fn apply(file: &File, attrs: &Attributes) -> io::Result<()> {
        // SAFETY: live descriptor, initialized native termios. Never wait on a stalled output reader.
        const TCSANOW: c_int = 0;
        check(unsafe { tcsetattr(file.as_raw_fd(), TCSANOW, attrs) })
    }

    /// Return to the saved mode, discarding unread input. Darwin otherwise
    /// marks it for reprocessing, which changes the restored attributes.
    fn reset(file: &File, saved: &Attributes) -> io::Result<()> {
        const TCIFLUSH: c_int = if cfg!(target_os = "macos") { 1 } else { 0 };
        apply(file, saved)?;
        // SAFETY: a live descriptor and a queue selector.
        check(unsafe { tcflush(file.as_raw_fd(), TCIFLUSH) })
    }

    const RESTORE: &[u8] = b"\x1b[?2004l\x1b[?25h";
    /// The caller owns signal dispatch. Drop or finish on cancellation at a safe point.
    /// Only operates on the supplied duplex terminal. Never opens a controlling terminal.
    pub struct Session<'a> {
        file: &'a File,
        input: Input,
        heard: Instant,
        saved: Option<Attributes>,
    }
    impl<'a> Session<'a> {
        /// The ready callback runs after raw mode and paste are enabled. Errors roll both back.
        pub fn start(file: &'a File, ready: impl FnOnce() -> io::Result<()>) -> io::Result<Self> {
            let saved = attributes(file)?;
            let mut raw = saved;
            // SAFETY: writable, correctly aligned termios storage.
            unsafe { cfmakeraw(&mut raw) }
            // Signal keys must stay off, as cfmakeraw leaves them. The line
            // discipline would discard unread input on a pasted Ctrl-C, with it
            // the paste marker, and the rest would run as typed commands.
            let mut session = Self {
                file,
                input: Input::default(),
                heard: Instant::now(),
                saved: Some(saved),
            };
            apply(file, &raw)?;
            session.file.write_all(b"\x1b[?2004h")?;
            ready()?;
            Ok(session)
        }
        pub fn size(&self) -> io::Result<(usize, usize)> {
            const TIOCGWINSZ: c_ulong = if cfg!(target_os = "macos") {
                0x40087468
            } else {
                0x5413
            };
            let mut size = [0u16; 4];
            // SAFETY: winsize consists of four consecutive unsigned shorts.
            check(unsafe { ioctl(self.file.as_raw_fd(), TIOCGWINSZ, size.as_mut_ptr()) })?;
            Ok((usize::from(size[1]).max(1), usize::from(size[0]).max(1)))
        }
        pub fn read_events(&mut self) -> io::Result<Vec<Event>> {
            let mut buf = [0; 4096];
            let n = self.file.read(&mut buf)?;
            Ok(self.input.feed(&buf[..n]))
        }
        pub fn timeout(&mut self) -> Vec<Event> {
            self.input.timeout()
        }
        /// Whether nothing is waiting, no paste is open, and no byte has been
        /// read for this long since the given time.
        pub(crate) fn quiet(&self, since: Instant, long: Duration) -> io::Result<bool> {
            if self.input.paste.is_some() || self.heard.max(since).elapsed() < long {
                return Ok(false);
            }
            match ready(self.file, false, Duration::ZERO) {
                // The caller inspects recorded signals before it asks again.
                Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(false),
                waiting => waiting.map(|waiting| !waiting),
            }
        }
        /// Wait for input, resolving a lone Escape after its ambiguity timeout.
        /// None means that the terminal has gone away.
        pub(crate) fn wait(&mut self, limit: Duration) -> io::Result<Option<Vec<Event>>> {
            const ESCAPE: Duration = Duration::from_millis(10);
            let partial = self.input.pending.first() == Some(&27);
            let limit = if partial { ESCAPE } else { limit };
            match ready(self.file, false, limit) {
                Ok(true) => {}
                Ok(false) => return Ok(Some(if partial { self.timeout() } else { vec![] })),
                // The caller inspects recorded signals before it waits again.
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(Some(vec![])),
                Err(e) => return Err(e),
            }
            let mut buf = [0; 4096];
            match self.file.read(&mut buf) {
                Ok(0) => Ok(None),
                Ok(n) => {
                    self.heard = Instant::now();
                    Ok(Some(self.input.feed(&buf[..n])))
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(Some(vec![])),
                Err(e) if gone(&e) => Ok(None),
                Err(e) => Err(e),
            }
        }
        pub fn draw(&mut self, screen: &mut Screen, lines: &[&str], force: bool) -> io::Result<()> {
            let (width, height) = self.size()?;
            let resized = screen.width.replace(width).is_some_and(|old| old != width);
            let force = force || resized;
            // Rows already on screen fit. Measuring a long log again is slow.
            let clipped: Vec<_> = lines
                .iter()
                .enumerate()
                .map(|(i, &line)| match screen.previous.get(i) {
                    Some(shown) if !resized && shown == line => Cow::Borrowed(line),
                    _ => Cow::Owned(truncate(line, width, "", false)),
                })
                .collect();
            let refs: Vec<_> = clipped.iter().map(AsRef::as_ref).collect();
            self.file
                .write_all(screen.render(&refs, height, force).as_bytes())
        }
        fn restore(&mut self) -> io::Result<()> {
            if let Some(saved) = self.saved {
                let result = self.file.write_all(RESTORE);
                reset(self.file, &saved)?;
                self.saved = None;
                result?;
            }
            Ok(())
        }
        pub fn finish(mut self) -> io::Result<()> {
            self.restore()
        }
    }
    impl Drop for Session<'_> {
        fn drop(&mut self) {
            let _ = self.restore();
        }
    }
}

// Resolved builtin_themes.py role colors with theme.py xterm indices.
const THEMES: [&str; 6] = [
    "Signal Glass",
    "Black Ice",
    "Neon Oni",
    "Blood Circuit",
    "Reactor Gold",
    "Polar Ghost",
];
#[rustfmt::skip]
const PALETTE:&[(&str,[(u32,u8);6])]=&[
("accent",[(0x00f0bd,49),(0x29d6ff,45),(0xff2bd6,200),(0xff334f,203),(0xffd23f,221),(0x005bd8,26)]),
("border",[(0x268d7b,30),(0x24557a,24),(0x7c2fc4,92),(0x9c2f3c,125),(0x8d772b,100),(0x7195b8,67)]),
("borderAccent",[(0x56d8ff,81),(0x8d7dff,105),(0x37e7ff,81),(0xff7a33,209),(0xb7f34a,155),(0x008cad,31)]),
("borderMuted",[(0x234b47,237),(0x193249,236),(0x3d245c,236),(0x512b31,237),(0x4b431f,238),(0xb4c6d6,251)]),
("success",[(0x4dff9f,85),(0x4ee6a8,79),(0x43f5a7,85),(0x54d98c,78),(0x8ce04f,113),(0x087f5b,29)]),
("error",[(0xff4d6d,203),(0xff5577,204),(0xff355e,203),(0xff2948,197),(0xff5449,203),(0xc92a45,161)]),
("warning",[(0xffc857,221),(0xf0b35a,215),(0xff9f43,215),(0xff9d3d,215),(0xffc43d,221),(0x9a6700,94)]),
("muted",[(0x789b96,246),(0x7891a8,103),(0x9a7cab,103),(0xa38a8e,138),(0x9b967c,246),(0x607487,242)]),
("dim",[(0x4c6965,59),(0x4b6479,60),(0x674f73,240),(0x6f585c,59),(0x68654f,241),(0x8797a5,246)]),
("text",[(0xd8fff5,195),(0xe6f7ff,255),(0xffeaff,255),(0xf5e9e9,255),(0xf6f0d6,255),(0x172331,234)]),
("thinkingText",[(0x8ebbb3,109),(0x8faabd,109),(0xb997c3,139),(0xb79a9f,247),(0xb4ae8e,144),(0x526b7e,60)]),
("selectedBg",[(0x164a43,23),(0x193e61,237),(0x4a176b,53),(0x5b2029,236),(0x4d4419,238),(0xc9e4ff,189)]),
("userMessageBg",[(0x0d302c,235),(0x0b2942,235),(0x35113f,234),(0x3b181e,235),(0x332e16,236),(0xdceeff,255)]),
("userMessageText",[(0xe8fff9,195),(0xf1fbff,231),(0xfff0fc,255),(0xfff2f2,255),(0xfff8dc,230),(0x10263d,235)]),
("customMessageBg",[(0x102f3a,235),(0x211f47,235),(0x102f42,235),(0x3b271b,236),(0x26351a,236),(0xd9f3f5,195)]),
("customMessageText",[(0xdff8ff,195),(0xeeeaff,255),(0xe5fbff,195),(0xfff0df,255),(0xefffda,230),(0x163a43,236)]),
("customMessageLabel",[(0x56d8ff,81),(0x8d7dff,105),(0x37e7ff,81),(0xff7a33,209),(0xb7f34a,155),(0x008cad,31)]),
("toolPendingBg",[(0x2d2816,235),(0x312b1b,235),(0x432617,236),(0x45311d,236),(0x483917,237),(0xfff0c2,229)]),
("toolSuccessBg",[(0x123a2b,236),(0x11382f,235),(0x123b30,236),(0x17382a,236),(0x24391a,236),(0xd9f2e6,194)]),
("toolErrorBg",[(0x401a24,235),(0x3b1826,235),(0x4a1325,52),(0x501721,52),(0x461d1c,235),(0xffe0e5,224)]),
("toolTitle",[(0x56d8ff,81),(0x8d7dff,105),(0x37e7ff,81),(0xff7a33,209),(0xb7f34a,155),(0x008cad,31)]),
("toolOutput",[(0xd8fff5,195),(0xe6f7ff,255),(0xffeaff,255),(0xf5e9e9,255),(0xf6f0d6,255),(0x172331,234)]),
("mdHeading",[(0x00f0bd,49),(0x29d6ff,45),(0xff2bd6,200),(0xff334f,203),(0xffd23f,221),(0x005bd8,26)]),
("mdLink",[(0x64e8ff,81),(0x66e2ff,81),(0x37e7ff,81),(0xff9a62,209),(0xd9f75e,191),(0x006fa6,25)]),
("mdLinkUrl",[(0x789b96,246),(0x7891a8,103),(0x9a7cab,103),(0xa38a8e,138),(0x9b967c,246),(0x607487,242)]),
("mdCode",[(0xb9ffe8,158),(0xbcdfff,153),(0xffb5ed,219),(0xffd0bf,223),(0xffe78f,222),(0x334e68,238)]),
("mdCodeBlock",[(0xb9ffe8,158),(0xbcdfff,153),(0xffb5ed,219),(0xffd0bf,223),(0xffe78f,222),(0x334e68,238)]),
("mdCodeBlockBorder",[(0x234b47,237),(0x193249,236),(0x3d245c,236),(0x512b31,237),(0x4b431f,238),(0xb4c6d6,251)]),
("mdQuote",[(0x8ebbb3,109),(0x8faabd,109),(0xb997c3,139),(0xb79a9f,247),(0xb4ae8e,144),(0x526b7e,60)]),
("mdQuoteBorder",[(0x56d8ff,81),(0x8d7dff,105),(0x37e7ff,81),(0xff7a33,209),(0xb7f34a,155),(0x008cad,31)]),
("mdHr",[(0x234b47,237),(0x193249,236),(0x3d245c,236),(0x512b31,237),(0x4b431f,238),(0xb4c6d6,251)]),
("mdListBullet",[(0x00f0bd,49),(0x29d6ff,45),(0xff2bd6,200),(0xff334f,203),(0xffd23f,221),(0x005bd8,26)]),
("toolDiffAdded",[(0x69ffa8,85),(0x5ce5a0,79),(0x50f0a5,85),(0x68dc96,78),(0x9be35a,113),(0x087f5b,29)]),
("toolDiffRemoved",[(0xff6f8a,204),(0xff6885,204),(0xff426c,203),(0xff4962,203),(0xff645a,203),(0xc92a45,161)]),
("toolDiffContext",[(0x9cb8b3,145),(0x91a9ba,109),(0xbd9fc4,146),(0xb69fa2,248),(0xb4ae91,144),(0x526b7e,60)]),
("syntaxComment",[(0x668b84,66),(0x607a91,66),(0x80648b,96),(0x806b6f,243),(0x77745e,243),(0x718392,244)]),
("syntaxKeyword",[(0x55e8ff,81),(0x8d7dff,105),(0xb54cff,135),(0xff4059,203),(0xffd23f,221),(0x5f3dc4,62)]),
("syntaxFunction",[(0x42f5b3,85),(0x29d6ff,45),(0x37e7ff,81),(0xff7a33,209),(0xb7f34a,155),(0x005bd8,26)]),
("syntaxVariable",[(0xd8fff5,195),(0xe6f7ff,255),(0xffeaff,255),(0xf5e9e9,255),(0xf6f0d6,255),(0x172331,234)]),
("syntaxString",[(0xb8f56a,155),(0x83e6c2,115),(0x76f7bc,121),(0xd9b76c,179),(0xd7e86b,185),(0x087f5b,29)]),
("syntaxNumber",[(0xffc857,221),(0xf0b35a,215),(0xff9f43,215),(0xff9d3d,215),(0xffae42,215),(0x9a6700,94)]),
("syntaxType",[(0x8aa8ff,111),(0x6ea8ff,75),(0xff65dc,206),(0xe46773,167),(0xe6cd64,185),(0x006fa6,25)]),
("syntaxOperator",[(0xff87dc,212),(0xd088ff,177),(0x45d8ff,81),(0xff6d4d,203),(0xff8b45,209),(0xa61e4d,125)]),
("syntaxPunctuation",[(0xa6d1ca,152),(0xaac4d6,250),(0xd2b7d8,182),(0xcdb7b9,181),(0xc9c3a5,250),(0x4b6173,59)]),
("thinkingOff",[(0x405a56,239),(0x40576a,239),(0x5a4263,239),(0x60484c,239),(0x5d5945,240),(0xa3b2bf,145)]),
("thinkingMinimal",[(0x47776e,65),(0x3c6885,60),(0x743d84,96),(0x78464c,95),(0x6d6b3d,241),(0x839bad,246)]),
("thinkingLow",[(0x3c9985,66),(0x327da3,67),(0x9138a7,97),(0x984048,95),(0x7e822f,100),(0x6688a1,67)]),
("thinkingMedium",[(0x20b994,36),(0x298fbd,31),(0xb332bd,133),(0xb73a45,131),(0x909d27,106),(0x467995,66)]),
("thinkingHigh",[(0x00d9aa,43),(0x29b4df,38),(0xdc2bc9,164),(0xdc344a,167),(0xa8bb2f,142),(0x216d91,24)]),
("thinkingXhigh",[(0x56d8ff,81),(0x8d7dff,105),(0x37e7ff,81),(0xff7a33,209),(0xd7de37,185),(0x005bd8,26)]),
("bashMode",[(0xffc857,221),(0x66e2ff,81),(0xff9f43,215),(0xff9d3d,215),(0xb7f34a,155),(0x7a5200,94)]),
];
// Unicode 15.1.0 run starts from utils._cell_width and editor._is_grapheme_extender.
#[rustfmt::skip]
const CELLS: &[(u32, u8, bool)] = &[
    (0x0,0,false), (0x9,3,false), (0xa,0,false), (0x20,1,false),
    (0x7f,0,false), (0xa0,1,false), (0xad,0,false), (0xae,1,false),
    (0x300,0,true), (0x370,1,false), (0x378,0,false), (0x37a,1,false),
    (0x380,0,false), (0x384,1,false), (0x38b,0,false), (0x38c,1,false),
    (0x38d,0,false), (0x38e,1,false), (0x3a2,0,false), (0x3a3,1,false),
    (0x483,0,true), (0x48a,1,false), (0x530,0,false), (0x531,1,false),
    (0x557,0,false), (0x559,1,false), (0x58b,0,false), (0x58d,1,false),
    (0x590,0,false), (0x591,0,true), (0x5be,1,false), (0x5bf,0,true),
    (0x5c0,1,false), (0x5c1,0,true), (0x5c3,1,false), (0x5c4,0,true),
    (0x5c6,1,false), (0x5c7,0,true), (0x5c8,0,false), (0x5d0,1,false),
    (0x5eb,0,false), (0x5ef,1,false), (0x5f5,0,false), (0x606,1,false),
    (0x610,0,true), (0x61b,1,false), (0x61c,0,false), (0x61d,1,false),
    (0x64b,0,true), (0x660,1,false), (0x670,0,true), (0x671,1,false),
    (0x6d6,0,true), (0x6dd,0,false), (0x6de,1,false), (0x6df,0,true),
    (0x6e5,1,false), (0x6e7,0,true), (0x6e9,1,false), (0x6ea,0,true),
    (0x6ee,1,false), (0x70e,0,false), (0x710,1,false), (0x711,0,true),
    (0x712,1,false), (0x730,0,true), (0x74b,0,false), (0x74d,1,false),
    (0x7a6,0,true), (0x7b1,1,false), (0x7b2,0,false), (0x7c0,1,false),
    (0x7eb,0,true), (0x7f4,1,false), (0x7fb,0,false), (0x7fd,0,true),
    (0x7fe,1,false), (0x816,0,true), (0x81a,1,false), (0x81b,0,true),
    (0x824,1,false), (0x825,0,true), (0x828,1,false), (0x829,0,true),
    (0x82e,0,false), (0x830,1,false), (0x83f,0,false), (0x840,1,false),
    (0x859,0,true), (0x85c,0,false), (0x85e,1,false), (0x85f,0,false),
    (0x860,1,false), (0x86b,0,false), (0x870,1,false), (0x88f,0,false),
    (0x898,0,true), (0x8a0,1,false), (0x8ca,0,true), (0x8e2,0,false),
    (0x8e3,0,true), (0x904,1,false), (0x93a,0,true), (0x93d,1,false),
    (0x93e,0,true), (0x950,1,false), (0x951,0,true), (0x958,1,false),
    (0x962,0,true), (0x964,1,false), (0x981,0,true), (0x984,0,false),
    (0x985,1,false), (0x98d,0,false), (0x98f,1,false), (0x991,0,false),
    (0x993,1,false), (0x9a9,0,false), (0x9aa,1,false), (0x9b1,0,false),
    (0x9b2,1,false), (0x9b3,0,false), (0x9b6,1,false), (0x9ba,0,false),
    (0x9bc,0,true), (0x9bd,1,false), (0x9be,0,true), (0x9c5,0,false),
    (0x9c7,0,true), (0x9c9,0,false), (0x9cb,0,true), (0x9ce,1,false),
    (0x9cf,0,false), (0x9d7,0,true), (0x9d8,0,false), (0x9dc,1,false),
    (0x9de,0,false), (0x9df,1,false), (0x9e2,0,true), (0x9e4,0,false),
    (0x9e6,1,false), (0x9fe,0,true), (0x9ff,0,false), (0xa01,0,true),
    (0xa04,0,false), (0xa05,1,false), (0xa0b,0,false), (0xa0f,1,false),
    (0xa11,0,false), (0xa13,1,false), (0xa29,0,false), (0xa2a,1,false),
    (0xa31,0,false), (0xa32,1,false), (0xa34,0,false), (0xa35,1,false),
    (0xa37,0,false), (0xa38,1,false), (0xa3a,0,false), (0xa3c,0,true),
    (0xa3d,0,false), (0xa3e,0,true), (0xa43,0,false), (0xa47,0,true),
    (0xa49,0,false), (0xa4b,0,true), (0xa4e,0,false), (0xa51,0,true),
    (0xa52,0,false), (0xa59,1,false), (0xa5d,0,false), (0xa5e,1,false),
    (0xa5f,0,false), (0xa66,1,false), (0xa70,0,true), (0xa72,1,false),
    (0xa75,0,true), (0xa76,1,false), (0xa77,0,false), (0xa81,0,true),
    (0xa84,0,false), (0xa85,1,false), (0xa8e,0,false), (0xa8f,1,false),
    (0xa92,0,false), (0xa93,1,false), (0xaa9,0,false), (0xaaa,1,false),
    (0xab1,0,false), (0xab2,1,false), (0xab4,0,false), (0xab5,1,false),
    (0xaba,0,false), (0xabc,0,true), (0xabd,1,false), (0xabe,0,true),
    (0xac6,0,false), (0xac7,0,true), (0xaca,0,false), (0xacb,0,true),
    (0xace,0,false), (0xad0,1,false), (0xad1,0,false), (0xae0,1,false),
    (0xae2,0,true), (0xae4,0,false), (0xae6,1,false), (0xaf2,0,false),
    (0xaf9,1,false), (0xafa,0,true), (0xb00,0,false), (0xb01,0,true),
    (0xb04,0,false), (0xb05,1,false), (0xb0d,0,false), (0xb0f,1,false),
    (0xb11,0,false), (0xb13,1,false), (0xb29,0,false), (0xb2a,1,false),
    (0xb31,0,false), (0xb32,1,false), (0xb34,0,false), (0xb35,1,false),
    (0xb3a,0,false), (0xb3c,0,true), (0xb3d,1,false), (0xb3e,0,true),
    (0xb45,0,false), (0xb47,0,true), (0xb49,0,false), (0xb4b,0,true),
    (0xb4e,0,false), (0xb55,0,true), (0xb58,0,false), (0xb5c,1,false),
    (0xb5e,0,false), (0xb5f,1,false), (0xb62,0,true), (0xb64,0,false),
    (0xb66,1,false), (0xb78,0,false), (0xb82,0,true), (0xb83,1,false),
    (0xb84,0,false), (0xb85,1,false), (0xb8b,0,false), (0xb8e,1,false),
    (0xb91,0,false), (0xb92,1,false), (0xb96,0,false), (0xb99,1,false),
    (0xb9b,0,false), (0xb9c,1,false), (0xb9d,0,false), (0xb9e,1,false),
    (0xba0,0,false), (0xba3,1,false), (0xba5,0,false), (0xba8,1,false),
    (0xbab,0,false), (0xbae,1,false), (0xbba,0,false), (0xbbe,0,true),
    (0xbc3,0,false), (0xbc6,0,true), (0xbc9,0,false), (0xbca,0,true),
    (0xbce,0,false), (0xbd0,1,false), (0xbd1,0,false), (0xbd7,0,true),
    (0xbd8,0,false), (0xbe6,1,false), (0xbfb,0,false), (0xc00,0,true),
    (0xc05,1,false), (0xc0d,0,false), (0xc0e,1,false), (0xc11,0,false),
    (0xc12,1,false), (0xc29,0,false), (0xc2a,1,false), (0xc3a,0,false),
    (0xc3c,0,true), (0xc3d,1,false), (0xc3e,0,true), (0xc45,0,false),
    (0xc46,0,true), (0xc49,0,false), (0xc4a,0,true), (0xc4e,0,false),
    (0xc55,0,true), (0xc57,0,false), (0xc58,1,false), (0xc5b,0,false),
    (0xc5d,1,false), (0xc5e,0,false), (0xc60,1,false), (0xc62,0,true),
    (0xc64,0,false), (0xc66,1,false), (0xc70,0,false), (0xc77,1,false),
    (0xc81,0,true), (0xc84,1,false), (0xc8d,0,false), (0xc8e,1,false),
    (0xc91,0,false), (0xc92,1,false), (0xca9,0,false), (0xcaa,1,false),
    (0xcb4,0,false), (0xcb5,1,false), (0xcba,0,false), (0xcbc,0,true),
    (0xcbd,1,false), (0xcbe,0,true), (0xcc5,0,false), (0xcc6,0,true),
    (0xcc9,0,false), (0xcca,0,true), (0xcce,0,false), (0xcd5,0,true),
    (0xcd7,0,false), (0xcdd,1,false), (0xcdf,0,false), (0xce0,1,false),
    (0xce2,0,true), (0xce4,0,false), (0xce6,1,false), (0xcf0,0,false),
    (0xcf1,1,false), (0xcf3,0,true), (0xcf4,0,false), (0xd00,0,true),
    (0xd04,1,false), (0xd0d,0,false), (0xd0e,1,false), (0xd11,0,false),
    (0xd12,1,false), (0xd3b,0,true), (0xd3d,1,false), (0xd3e,0,true),
    (0xd45,0,false), (0xd46,0,true), (0xd49,0,false), (0xd4a,0,true),
    (0xd4e,1,false), (0xd50,0,false), (0xd54,1,false), (0xd57,0,true),
    (0xd58,1,false), (0xd62,0,true), (0xd64,0,false), (0xd66,1,false),
    (0xd80,0,false), (0xd81,0,true), (0xd84,0,false), (0xd85,1,false),
    (0xd97,0,false), (0xd9a,1,false), (0xdb2,0,false), (0xdb3,1,false),
    (0xdbc,0,false), (0xdbd,1,false), (0xdbe,0,false), (0xdc0,1,false),
    (0xdc7,0,false), (0xdca,0,true), (0xdcb,0,false), (0xdcf,0,true),
    (0xdd5,0,false), (0xdd6,0,true), (0xdd7,0,false), (0xdd8,0,true),
    (0xde0,0,false), (0xde6,1,false), (0xdf0,0,false), (0xdf2,0,true),
    (0xdf4,1,false), (0xdf5,0,false), (0xe01,1,false), (0xe31,0,true),
    (0xe32,1,false), (0xe34,0,true), (0xe3b,0,false), (0xe3f,1,false),
    (0xe47,0,true), (0xe4f,1,false), (0xe5c,0,false), (0xe81,1,false),
    (0xe83,0,false), (0xe84,1,false), (0xe85,0,false), (0xe86,1,false),
    (0xe8b,0,false), (0xe8c,1,false), (0xea4,0,false), (0xea5,1,false),
    (0xea6,0,false), (0xea7,1,false), (0xeb1,0,true), (0xeb2,1,false),
    (0xeb4,0,true), (0xebd,1,false), (0xebe,0,false), (0xec0,1,false),
    (0xec5,0,false), (0xec6,1,false), (0xec7,0,false), (0xec8,0,true),
    (0xecf,0,false), (0xed0,1,false), (0xeda,0,false), (0xedc,1,false),
    (0xee0,0,false), (0xf00,1,false), (0xf18,0,true), (0xf1a,1,false),
    (0xf35,0,true), (0xf36,1,false), (0xf37,0,true), (0xf38,1,false),
    (0xf39,0,true), (0xf3a,1,false), (0xf3e,0,true), (0xf40,1,false),
    (0xf48,0,false), (0xf49,1,false), (0xf6d,0,false), (0xf71,0,true),
    (0xf85,1,false), (0xf86,0,true), (0xf88,1,false), (0xf8d,0,true),
    (0xf98,0,false), (0xf99,0,true), (0xfbd,0,false), (0xfbe,1,false),
    (0xfc6,0,true), (0xfc7,1,false), (0xfcd,0,false), (0xfce,1,false),
    (0xfdb,0,false), (0x1000,1,false), (0x102b,0,true), (0x103f,1,false),
    (0x1056,0,true), (0x105a,1,false), (0x105e,0,true), (0x1061,1,false),
    (0x1062,0,true), (0x1065,1,false), (0x1067,0,true), (0x106e,1,false),
    (0x1071,0,true), (0x1075,1,false), (0x1082,0,true), (0x108e,1,false),
    (0x108f,0,true), (0x1090,1,false), (0x109a,0,true), (0x109e,1,false),
    (0x10c6,0,false), (0x10c7,1,false), (0x10c8,0,false), (0x10cd,1,false),
    (0x10ce,0,false), (0x10d0,1,false), (0x1100,2,false), (0x1160,1,false),
    (0x1249,0,false), (0x124a,1,false), (0x124e,0,false), (0x1250,1,false),
    (0x1257,0,false), (0x1258,1,false), (0x1259,0,false), (0x125a,1,false),
    (0x125e,0,false), (0x1260,1,false), (0x1289,0,false), (0x128a,1,false),
    (0x128e,0,false), (0x1290,1,false), (0x12b1,0,false), (0x12b2,1,false),
    (0x12b6,0,false), (0x12b8,1,false), (0x12bf,0,false), (0x12c0,1,false),
    (0x12c1,0,false), (0x12c2,1,false), (0x12c6,0,false), (0x12c8,1,false),
    (0x12d7,0,false), (0x12d8,1,false), (0x1311,0,false), (0x1312,1,false),
    (0x1316,0,false), (0x1318,1,false), (0x135b,0,false), (0x135d,0,true),
    (0x1360,1,false), (0x137d,0,false), (0x1380,1,false), (0x139a,0,false),
    (0x13a0,1,false), (0x13f6,0,false), (0x13f8,1,false), (0x13fe,0,false),
    (0x1400,1,false), (0x169d,0,false), (0x16a0,1,false), (0x16f9,0,false),
    (0x1700,1,false), (0x1712,0,true), (0x1716,0,false), (0x171f,1,false),
    (0x1732,0,true), (0x1735,1,false), (0x1737,0,false), (0x1740,1,false),
    (0x1752,0,true), (0x1754,0,false), (0x1760,1,false), (0x176d,0,false),
    (0x176e,1,false), (0x1771,0,false), (0x1772,0,true), (0x1774,0,false),
    (0x1780,1,false), (0x17b4,0,true), (0x17d4,1,false), (0x17dd,0,true),
    (0x17de,0,false), (0x17e0,1,false), (0x17ea,0,false), (0x17f0,1,false),
    (0x17fa,0,false), (0x1800,1,false), (0x180b,0,true), (0x180e,0,false),
    (0x180f,0,true), (0x1810,1,false), (0x181a,0,false), (0x1820,1,false),
    (0x1879,0,false), (0x1880,1,false), (0x1885,0,true), (0x1887,1,false),
    (0x18a9,0,true), (0x18aa,1,false), (0x18ab,0,false), (0x18b0,1,false),
    (0x18f6,0,false), (0x1900,1,false), (0x191f,0,false), (0x1920,0,true),
    (0x192c,0,false), (0x1930,0,true), (0x193c,0,false), (0x1940,1,false),
    (0x1941,0,false), (0x1944,1,false), (0x196e,0,false), (0x1970,1,false),
    (0x1975,0,false), (0x1980,1,false), (0x19ac,0,false), (0x19b0,1,false),
    (0x19ca,0,false), (0x19d0,1,false), (0x19db,0,false), (0x19de,1,false),
    (0x1a17,0,true), (0x1a1c,0,false), (0x1a1e,1,false), (0x1a55,0,true),
    (0x1a5f,0,false), (0x1a60,0,true), (0x1a7d,0,false), (0x1a7f,0,true),
    (0x1a80,1,false), (0x1a8a,0,false), (0x1a90,1,false), (0x1a9a,0,false),
    (0x1aa0,1,false), (0x1aae,0,false), (0x1ab0,0,true), (0x1acf,0,false),
    (0x1b00,0,true), (0x1b05,1,false), (0x1b34,0,true), (0x1b45,1,false),
    (0x1b4d,0,false), (0x1b50,1,false), (0x1b6b,0,true), (0x1b74,1,false),
    (0x1b7f,0,false), (0x1b80,0,true), (0x1b83,1,false), (0x1ba1,0,true),
    (0x1bae,1,false), (0x1be6,0,true), (0x1bf4,0,false), (0x1bfc,1,false),
    (0x1c24,0,true), (0x1c38,0,false), (0x1c3b,1,false), (0x1c4a,0,false),
    (0x1c4d,1,false), (0x1c89,0,false), (0x1c90,1,false), (0x1cbb,0,false),
    (0x1cbd,1,false), (0x1cc8,0,false), (0x1cd0,0,true), (0x1cd3,1,false),
    (0x1cd4,0,true), (0x1ce9,1,false), (0x1ced,0,true), (0x1cee,1,false),
    (0x1cf4,0,true), (0x1cf5,1,false), (0x1cf7,0,true), (0x1cfa,1,false),
    (0x1cfb,0,false), (0x1d00,1,false), (0x1dc0,0,true), (0x1e00,1,false),
    (0x1f16,0,false), (0x1f18,1,false), (0x1f1e,0,false), (0x1f20,1,false),
    (0x1f46,0,false), (0x1f48,1,false), (0x1f4e,0,false), (0x1f50,1,false),
    (0x1f58,0,false), (0x1f59,1,false), (0x1f5a,0,false), (0x1f5b,1,false),
    (0x1f5c,0,false), (0x1f5d,1,false), (0x1f5e,0,false), (0x1f5f,1,false),
    (0x1f7e,0,false), (0x1f80,1,false), (0x1fb5,0,false), (0x1fb6,1,false),
    (0x1fc5,0,false), (0x1fc6,1,false), (0x1fd4,0,false), (0x1fd6,1,false),
    (0x1fdc,0,false), (0x1fdd,1,false), (0x1ff0,0,false), (0x1ff2,1,false),
    (0x1ff5,0,false), (0x1ff6,1,false), (0x1fff,0,false), (0x2000,1,false),
    (0x200b,0,false), (0x2010,1,false), (0x202a,0,false), (0x202f,1,false),
    (0x2060,0,false), (0x2070,1,false), (0x2072,0,false), (0x2074,1,false),
    (0x208f,0,false), (0x2090,1,false), (0x209d,0,false), (0x20a0,1,false),
    (0x20c1,0,false), (0x20d0,0,true), (0x20f1,0,false), (0x2100,1,false),
    (0x218c,0,false), (0x2190,1,false), (0x231a,2,false), (0x231c,1,false),
    (0x2329,2,false), (0x232b,1,false), (0x23e9,2,false), (0x23ed,1,false),
    (0x23f0,2,false), (0x23f1,1,false), (0x23f3,2,false), (0x23f4,1,false),
    (0x2427,0,false), (0x2440,1,false), (0x244b,0,false), (0x2460,1,false),
    (0x25fd,2,false), (0x25ff,1,false), (0x2614,2,false), (0x2616,1,false),
    (0x2648,2,false), (0x2654,1,false), (0x267f,2,false), (0x2680,1,false),
    (0x2693,2,false), (0x2694,1,false), (0x26a1,2,false), (0x26a2,1,false),
    (0x26aa,2,false), (0x26ac,1,false), (0x26bd,2,false), (0x26bf,1,false),
    (0x26c4,2,false), (0x26c6,1,false), (0x26ce,2,false), (0x26cf,1,false),
    (0x26d4,2,false), (0x26d5,1,false), (0x26ea,2,false), (0x26eb,1,false),
    (0x26f2,2,false), (0x26f4,1,false), (0x26f5,2,false), (0x26f6,1,false),
    (0x26fa,2,false), (0x26fb,1,false), (0x26fd,2,false), (0x26fe,1,false),
    (0x2705,2,false), (0x2706,1,false), (0x270a,2,false), (0x270c,1,false),
    (0x2728,2,false), (0x2729,1,false), (0x274c,2,false), (0x274d,1,false),
    (0x274e,2,false), (0x274f,1,false), (0x2753,2,false), (0x2756,1,false),
    (0x2757,2,false), (0x2758,1,false), (0x2795,2,false), (0x2798,1,false),
    (0x27b0,2,false), (0x27b1,1,false), (0x27bf,2,false), (0x27c0,1,false),
    (0x2b1b,2,false), (0x2b1d,1,false), (0x2b50,2,false), (0x2b51,1,false),
    (0x2b55,2,false), (0x2b56,1,false), (0x2b74,0,false), (0x2b76,1,false),
    (0x2b96,0,false), (0x2b97,1,false), (0x2cef,0,true), (0x2cf2,1,false),
    (0x2cf4,0,false), (0x2cf9,1,false), (0x2d26,0,false), (0x2d27,1,false),
    (0x2d28,0,false), (0x2d2d,1,false), (0x2d2e,0,false), (0x2d30,1,false),
    (0x2d68,0,false), (0x2d6f,1,false), (0x2d71,0,false), (0x2d7f,0,true),
    (0x2d80,1,false), (0x2d97,0,false), (0x2da0,1,false), (0x2da7,0,false),
    (0x2da8,1,false), (0x2daf,0,false), (0x2db0,1,false), (0x2db7,0,false),
    (0x2db8,1,false), (0x2dbf,0,false), (0x2dc0,1,false), (0x2dc7,0,false),
    (0x2dc8,1,false), (0x2dcf,0,false), (0x2dd0,1,false), (0x2dd7,0,false),
    (0x2dd8,1,false), (0x2ddf,0,false), (0x2de0,0,true), (0x2e00,1,false),
    (0x2e5e,0,false), (0x2e80,2,false), (0x2e9a,0,false), (0x2e9b,2,false),
    (0x2ef4,0,false), (0x2f00,2,false), (0x2fd6,0,false), (0x2ff0,2,false),
    (0x302a,0,true), (0x3030,2,false), (0x303f,1,false), (0x3040,0,false),
    (0x3041,2,false), (0x3097,0,false), (0x3099,0,true), (0x309b,2,false),
    (0x3100,0,false), (0x3105,2,false), (0x3130,0,false), (0x3131,2,false),
    (0x318f,0,false), (0x3190,2,false), (0x31e4,0,false), (0x31ef,2,false),
    (0x321f,0,false), (0x3220,2,false), (0x3248,1,false), (0x3250,2,false),
    (0x4dc0,1,false), (0x4e00,2,false), (0xa48d,0,false), (0xa490,2,false),
    (0xa4c7,0,false), (0xa4d0,1,false), (0xa62c,0,false), (0xa640,1,false),
    (0xa66f,0,true), (0xa673,1,false), (0xa674,0,true), (0xa67e,1,false),
    (0xa69e,0,true), (0xa6a0,1,false), (0xa6f0,0,true), (0xa6f2,1,false),
    (0xa6f8,0,false), (0xa700,1,false), (0xa7cb,0,false), (0xa7d0,1,false),
    (0xa7d2,0,false), (0xa7d3,1,false), (0xa7d4,0,false), (0xa7d5,1,false),
    (0xa7da,0,false), (0xa7f2,1,false), (0xa802,0,true), (0xa803,1,false),
    (0xa806,0,true), (0xa807,1,false), (0xa80b,0,true), (0xa80c,1,false),
    (0xa823,0,true), (0xa828,1,false), (0xa82c,0,true), (0xa82d,0,false),
    (0xa830,1,false), (0xa83a,0,false), (0xa840,1,false), (0xa878,0,false),
    (0xa880,0,true), (0xa882,1,false), (0xa8b4,0,true), (0xa8c6,0,false),
    (0xa8ce,1,false), (0xa8da,0,false), (0xa8e0,0,true), (0xa8f2,1,false),
    (0xa8ff,0,true), (0xa900,1,false), (0xa926,0,true), (0xa92e,1,false),
    (0xa947,0,true), (0xa954,0,false), (0xa95f,1,false), (0xa960,2,false),
    (0xa97d,0,false), (0xa980,0,true), (0xa984,1,false), (0xa9b3,0,true),
    (0xa9c1,1,false), (0xa9ce,0,false), (0xa9cf,1,false), (0xa9da,0,false),
    (0xa9de,1,false), (0xa9e5,0,true), (0xa9e6,1,false), (0xa9ff,0,false),
    (0xaa00,1,false), (0xaa29,0,true), (0xaa37,0,false), (0xaa40,1,false),
    (0xaa43,0,true), (0xaa44,1,false), (0xaa4c,0,true), (0xaa4e,0,false),
    (0xaa50,1,false), (0xaa5a,0,false), (0xaa5c,1,false), (0xaa7b,0,true),
    (0xaa7e,1,false), (0xaab0,0,true), (0xaab1,1,false), (0xaab2,0,true),
    (0xaab5,1,false), (0xaab7,0,true), (0xaab9,1,false), (0xaabe,0,true),
    (0xaac0,1,false), (0xaac1,0,true), (0xaac2,1,false), (0xaac3,0,false),
    (0xaadb,1,false), (0xaaeb,0,true), (0xaaf0,1,false), (0xaaf5,0,true),
    (0xaaf7,0,false), (0xab01,1,false), (0xab07,0,false), (0xab09,1,false),
    (0xab0f,0,false), (0xab11,1,false), (0xab17,0,false), (0xab20,1,false),
    (0xab27,0,false), (0xab28,1,false), (0xab2f,0,false), (0xab30,1,false),
    (0xab6c,0,false), (0xab70,1,false), (0xabe3,0,true), (0xabeb,1,false),
    (0xabec,0,true), (0xabee,0,false), (0xabf0,1,false), (0xabfa,0,false),
    (0xac00,2,false), (0xd7a4,0,false), (0xd7b0,1,false), (0xd7c7,0,false),
    (0xd7cb,1,false), (0xd7fc,0,false), (0xf900,2,false), (0xfa6e,0,false),
    (0xfa70,2,false), (0xfada,0,false), (0xfb00,1,false), (0xfb07,0,false),
    (0xfb13,1,false), (0xfb18,0,false), (0xfb1d,1,false), (0xfb1e,0,true),
    (0xfb1f,1,false), (0xfb37,0,false), (0xfb38,1,false), (0xfb3d,0,false),
    (0xfb3e,1,false), (0xfb3f,0,false), (0xfb40,1,false), (0xfb42,0,false),
    (0xfb43,1,false), (0xfb45,0,false), (0xfb46,1,false), (0xfbc3,0,false),
    (0xfbd3,1,false), (0xfd90,0,false), (0xfd92,1,false), (0xfdc8,0,false),
    (0xfdcf,1,false), (0xfdd0,0,false), (0xfdf0,1,false), (0xfe00,0,true),
    (0xfe10,2,false), (0xfe1a,0,false), (0xfe20,0,true), (0xfe30,2,false),
    (0xfe53,0,false), (0xfe54,2,false), (0xfe67,0,false), (0xfe68,2,false),
    (0xfe6c,0,false), (0xfe70,1,false), (0xfe75,0,false), (0xfe76,1,false),
    (0xfefd,0,false), (0xff01,2,false), (0xff61,1,false), (0xffbf,0,false),
    (0xffc2,1,false), (0xffc8,0,false), (0xffca,1,false), (0xffd0,0,false),
    (0xffd2,1,false), (0xffd8,0,false), (0xffda,1,false), (0xffdd,0,false),
    (0xffe0,2,false), (0xffe7,0,false), (0xffe8,1,false), (0xffef,0,false),
    (0xfffc,1,false), (0xfffe,0,false), (0x10000,1,false), (0x1000c,0,false),
    (0x1000d,1,false), (0x10027,0,false), (0x10028,1,false), (0x1003b,0,false),
    (0x1003c,1,false), (0x1003e,0,false), (0x1003f,1,false), (0x1004e,0,false),
    (0x10050,1,false), (0x1005e,0,false), (0x10080,1,false), (0x100fb,0,false),
    (0x10100,1,false), (0x10103,0,false), (0x10107,1,false), (0x10134,0,false),
    (0x10137,1,false), (0x1018f,0,false), (0x10190,1,false), (0x1019d,0,false),
    (0x101a0,1,false), (0x101a1,0,false), (0x101d0,1,false), (0x101fd,0,true),
    (0x101fe,0,false), (0x10280,1,false), (0x1029d,0,false), (0x102a0,1,false),
    (0x102d1,0,false), (0x102e0,0,true), (0x102e1,1,false), (0x102fc,0,false),
    (0x10300,1,false), (0x10324,0,false), (0x1032d,1,false), (0x1034b,0,false),
    (0x10350,1,false), (0x10376,0,true), (0x1037b,0,false), (0x10380,1,false),
    (0x1039e,0,false), (0x1039f,1,false), (0x103c4,0,false), (0x103c8,1,false),
    (0x103d6,0,false), (0x10400,1,false), (0x1049e,0,false), (0x104a0,1,false),
    (0x104aa,0,false), (0x104b0,1,false), (0x104d4,0,false), (0x104d8,1,false),
    (0x104fc,0,false), (0x10500,1,false), (0x10528,0,false), (0x10530,1,false),
    (0x10564,0,false), (0x1056f,1,false), (0x1057b,0,false), (0x1057c,1,false),
    (0x1058b,0,false), (0x1058c,1,false), (0x10593,0,false), (0x10594,1,false),
    (0x10596,0,false), (0x10597,1,false), (0x105a2,0,false), (0x105a3,1,false),
    (0x105b2,0,false), (0x105b3,1,false), (0x105ba,0,false), (0x105bb,1,false),
    (0x105bd,0,false), (0x10600,1,false), (0x10737,0,false), (0x10740,1,false),
    (0x10756,0,false), (0x10760,1,false), (0x10768,0,false), (0x10780,1,false),
    (0x10786,0,false), (0x10787,1,false), (0x107b1,0,false), (0x107b2,1,false),
    (0x107bb,0,false), (0x10800,1,false), (0x10806,0,false), (0x10808,1,false),
    (0x10809,0,false), (0x1080a,1,false), (0x10836,0,false), (0x10837,1,false),
    (0x10839,0,false), (0x1083c,1,false), (0x1083d,0,false), (0x1083f,1,false),
    (0x10856,0,false), (0x10857,1,false), (0x1089f,0,false), (0x108a7,1,false),
    (0x108b0,0,false), (0x108e0,1,false), (0x108f3,0,false), (0x108f4,1,false),
    (0x108f6,0,false), (0x108fb,1,false), (0x1091c,0,false), (0x1091f,1,false),
    (0x1093a,0,false), (0x1093f,1,false), (0x10940,0,false), (0x10980,1,false),
    (0x109b8,0,false), (0x109bc,1,false), (0x109d0,0,false), (0x109d2,1,false),
    (0x10a01,0,true), (0x10a04,0,false), (0x10a05,0,true), (0x10a07,0,false),
    (0x10a0c,0,true), (0x10a10,1,false), (0x10a14,0,false), (0x10a15,1,false),
    (0x10a18,0,false), (0x10a19,1,false), (0x10a36,0,false), (0x10a38,0,true),
    (0x10a3b,0,false), (0x10a3f,0,true), (0x10a40,1,false), (0x10a49,0,false),
    (0x10a50,1,false), (0x10a59,0,false), (0x10a60,1,false), (0x10aa0,0,false),
    (0x10ac0,1,false), (0x10ae5,0,true), (0x10ae7,0,false), (0x10aeb,1,false),
    (0x10af7,0,false), (0x10b00,1,false), (0x10b36,0,false), (0x10b39,1,false),
    (0x10b56,0,false), (0x10b58,1,false), (0x10b73,0,false), (0x10b78,1,false),
    (0x10b92,0,false), (0x10b99,1,false), (0x10b9d,0,false), (0x10ba9,1,false),
    (0x10bb0,0,false), (0x10c00,1,false), (0x10c49,0,false), (0x10c80,1,false),
    (0x10cb3,0,false), (0x10cc0,1,false), (0x10cf3,0,false), (0x10cfa,1,false),
    (0x10d24,0,true), (0x10d28,0,false), (0x10d30,1,false), (0x10d3a,0,false),
    (0x10e60,1,false), (0x10e7f,0,false), (0x10e80,1,false), (0x10eaa,0,false),
    (0x10eab,0,true), (0x10ead,1,false), (0x10eae,0,false), (0x10eb0,1,false),
    (0x10eb2,0,false), (0x10efd,0,true), (0x10f00,1,false), (0x10f28,0,false),
    (0x10f30,1,false), (0x10f46,0,true), (0x10f51,1,false), (0x10f5a,0,false),
    (0x10f70,1,false), (0x10f82,0,true), (0x10f86,1,false), (0x10f8a,0,false),
    (0x10fb0,1,false), (0x10fcc,0,false), (0x10fe0,1,false), (0x10ff7,0,false),
    (0x11000,0,true), (0x11003,1,false), (0x11038,0,true), (0x11047,1,false),
    (0x1104e,0,false), (0x11052,1,false), (0x11070,0,true), (0x11071,1,false),
    (0x11073,0,true), (0x11075,1,false), (0x11076,0,false), (0x1107f,0,true),
    (0x11083,1,false), (0x110b0,0,true), (0x110bb,1,false), (0x110bd,0,false),
    (0x110be,1,false), (0x110c2,0,true), (0x110c3,0,false), (0x110d0,1,false),
    (0x110e9,0,false), (0x110f0,1,false), (0x110fa,0,false), (0x11100,0,true),
    (0x11103,1,false), (0x11127,0,true), (0x11135,0,false), (0x11136,1,false),
    (0x11145,0,true), (0x11147,1,false), (0x11148,0,false), (0x11150,1,false),
    (0x11173,0,true), (0x11174,1,false), (0x11177,0,false), (0x11180,0,true),
    (0x11183,1,false), (0x111b3,0,true), (0x111c1,1,false), (0x111c9,0,true),
    (0x111cd,1,false), (0x111ce,0,true), (0x111d0,1,false), (0x111e0,0,false),
    (0x111e1,1,false), (0x111f5,0,false), (0x11200,1,false), (0x11212,0,false),
    (0x11213,1,false), (0x1122c,0,true), (0x11238,1,false), (0x1123e,0,true),
    (0x1123f,1,false), (0x11241,0,true), (0x11242,0,false), (0x11280,1,false),
    (0x11287,0,false), (0x11288,1,false), (0x11289,0,false), (0x1128a,1,false),
    (0x1128e,0,false), (0x1128f,1,false), (0x1129e,0,false), (0x1129f,1,false),
    (0x112aa,0,false), (0x112b0,1,false), (0x112df,0,true), (0x112eb,0,false),
    (0x112f0,1,false), (0x112fa,0,false), (0x11300,0,true), (0x11304,0,false),
    (0x11305,1,false), (0x1130d,0,false), (0x1130f,1,false), (0x11311,0,false),
    (0x11313,1,false), (0x11329,0,false), (0x1132a,1,false), (0x11331,0,false),
    (0x11332,1,false), (0x11334,0,false), (0x11335,1,false), (0x1133a,0,false),
    (0x1133b,0,true), (0x1133d,1,false), (0x1133e,0,true), (0x11345,0,false),
    (0x11347,0,true), (0x11349,0,false), (0x1134b,0,true), (0x1134e,0,false),
    (0x11350,1,false), (0x11351,0,false), (0x11357,0,true), (0x11358,0,false),
    (0x1135d,1,false), (0x11362,0,true), (0x11364,0,false), (0x11366,0,true),
    (0x1136d,0,false), (0x11370,0,true), (0x11375,0,false), (0x11400,1,false),
    (0x11435,0,true), (0x11447,1,false), (0x1145c,0,false), (0x1145d,1,false),
    (0x1145e,0,true), (0x1145f,1,false), (0x11462,0,false), (0x11480,1,false),
    (0x114b0,0,true), (0x114c4,1,false), (0x114c8,0,false), (0x114d0,1,false),
    (0x114da,0,false), (0x11580,1,false), (0x115af,0,true), (0x115b6,0,false),
    (0x115b8,0,true), (0x115c1,1,false), (0x115dc,0,true), (0x115de,0,false),
    (0x11600,1,false), (0x11630,0,true), (0x11641,1,false), (0x11645,0,false),
    (0x11650,1,false), (0x1165a,0,false), (0x11660,1,false), (0x1166d,0,false),
    (0x11680,1,false), (0x116ab,0,true), (0x116b8,1,false), (0x116ba,0,false),
    (0x116c0,1,false), (0x116ca,0,false), (0x11700,1,false), (0x1171b,0,false),
    (0x1171d,0,true), (0x1172c,0,false), (0x11730,1,false), (0x11747,0,false),
    (0x11800,1,false), (0x1182c,0,true), (0x1183b,1,false), (0x1183c,0,false),
    (0x118a0,1,false), (0x118f3,0,false), (0x118ff,1,false), (0x11907,0,false),
    (0x11909,1,false), (0x1190a,0,false), (0x1190c,1,false), (0x11914,0,false),
    (0x11915,1,false), (0x11917,0,false), (0x11918,1,false), (0x11930,0,true),
    (0x11936,0,false), (0x11937,0,true), (0x11939,0,false), (0x1193b,0,true),
    (0x1193f,1,false), (0x11940,0,true), (0x11941,1,false), (0x11942,0,true),
    (0x11944,1,false), (0x11947,0,false), (0x11950,1,false), (0x1195a,0,false),
    (0x119a0,1,false), (0x119a8,0,false), (0x119aa,1,false), (0x119d1,0,true),
    (0x119d8,0,false), (0x119da,0,true), (0x119e1,1,false), (0x119e4,0,true),
    (0x119e5,0,false), (0x11a00,1,false), (0x11a01,0,true), (0x11a0b,1,false),
    (0x11a33,0,true), (0x11a3a,1,false), (0x11a3b,0,true), (0x11a3f,1,false),
    (0x11a47,0,true), (0x11a48,0,false), (0x11a50,1,false), (0x11a51,0,true),
    (0x11a5c,1,false), (0x11a8a,0,true), (0x11a9a,1,false), (0x11aa3,0,false),
    (0x11ab0,1,false), (0x11af9,0,false), (0x11b00,1,false), (0x11b0a,0,false),
    (0x11c00,1,false), (0x11c09,0,false), (0x11c0a,1,false), (0x11c2f,0,true),
    (0x11c37,0,false), (0x11c38,0,true), (0x11c40,1,false), (0x11c46,0,false),
    (0x11c50,1,false), (0x11c6d,0,false), (0x11c70,1,false), (0x11c90,0,false),
    (0x11c92,0,true), (0x11ca8,0,false), (0x11ca9,0,true), (0x11cb7,0,false),
    (0x11d00,1,false), (0x11d07,0,false), (0x11d08,1,false), (0x11d0a,0,false),
    (0x11d0b,1,false), (0x11d31,0,true), (0x11d37,0,false), (0x11d3a,0,true),
    (0x11d3b,0,false), (0x11d3c,0,true), (0x11d3e,0,false), (0x11d3f,0,true),
    (0x11d46,1,false), (0x11d47,0,true), (0x11d48,0,false), (0x11d50,1,false),
    (0x11d5a,0,false), (0x11d60,1,false), (0x11d66,0,false), (0x11d67,1,false),
    (0x11d69,0,false), (0x11d6a,1,false), (0x11d8a,0,true), (0x11d8f,0,false),
    (0x11d90,0,true), (0x11d92,0,false), (0x11d93,0,true), (0x11d98,1,false),
    (0x11d99,0,false), (0x11da0,1,false), (0x11daa,0,false), (0x11ee0,1,false),
    (0x11ef3,0,true), (0x11ef7,1,false), (0x11ef9,0,false), (0x11f00,0,true),
    (0x11f02,1,false), (0x11f03,0,true), (0x11f04,1,false), (0x11f11,0,false),
    (0x11f12,1,false), (0x11f34,0,true), (0x11f3b,0,false), (0x11f3e,0,true),
    (0x11f43,1,false), (0x11f5a,0,false), (0x11fb0,1,false), (0x11fb1,0,false),
    (0x11fc0,1,false), (0x11ff2,0,false), (0x11fff,1,false), (0x1239a,0,false),
    (0x12400,1,false), (0x1246f,0,false), (0x12470,1,false), (0x12475,0,false),
    (0x12480,1,false), (0x12544,0,false), (0x12f90,1,false), (0x12ff3,0,false),
    (0x13000,1,false), (0x13430,0,false), (0x13440,0,true), (0x13441,1,false),
    (0x13447,0,true), (0x13456,0,false), (0x14400,1,false), (0x14647,0,false),
    (0x16800,1,false), (0x16a39,0,false), (0x16a40,1,false), (0x16a5f,0,false),
    (0x16a60,1,false), (0x16a6a,0,false), (0x16a6e,1,false), (0x16abf,0,false),
    (0x16ac0,1,false), (0x16aca,0,false), (0x16ad0,1,false), (0x16aee,0,false),
    (0x16af0,0,true), (0x16af5,1,false), (0x16af6,0,false), (0x16b00,1,false),
    (0x16b30,0,true), (0x16b37,1,false), (0x16b46,0,false), (0x16b50,1,false),
    (0x16b5a,0,false), (0x16b5b,1,false), (0x16b62,0,false), (0x16b63,1,false),
    (0x16b78,0,false), (0x16b7d,1,false), (0x16b90,0,false), (0x16e40,1,false),
    (0x16e9b,0,false), (0x16f00,1,false), (0x16f4b,0,false), (0x16f4f,0,true),
    (0x16f50,1,false), (0x16f51,0,true), (0x16f88,0,false), (0x16f8f,0,true),
    (0x16f93,1,false), (0x16fa0,0,false), (0x16fe0,2,false), (0x16fe4,0,true),
    (0x16fe5,0,false), (0x16ff0,0,true), (0x16ff2,0,false), (0x17000,2,false),
    (0x187f8,0,false), (0x18800,2,false), (0x18cd6,0,false), (0x18d00,2,false),
    (0x18d09,0,false), (0x1aff0,2,false), (0x1aff4,0,false), (0x1aff5,2,false),
    (0x1affc,0,false), (0x1affd,2,false), (0x1afff,0,false), (0x1b000,2,false),
    (0x1b123,0,false), (0x1b132,2,false), (0x1b133,0,false), (0x1b150,2,false),
    (0x1b153,0,false), (0x1b155,2,false), (0x1b156,0,false), (0x1b164,2,false),
    (0x1b168,0,false), (0x1b170,2,false), (0x1b2fc,0,false), (0x1bc00,1,false),
    (0x1bc6b,0,false), (0x1bc70,1,false), (0x1bc7d,0,false), (0x1bc80,1,false),
    (0x1bc89,0,false), (0x1bc90,1,false), (0x1bc9a,0,false), (0x1bc9c,1,false),
    (0x1bc9d,0,true), (0x1bc9f,1,false), (0x1bca0,0,false), (0x1cf00,0,true),
    (0x1cf2e,0,false), (0x1cf30,0,true), (0x1cf47,0,false), (0x1cf50,1,false),
    (0x1cfc4,0,false), (0x1d000,1,false), (0x1d0f6,0,false), (0x1d100,1,false),
    (0x1d127,0,false), (0x1d129,1,false), (0x1d165,0,true), (0x1d16a,1,false),
    (0x1d16d,0,true), (0x1d173,0,false), (0x1d17b,0,true), (0x1d183,1,false),
    (0x1d185,0,true), (0x1d18c,1,false), (0x1d1aa,0,true), (0x1d1ae,1,false),
    (0x1d1eb,0,false), (0x1d200,1,false), (0x1d242,0,true), (0x1d245,1,false),
    (0x1d246,0,false), (0x1d2c0,1,false), (0x1d2d4,0,false), (0x1d2e0,1,false),
    (0x1d2f4,0,false), (0x1d300,1,false), (0x1d357,0,false), (0x1d360,1,false),
    (0x1d379,0,false), (0x1d400,1,false), (0x1d455,0,false), (0x1d456,1,false),
    (0x1d49d,0,false), (0x1d49e,1,false), (0x1d4a0,0,false), (0x1d4a2,1,false),
    (0x1d4a3,0,false), (0x1d4a5,1,false), (0x1d4a7,0,false), (0x1d4a9,1,false),
    (0x1d4ad,0,false), (0x1d4ae,1,false), (0x1d4ba,0,false), (0x1d4bb,1,false),
    (0x1d4bc,0,false), (0x1d4bd,1,false), (0x1d4c4,0,false), (0x1d4c5,1,false),
    (0x1d506,0,false), (0x1d507,1,false), (0x1d50b,0,false), (0x1d50d,1,false),
    (0x1d515,0,false), (0x1d516,1,false), (0x1d51d,0,false), (0x1d51e,1,false),
    (0x1d53a,0,false), (0x1d53b,1,false), (0x1d53f,0,false), (0x1d540,1,false),
    (0x1d545,0,false), (0x1d546,1,false), (0x1d547,0,false), (0x1d54a,1,false),
    (0x1d551,0,false), (0x1d552,1,false), (0x1d6a6,0,false), (0x1d6a8,1,false),
    (0x1d7cc,0,false), (0x1d7ce,1,false), (0x1da00,0,true), (0x1da37,1,false),
    (0x1da3b,0,true), (0x1da6d,1,false), (0x1da75,0,true), (0x1da76,1,false),
    (0x1da84,0,true), (0x1da85,1,false), (0x1da8c,0,false), (0x1da9b,0,true),
    (0x1daa0,0,false), (0x1daa1,0,true), (0x1dab0,0,false), (0x1df00,1,false),
    (0x1df1f,0,false), (0x1df25,1,false), (0x1df2b,0,false), (0x1e000,0,true),
    (0x1e007,0,false), (0x1e008,0,true), (0x1e019,0,false), (0x1e01b,0,true),
    (0x1e022,0,false), (0x1e023,0,true), (0x1e025,0,false), (0x1e026,0,true),
    (0x1e02b,0,false), (0x1e030,1,false), (0x1e06e,0,false), (0x1e08f,0,true),
    (0x1e090,0,false), (0x1e100,1,false), (0x1e12d,0,false), (0x1e130,0,true),
    (0x1e137,1,false), (0x1e13e,0,false), (0x1e140,1,false), (0x1e14a,0,false),
    (0x1e14e,1,false), (0x1e150,0,false), (0x1e290,1,false), (0x1e2ae,0,true),
    (0x1e2af,0,false), (0x1e2c0,1,false), (0x1e2ec,0,true), (0x1e2f0,1,false),
    (0x1e2fa,0,false), (0x1e2ff,1,false), (0x1e300,0,false), (0x1e4d0,1,false),
    (0x1e4ec,0,true), (0x1e4f0,1,false), (0x1e4fa,0,false), (0x1e7e0,1,false),
    (0x1e7e7,0,false), (0x1e7e8,1,false), (0x1e7ec,0,false), (0x1e7ed,1,false),
    (0x1e7ef,0,false), (0x1e7f0,1,false), (0x1e7ff,0,false), (0x1e800,1,false),
    (0x1e8c5,0,false), (0x1e8c7,1,false), (0x1e8d0,0,true), (0x1e8d7,0,false),
    (0x1e900,1,false), (0x1e944,0,true), (0x1e94b,1,false), (0x1e94c,0,false),
    (0x1e950,1,false), (0x1e95a,0,false), (0x1e95e,1,false), (0x1e960,0,false),
    (0x1ec71,1,false), (0x1ecb5,0,false), (0x1ed01,1,false), (0x1ed3e,0,false),
    (0x1ee00,1,false), (0x1ee04,0,false), (0x1ee05,1,false), (0x1ee20,0,false),
    (0x1ee21,1,false), (0x1ee23,0,false), (0x1ee24,1,false), (0x1ee25,0,false),
    (0x1ee27,1,false), (0x1ee28,0,false), (0x1ee29,1,false), (0x1ee33,0,false),
    (0x1ee34,1,false), (0x1ee38,0,false), (0x1ee39,1,false), (0x1ee3a,0,false),
    (0x1ee3b,1,false), (0x1ee3c,0,false), (0x1ee42,1,false), (0x1ee43,0,false),
    (0x1ee47,1,false), (0x1ee48,0,false), (0x1ee49,1,false), (0x1ee4a,0,false),
    (0x1ee4b,1,false), (0x1ee4c,0,false), (0x1ee4d,1,false), (0x1ee50,0,false),
    (0x1ee51,1,false), (0x1ee53,0,false), (0x1ee54,1,false), (0x1ee55,0,false),
    (0x1ee57,1,false), (0x1ee58,0,false), (0x1ee59,1,false), (0x1ee5a,0,false),
    (0x1ee5b,1,false), (0x1ee5c,0,false), (0x1ee5d,1,false), (0x1ee5e,0,false),
    (0x1ee5f,1,false), (0x1ee60,0,false), (0x1ee61,1,false), (0x1ee63,0,false),
    (0x1ee64,1,false), (0x1ee65,0,false), (0x1ee67,1,false), (0x1ee6b,0,false),
    (0x1ee6c,1,false), (0x1ee73,0,false), (0x1ee74,1,false), (0x1ee78,0,false),
    (0x1ee79,1,false), (0x1ee7d,0,false), (0x1ee7e,1,false), (0x1ee7f,0,false),
    (0x1ee80,1,false), (0x1ee8a,0,false), (0x1ee8b,1,false), (0x1ee9c,0,false),
    (0x1eea1,1,false), (0x1eea4,0,false), (0x1eea5,1,false), (0x1eeaa,0,false),
    (0x1eeab,1,false), (0x1eebc,0,false), (0x1eef0,1,false), (0x1eef2,0,false),
    (0x1f000,2,false), (0x1f02c,0,false), (0x1f030,2,false), (0x1f094,0,false),
    (0x1f0a0,2,false), (0x1f0af,0,false), (0x1f0b1,2,false), (0x1f0c0,0,false),
    (0x1f0c1,2,false), (0x1f0d0,0,false), (0x1f0d1,2,false), (0x1f0f6,0,false),
    (0x1f100,2,false), (0x1f1ae,0,false), (0x1f1e6,2,false), (0x1f203,0,false),
    (0x1f210,2,false), (0x1f23c,0,false), (0x1f240,2,false), (0x1f249,0,false),
    (0x1f250,2,false), (0x1f252,0,false), (0x1f260,2,false), (0x1f266,0,false),
    (0x1f300,2,false), (0x1f3fb,2,true), (0x1f400,2,false), (0x1f6d8,0,false),
    (0x1f6dc,2,false), (0x1f6ed,0,false), (0x1f6f0,2,false), (0x1f6fd,0,false),
    (0x1f700,2,false), (0x1f777,0,false), (0x1f77b,2,false), (0x1f7da,0,false),
    (0x1f7e0,2,false), (0x1f7ec,0,false), (0x1f7f0,2,false), (0x1f7f1,0,false),
    (0x1f800,2,false), (0x1f80c,0,false), (0x1f810,2,false), (0x1f848,0,false),
    (0x1f850,2,false), (0x1f85a,0,false), (0x1f860,2,false), (0x1f888,0,false),
    (0x1f890,2,false), (0x1f8ae,0,false), (0x1f8b0,2,false), (0x1f8b2,0,false),
    (0x1f900,2,false), (0x1fa54,0,false), (0x1fa60,2,false), (0x1fa6e,0,false),
    (0x1fa70,2,false), (0x1fa7d,0,false), (0x1fa80,2,false), (0x1fa89,0,false),
    (0x1fa90,2,false), (0x1fabe,0,false), (0x1fabf,2,false), (0x1fac6,0,false),
    (0x1face,2,false), (0x1fadc,0,false), (0x1fae0,2,false), (0x1fae9,0,false),
    (0x1faf0,2,false), (0x1faf9,0,false), (0x1fb00,1,false), (0x1fb93,0,false),
    (0x1fb94,1,false), (0x1fbcb,0,false), (0x1fbf0,1,false), (0x1fbfa,0,false),
    (0x20000,2,false), (0x2a6e0,0,false), (0x2a700,2,false), (0x2b73a,0,false),
    (0x2b740,2,false), (0x2b81e,0,false), (0x2b820,2,false), (0x2cea2,0,false),
    (0x2ceb0,2,false), (0x2ebe1,0,false), (0x2ebf0,2,false), (0x2ee5e,0,false),
    (0x2f800,2,false), (0x2fa1e,0,false), (0x30000,2,false), (0x3134b,0,false),
    (0x31350,2,false), (0x323b0,0,false), (0xe0100,0,true), (0xe01f0,0,false),
];
