use crate::contracts::Message;
pub struct Policy {
    pub window: u64,
    pub output: u64,
    pub threshold: f64,
    pub summary_ratio: f64,
    pub summarizer: u64,
    pub summary_output: u64,
}
pub struct Budget {
    pub trigger: u64,
    pub tail: u64,
    pub summary_max: u64,
    pub effective: u64,
    pub soft_ceiling: u64,
    pub ratio: f64,
    pub reason: &'static str,
}
impl Policy {
    pub fn new(window: u64) -> Self {
        Self {
            window,
            output: 0,
            threshold: 0.50,
            summary_ratio: 0.20,
            summarizer: 0,
            summary_output: 0,
        }
    }
    pub fn budget(&self) -> Option<Budget> {
        if self.window == 0 {
            return None;
        }
        let effective = if self.output >= self.window {
            self.window
        } else {
            self.window - self.output
        };
        let mut ratio = self.threshold.clamp(0.1, 0.95);
        let mut reason = "configured_threshold";
        if self.window < 512000 && ratio < 0.75 {
            ratio = 0.75;
            reason = "small_context_floor"
        }
        let mut trigger = ((effective as f64 * ratio) as u64).max(64000);
        if trigger >= effective {
            trigger = ((effective as f64 * 0.85) as u64).min(effective - 1).max(1);
            reason = "small_window_fallback"
        }
        let summary_max = ((self.window as f64 * 0.05) as u64).clamp(1, 10000);
        if self.summarizer > 0 {
            let output = if self.summary_output == 0 {
                summary_max
            } else {
                self.summary_output
            };
            let cap = self
                .summarizer
                .saturating_sub(output)
                .saturating_sub(4096)
                .max(1);
            if cap < trigger {
                trigger = cap;
                reason = "auxiliary_model_capacity"
            }
        }
        let tail = ((trigger as f64 * self.summary_ratio.clamp(0.1, 0.8)) as u64).max(1);
        Some(Budget {
            trigger,
            tail,
            summary_max,
            effective,
            soft_ceiling: (tail as f64 * 1.5) as u64,
            ratio,
            reason,
        })
    }
}
pub fn should_compress(n: u64, threshold: u64, cooldown: bool, ineffective: u32) -> bool {
    n >= threshold && !cooldown && ineffective < 2
}
use serde_json::Value;
use waing_ai::projection::json_chars;
pub use waing_ai::projection::{estimate, projected_tokens};
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    User,
    /// A summary or non-turn user delimits a turn without anchoring the tail.
    SyntheticUser,
    Calls,
    Result,
    Answer,
    Summary,
    Other,
}
pub fn align(rows: &[(Kind, usize)], index: usize) -> usize {
    if index >= rows.len() {
        return index;
    }
    let mut i = index;
    while i > 0 && rows[i - 1].0 == Kind::Result {
        i -= 1
    }
    if i > 0 && rows[i - 1].0 == Kind::Calls {
        i - 1
    } else {
        index
    }
}
/// Rows carry the precomputed tail token cost. Answer denotes a stopped assistant with text.
pub fn tail_start(
    rows: &[(Kind, usize)],
    head: usize,
    budget: usize,
    protect: usize,
    deep: bool,
    anchors: bool,
) -> usize {
    let total = rows.len();
    if head >= total {
        return total;
    }
    let budget = if deep { (budget / 4).max(1024) } else { budget };
    let available = total - head - 1;
    let floor = if deep { 3 } else { protect.clamp(3, 8) };
    let min = if available > 1 {
        floor.min(available.saturating_sub(2).max(3)).min(available)
    } else {
        0
    };
    let mut sum = 0;
    let mut i = total;
    for j in (head..total).rev() {
        let cost = rows[j].1;
        if sum + cost > budget + budget / 2 && total - j >= min {
            break;
        }
        sum += cost;
        i = j
    }
    if i <= head && sum > 0 {
        sum = 0;
        for j in (head..total).rev() {
            i = j;
            sum += rows[j].1;
            if sum > budget && total - j >= min {
                break;
            }
        }
    }
    i = i.min(total - min);
    if i <= head {
        i = (total - min).max(head + 1)
    }
    i = align(rows, i);
    if anchors {
        if let Some(j) = (head..total).rev().find(|&j| rows[j].0 == Kind::User)
            && j < i
        {
            // `_find_turn_end` (`compressor.py:1043-1049`): the first
            // protected turn ends at the next message Python holds as a user
            // message. That includes synthetic rows excluded from the anchor
            // search above, and a summary unless the caller says otherwise.
            i = if j == head {
                (j + 1..total)
                    .find(|&k| {
                        matches!(rows[k].0, Kind::User | Kind::SyntheticUser | Kind::Summary)
                    })
                    .unwrap_or(total)
            } else {
                j
            };
        }
        if let Some(j) = (head..total).rev().find(|&j| rows[j].0 == Kind::Answer)
            && j < i
        {
            i = align(rows, j);
        }
    }
    i.clamp(head + 1, total)
}
// The provider messages in waing/ai/overflow.py have fixed delimiters around
// numeric fields. Check the units too: e.g. a limit on retries is unrelated.
fn digits(text: &str, grouped: bool) -> Option<(&str, &str)> {
    let rest = text.trim_start_matches(|c: char| decimal(c).is_some() || grouped && c == ',');
    (rest.len() < text.len()).then(|| (&text[..text.len() - rest.len()], rest))
}
/// The zero of every run of decimal digits (Unicode category Nd, Unicode
/// 15.1 as in the reference interpreter). Python's `\d` matches all of them
/// and `int()` reads them, so `maximum prompt length is １２３` is a number.
const ZEROS: [u32; 68] = [
    0x30, 0x660, 0x6F0, 0x7C0, 0x966, 0x9E6, 0xA66, 0xAE6, 0xB66, 0xBE6, 0xC66, 0xCE6, 0xD66,
    0xDE6, 0xE50, 0xED0, 0xF20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80, 0x1A90,
    0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0, 0xFF10,
    0x104A0, 0x10D30, 0x11066, 0x110F0, 0x11136, 0x111D0, 0x112F0, 0x11450, 0x114D0, 0x11650,
    0x116C0, 0x11730, 0x118E0, 0x11950, 0x11C50, 0x11D50, 0x11DA0, 0x11F50, 0x16A60, 0x16AC0,
    0x16B50, 0x1D7CE, 0x1D7D8, 0x1D7E2, 0x1D7EC, 0x1D7F6, 0x1E140, 0x1E2F0, 0x1E4F0, 0x1E950,
    0x1FBF0,
];
/// The value of a decimal digit of any script.
fn decimal(c: char) -> Option<u64> {
    let c = c as u32;
    let zero = ZEROS[ZEROS.partition_point(|zero| *zero <= c).checked_sub(1)?];
    (c - zero < 10).then_some(u64::from(c - zero))
}
/// Whitespace as Python's `\s` and `str.strip` see it: the Unicode property,
/// and the four separators U+001C to U+001F.
pub(crate) fn space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn numbered_overflow(t: &str) -> bool {
    let number_between = |prefix: &str, grouped: bool, suffix: &str| {
        t.split(prefix)
            .skip(1)
            .any(|s| digits(s, grouped).is_some_and(|(_, rest)| rest.starts_with(suffix)))
    };
    number_between("maximum prompt length is ", false, "")
        || number_between("exceeds the limit of ", false, "")
        || number_between("maximum context length is ", false, " tokens")
        || number_between(
            "too large for model with ",
            false,
            " maximum context length",
        )
        || number_between("exceeds maximum allowed input length of ", true, " token")
        || number_between(
            "exceeds the maximum allowed input length of ",
            true,
            " token",
        )
        || t.split("input (").skip(1).any(|s| {
            digits(s, false)
                .and_then(|(_, rest)| rest.strip_prefix(" tokens) is longer than the model"))
                .and_then(|s| s.strip_prefix("'s ").or_else(|| s.strip_prefix("s ")))
                .and_then(|s| s.strip_prefix("context length ("))
                .and_then(|s| digits(s, false))
                .is_some_and(|(_, rest)| rest.starts_with(" tokens)"))
        })
}

/// The output tokens a provider says are still free, read from an error that
/// rejects the requested output size (`waing/ai/overflow.py:53-124`). `None`
/// for every other error, a real context overflow included.
///
/// Each form is read at the first place it fits. A count that is not positive
/// moves on to the next form.
pub fn available_output(text: &str) -> Option<u64> {
    let t = text.to_lowercase();
    let t = t.as_str();
    let bounded = t.contains("maximum context length");
    if !(t.contains("max_tokens")
        && (t.contains("available_tokens") || t.contains("available tokens"))
        || t.contains("in the output") && bounded
        || bounded && t.contains("requested") && t.contains("output tokens"))
    {
        return None;
    }
    // A colon or whitespace, at least one, then the count.
    fn separated(s: &str) -> Option<Option<u64>> {
        let rest = s.trim_start_matches(|c: char| c == ':' || space(c));
        if rest.len() == s.len() {
            return None;
        }
        Some(count(rest)?.0)
    }
    let named = [
        first(t, "available_tokens", separated),
        first(t, "available", |s| {
            separated(spaced(s)?.strip_prefix("tokens")?)
        }),
        first(t, "=", |s| {
            let (n, rest) = count(skip(s))?;
            skip(rest).is_empty().then_some(n)
        }),
    ];
    if let Some(n) = named.into_iter().flatten().flatten().next() {
        return Some(n);
    }
    let room = |limit: u64, used: u64| limit.checked_sub(used).filter(|n| *n >= 1);
    let limit = first(t, "maximum context length is ", |s| Some(count(s)?.0));
    let parts = first(t, "(", |s| {
        let (text, rest) = count(s)?;
        let (tools, rest) = count(skip(spaced(rest)?.strip_prefix("of text input,")?))?;
        let (_, rest) = count(skip(spaced(rest)?.strip_prefix("of tool input,")?))?;
        spaced(rest)?
            .starts_with("in the output)")
            .then_some((text, tools))
    });
    if let (Some(limit), Some((text, tools))) = (limit, parts)
        && let (Some(limit), Some(text), Some(tools)) = (limit, text, tools)
    {
        return room(limit, text.saturating_add(tools));
    }
    let limit = first(t, "maximum context length is ", |s| {
        let (n, rest) = count(s)?;
        skip(rest).starts_with("token").then_some(n)
    });
    let prompt = first(t, "prompt contains ", |s| {
        let (n, rest) = count(s)?;
        skip(rest).starts_with("character").then_some(n)
    });
    if let (Some(Some(limit)), Some(Some(chars))) = (limit, prompt) {
        return room(limit, chars.saturating_add(2) / 3);
    }
    None
}
/// The first place after `marker` where `read` fits, as a regular expression
/// search finds it.
fn first<T>(t: &str, marker: &str, read: impl Fn(&str) -> Option<T>) -> Option<T> {
    t.match_indices(marker)
        .find_map(|(i, _)| read(&t[i + marker.len()..]))
}
/// A run of digits and commas, as a positive count or `None` when it is not
/// one (`_parse_positive_int`), and the text after it. Commas alone are no
/// number; a number too long for 64 bits is the largest one.
fn count(s: &str) -> Option<(Option<u64>, &str)> {
    let (number, rest) = digits(s, true)?;
    let n = number
        .chars()
        .filter_map(decimal)
        .fold(None, |n: Option<u64>, digit| {
            Some(n.unwrap_or(0).saturating_mul(10).saturating_add(digit))
        });
    Some((n.filter(|n| *n >= 1), rest))
}
/// The text after any leading whitespace.
fn skip(s: &str) -> &str {
    s.trim_start_matches(space)
}
/// At least one whitespace character, removed.
fn spaced(s: &str) -> Option<&str> {
    let rest = skip(s);
    (rest.len() < s.len()).then_some(rest)
}

/// Lower case as `re.I` matches ASCII letters: besides the letter's own two
/// cases, dotless and dotted i are an `i`, long s is an `s` and the Kelvin
/// sign is a `k`.
fn fold(text: &str) -> String {
    text.chars()
        .flat_map(|c| match c {
            '\u{131}' | '\u{130}' => 'i'.to_lowercase(),
            '\u{17f}' => 's'.to_lowercase(),
            c => c.to_lowercase(),
        })
        .collect()
}

/// `is_context_overflow` (`waing/ai/overflow.py:41-50`): an error that
/// leaves a usable output size is an output-cap error, not an overflow; one
/// that names no positive size is judged by the texts below.
pub fn is_overflow(text: &str) -> bool {
    let t = fold(text.trim_matches(space));
    // `(?:unsupported|unknown) parameter.*max_tokens`: on one line.
    let refused_parameter = |line: &str| {
        ["unsupported parameter", "unknown parameter"]
            .iter()
            .filter_map(|marker| line.split_once(marker))
            .any(|(_, rest)| rest.contains("max_tokens"))
    };
    // The output size is read from the text as it came: Python lower-cases
    // there with `str.lower`, which does not fold as `re.I` does.
    if available_output(text).is_some()
        || t.starts_with("throttling error:")
        || t.starts_with("service unavailable:")
        || t.contains("rate limit")
        || t.contains("too many requests")
        || t.split('\n').any(refused_parameter)
    {
        return false;
    }
    let no_body = t
        .strip_prefix("400")
        .or_else(|| t.strip_prefix("413"))
        .is_some_and(|rest| {
            let rest = skip(rest);
            skip(rest.strip_prefix("status code").unwrap_or(rest)).starts_with("(no body)")
        });
    no_body
        || numbered_overflow(&t)
        || t.lines().any(|line| {
            line.split_once("input token count")
                .is_some_and(|(_, rest)| rest.contains("exceeds the maximum"))
        })
        || [
            "prompt is too long",
            "request_too_large",
            "input is too long for requested model",
            "exceeds the context window",
            "exceeds maximum context length",
            "exceeds the maximum context length",
            "exceeds models maximum context length",
            "exceeds the models maximum context length",
            "exceeds model's maximum context length",
            "exceeds the model's maximum context length",
            "reduce the length of the messages",
            "exceeds the available context size",
            "greater than the context length",
            "context window exceeds limit",
            "exceeded model token limit",
            "model_context_window_exceeded",
            "prompt too long; exceeded max context length",
            "prompt too long; exceeded context length",
            "context_length_exceeded",
            "context length exceeded",
            "context_length exceeded",
            "context length_exceeded",
            "too many tokens",
            "token limit exceeded",
        ]
        .iter()
        .any(|s| t.contains(s))
}
pub struct Estimate {
    pub usage: usize,
    pub messages: usize,
    pub tools: usize,
    pub system: usize,
    pub usage_index: Option<usize>,
}
impl Estimate {
    pub fn total(&self) -> usize {
        self.messages
            .saturating_add(self.tools)
            .saturating_add(self.system)
    }
}
/// An observed prompt already includes the system prompt and the then-visible tools.
pub fn measure(system: &str, messages: &[Message], tools: &[Value]) -> Estimate {
    let mut latest = f64::NEG_INFINITY;
    let mut usage = 0;
    let mut usage_index = None;
    for (i, m) in messages.iter().enumerate() {
        let time = m
            .fields
            .get("timestamp")
            .and_then(Value::as_f64)
            .unwrap_or_default();
        if m.role == "assistant"
            && time >= latest
            && !matches!(
                m.fields.get("stop_reason").and_then(Value::as_str),
                Some("aborted" | "error")
            )
        {
            let tokens = m.fields.get("usage").map_or(0, |v| {
                ["input", "cache_read", "cache_write"]
                    .into_iter()
                    .map(|key| v[key].as_u64().unwrap_or_default() as usize)
                    .fold(0usize, usize::saturating_add)
            });
            if tokens > 0 {
                usage = tokens;
                usage_index = Some(i)
            }
        }
        latest = latest.max(time)
    }
    let trailing = &messages[usage_index.map_or(0, |i| i + 1)..];
    let names: std::collections::HashSet<_> = trailing
        .iter()
        .filter(|m| m.role == "toolResult")
        .filter_map(|m| m.fields.get("added_tool_names")?.as_array())
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let visible: Vec<_> = tools
        .iter()
        .filter(|t| usage_index.is_none() || t["name"].as_str().is_some_and(|n| names.contains(n)))
        .collect();
    let tool_cost = if visible.is_empty() {
        0
    } else {
        json_chars(&serde_json::json!(visible)).div_ceil(4)
    };
    Estimate {
        usage,
        messages: usage.saturating_add(trailing.iter().map(estimate).sum::<usize>()),
        tools: tool_cost,
        system: if usage_index.is_some() {
            0
        } else {
            system.chars().count().div_ceil(4)
        },
        usage_index,
    }
}
#[derive(Debug)]
pub struct Image {
    pub mime: String,
    pub data: Option<Vec<u8>>,
    pub url: Option<String>,
    pub revised: Option<String>,
}
/// Strict standard alphabet, with decoded bytes bounded independently for each image.
fn decode_image(text: &str, limit: usize) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::new();
    let mut bits = 0u16;
    let mut remaining = 0;
    for c in text.trim_end_matches('=').bytes() {
        let digit = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err("response"),
        };
        bits = (bits << 6) | digit as u16;
        remaining += 6;
        if remaining >= 8 {
            remaining -= 8;
            if out.len() == limit {
                return Err("response_too_large");
            }
            out.push((bits >> remaining) as u8)
        }
    }
    let pad = text.len() - text.trim_end_matches('=').len();
    if !matches!((remaining, pad), (0, 0) | (2, 1) | (4, 2)) {
        return Err("response");
    }
    Ok(out)
}
pub fn parse_images(v: &Value, limit: usize) -> Result<Vec<Image>, &'static str> {
    let message = &v["choices"][0]["message"];
    let revised = message["content"].as_str().map(str::to_owned);
    let items = message["images"]
        .as_array()
        .or_else(|| v["data"].as_array());
    let mut images = Vec::new();
    for item in items.into_iter().flatten() {
        let url = item.get("image_url").unwrap_or(&item["url"]);
        let url = url.as_str().or_else(|| url["url"].as_str());
        let (mime, data, url) = if let Some(raw) = item["b64_json"].as_str() {
            ("image/png", Some(decode_image(raw, limit)?), None)
        } else if let Some(url) = url {
            if let Some(raw) = url.strip_prefix("data:") {
                let (mime, encoded) = raw.split_once(";base64,").ok_or("response")?;
                if !mime.strip_prefix("image/").is_some_and(|s| {
                    !s.is_empty()
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b".+-".contains(&c))
                }) || encoded.is_empty()
                {
                    return Err("response");
                }
                (mime, Some(decode_image(encoded, limit)?), None)
            } else if url.starts_with("https://") || url.starts_with("http://") {
                let path = url.split('?').next().unwrap_or_default().to_lowercase();
                let mime = match path.rsplit('.').next().unwrap_or_default() {
                    "jpg" | "jpeg" => "image/jpeg",
                    "gif" => "image/gif",
                    "webp" => "image/webp",
                    "svg" => "image/svg+xml",
                    "avif" => "image/avif",
                    _ => "image/png",
                };
                (mime, None, Some(url.to_owned()))
            } else {
                continue;
            }
        } else {
            continue;
        };
        images.push(Image {
            mime: mime.into(),
            data,
            url,
            revised: revised.clone(),
        });
    }
    Ok(images)
}
/// Use the raw rows for the durable suffix even if tool results were pruned for summarization.
pub fn boundary<'a>(
    rows: &[(Kind, usize)],
    ids: &[&'a str],
    budget: usize,
    protect: usize,
    deep: bool,
) -> (usize, &'a str) {
    let n = tail_start(rows, 0, budget, protect, deep, true);
    (n, ids.get(n).copied().unwrap_or(""))
}
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',')
        }
        out.push(c)
    }
    out
}
pub fn feedback<T: PartialEq>(before: &[T], after: &[T], old: u64, new: u64) -> Value {
    let noop = before == after;
    let headline = if noop {
        format!("No changes from compression: {} messages", before.len())
    } else {
        format!("Compressed: {} → {} messages", before.len(), after.len())
    };
    let mut line = format!("Approx request size: ~{}", grouped(old));
    if noop && old == new {
        line.push_str(" tokens (unchanged)")
    } else {
        line.push_str(&format!(" → ~{} tokens", grouped(new)))
    }
    let note=(after.len()<before.len()&&new>old).then_some("Note: fewer messages can still raise this estimate when compression rewrites the transcript into denser summaries.");
    serde_json::json!({"noop":noop,"headline":headline,"token_line":line,"note":note})
}
/// Decision state only. The owner calls compressed after successful summary publication.
pub struct Timing {
    threshold: u64,
    limit: u32,
    attempts: u32,
    last_rough: u64,
    last_real: u64,
    fit: u64,
    /// `awaiting_real_usage_after_compression`: preflight waits for real usage.
    waiting: bool,
    /// `_verify_compaction_cleared_threshold`: the next real usage says
    /// whether the last compaction was enough.
    verify: bool,
    ineffective: u32,
}
impl Timing {
    /// Usage and compression feedback belong to the previous context
    /// window. The overflow allowance still belongs to this turn.
    pub fn recalibrate(&mut self, threshold: u64) {
        *self = Self {
            attempts: self.attempts,
            ..Self::new(threshold, self.limit)
        };
    }

    pub fn new(threshold: u64, limit: u32) -> Self {
        Self {
            threshold,
            limit,
            attempts: 0,
            last_rough: 0,
            last_real: 0,
            fit: 0,
            waiting: false,
            verify: false,
            ineffective: 0,
        }
    }
    /// `_mark_compressed` (`timing.py:204-209`).
    pub fn compressed(&mut self, rough: u64) {
        self.last_rough = rough;
        self.waiting = true;
        self.verify = true
    }
    /// The answer after a compaction was a provider error, which does not
    /// show that the compacted request fit: preflight may compact again. The
    /// next real usage still judges the compaction (`app.py:888-892`).
    pub fn failed(&mut self) {
        self.waiting = false
    }
    /// A compaction ran and no provider has reported real usage since.
    /// `should_compress` on an estimate, with no wait for real usage
    /// (`timing.py:446`).
    pub fn due(&self, n: u64, cooldown: bool) -> bool {
        should_compress(n, self.threshold, cooldown, self.ineffective)
    }
    pub fn awaiting(&self) -> bool {
        self.waiting
    }
    /// A compaction found nothing between the summary and the kept tail
    /// (`compressor.py:1823-1827`).
    pub fn strike(&mut self) {
        self.ineffective = self.ineffective.saturating_add(1)
    }
    pub fn strikes(&self) -> u32 {
        self.ineffective
    }
    pub fn preflight(&mut self, n: u64, cooldown: bool) -> bool {
        if self.waiting || n < self.threshold || cooldown {
            return false;
        }
        let baseline = if self.fit > 0 {
            self.fit
        } else {
            self.last_rough
        };
        if self.last_real > 0
            && self.last_real < self.threshold
            && baseline > 0
            && n.saturating_sub(baseline) <= (self.threshold / 20).max(4096)
        {
            self.fit = baseline.max(n);
            return false;
        }
        should_compress(n, self.threshold, cooldown, self.ineffective)
    }
    pub fn response(&mut self, n: i64, cooldown: bool) -> bool {
        let n = n.max(0) as u64;
        if n > 0 {
            self.last_real = n;
            if n < self.threshold {
                if self.waiting && self.last_rough > 0 {
                    self.fit = self.last_rough
                }
                self.ineffective = 0
            } else {
                self.fit = 0;
                if self.verify {
                    self.ineffective = self.ineffective.saturating_add(1)
                }
            }
        }
        self.verify = false;
        self.waiting = false;
        should_compress(n, self.threshold, cooldown, self.ineffective)
    }
    pub fn try_overflow(&mut self) -> bool {
        if self.attempts >= self.limit {
            return false;
        }
        self.attempts += 1;
        true
    }
    pub fn reset_overflow(&mut self) {
        self.attempts = 0
    }
}
