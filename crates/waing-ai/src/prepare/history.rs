//! Make stored history valid for one target before any wire conversion.
//! Signatures and native IDs survive only where the same model produced them.
use super::{Error, Protocol::*, Target};
use crate::{
    Message,
    media::{Image, ScreenedBlock, TOOL_OUTPUT_FRAME_FALLBACK, screen_tool_blocks, tool_text_fits},
};
use crate::{protocol::canonical, providers::normalize as provider_id, stream::identifier};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

const NO_USER_IMAGE: &str = "(image omitted: model does not support images)";
const BAD_IMAGE: &str = "(image omitted: invalid image data)";
const NO_TOOL_IMAGE: &str = "(tool image omitted: model does not support images)";

pub(super) enum Block {
    Text {
        text: String,
        signature: Option<String>,
    },
    Thinking {
        text: String,
        signature: Option<String>,
        redacted: bool,
    },
    Image {
        mime: String,
        data: String,
    },
    Call {
        id: String,
        name: String,
        args: Value,
        signature: Option<String>,
    },
}
pub(super) enum Entry {
    Prompt(String),
    User(Vec<Block>),
    Assistant(Vec<Block>),
    Result {
        id: String,
        name: String,
        error: bool,
        blocks: Vec<Block>,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum Origin {
    Same,
    /// Another model behind the same provider and API.
    Sibling,
    Foreign,
    /// Nothing was recorded, so neither signatures nor a foreign ID are proven.
    Unknown,
}
fn origin(m: &Message, t: &Target) -> Origin {
    let field = |k: &str| m.fields.get(k).and_then(Value::as_str);
    let (provider, api, model) = (field("provider"), field("api"), field("model"));
    if provider.is_none() && api.is_none() && model.is_none() {
        Origin::Unknown
    } else if provider.map(provider_id).as_ref() != Some(&t.provider)
        || api.map(canonical) != Some(t.protocol.api())
    {
        Origin::Foreign
    } else if model != Some(&t.model) {
        Origin::Sibling
    } else {
        Origin::Same
    }
}

fn required(v: &Value) -> Result<&str, Error> {
    v.as_str().filter(|s| identifier(s)).ok_or(Error::Invalid)
}

// Match the reference's short_hash over UTF-16 code units, including overflow.
pub(super) fn short_hash(raw: &str) -> String {
    fn digits(mut n: u32) -> String {
        let mut d = Vec::new();
        loop {
            d.push(char::from_digit(n % 36, 36).unwrap());
            n /= 36;
            if n == 0 {
                return d.into_iter().rev().collect();
            }
        }
    }
    let (mut a, mut b) = (0xdeadbeefu32, 0x41c6ce57u32);
    for unit in raw.encode_utf16() {
        a = (a ^ unit as u32).wrapping_mul(2654435761);
        b = (b ^ unit as u32).wrapping_mul(1597334677);
    }
    let mix = |x: u32, y: u32| {
        (x ^ (x >> 16)).wrapping_mul(2246822507) ^ (y ^ (y >> 13)).wrapping_mul(3266489909)
    };
    a = mix(a, b);
    b = mix(b, a);
    digits(b) + &digits(a)
}

fn clean(raw: &str, limit: usize) -> String {
    raw.chars()
        .take(limit)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Mistral accepts nine alphanumerics. Distinct IDs must not collapse into one.
#[derive(Default)]
struct MistralIds {
    assigned: HashMap<String, String>,
    owners: HashSet<String>,
}
impl MistralIds {
    fn get(&mut self, raw: &str) -> String {
        if let Some(id) = self.assigned.get(raw) {
            return id.clone();
        }
        let bare: String = raw.chars().filter(char::is_ascii_alphanumeric).collect();
        let seed = if bare.is_empty() { raw } else { &bare };
        let mut attempt = 0;
        let id = loop {
            let candidate = match attempt {
                0 if bare.len() == 9 => bare.clone(),
                0 => short_hash(seed).chars().take(9).collect(),
                n => short_hash(&format!("{seed}:{n}")).chars().take(9).collect(),
            };
            if self.owners.insert(candidate.clone()) {
                break candidate;
            }
            attempt += 1;
        };
        self.assigned.insert(raw.into(), id.clone());
        id
    }
}

fn responses_id(raw: &str, t: &Target, from: Origin) -> String {
    let part = |s: &str| clean(s, 64).trim_end_matches('_').to_owned();
    let paired = from == Origin::Unknown
        || matches!(
            t.provider.as_str(),
            "openai" | "openai-codex" | "opencode" | "opencode-go"
        );
    let Some((call, item)) = raw.split_once('|').filter(|_| paired) else {
        return part(raw);
    };
    // The reference sends no item ID for a sibling model's call.
    if from == Origin::Sibling || item.is_empty() {
        return part(call);
    }
    let mut item = if from == Origin::Foreign {
        part(&format!("fc_{}", short_hash(item)))
    } else {
        part(item)
    };
    if !item.starts_with("fc_") {
        item = part(&format!("fc_{item}"));
    }
    format!("{}|{item}", part(call))
}

fn call_id(raw: &str, t: &Target, from: Origin, mistral: &mut MistralIds) -> String {
    if from == Origin::Same {
        // Bedrock slices even native IDs. Do this before distinct() so a
        // shared prefix cannot merge two calls or misdirect their results.
        if t.protocol == Bedrock {
            return raw.chars().take(64).collect();
        }
        return raw.into();
    }
    match t.protocol {
        Mistral => mistral.get(raw),
        Responses | Azure | Codex => responses_id(raw, t, from),
        Anthropic | Bedrock => clean(raw, 64),
        Google | Vertex if t.google_ids() => clean(raw, 64),
        Google | Vertex => raw.into(),
        Chat => match raw.split_once('|') {
            Some((call, _)) => clean(call, 40),
            None if t.provider == "openai" => raw.chars().take(40).collect(),
            None => raw.into(),
        },
    }
}

/// Shortening can merge two different calls. Give the later one a hashed ID.
fn distinct(id: String, raw: &str, t: &Target, calls: &[Pending]) -> String {
    let wire = |id: &str| match t.protocol {
        // Only the part before the separator names the call on the wire.
        Responses | Azure | Codex => id.split('|').next().unwrap_or_default().to_owned(),
        _ => id.to_owned(),
    };
    let free = |id: &str| !id.is_empty() && calls.iter().all(|c| wire(&c.id) != id);
    let call = wire(&id);
    if free(&call) {
        return id;
    }
    let limit = if t.protocol == Chat { 40 } else { 64 };
    let mut attempt = 0;
    loop {
        let hash = short_hash(&format!("{raw}:{attempt}"));
        let stem = if call.is_empty() { "call" } else { &call };
        let stem: String = stem.chars().take(limit - hash.len() - 1).collect();
        let renamed = format!("{stem}_{hash}");
        if free(&renamed) {
            return format!("{renamed}{}", &id[call.len()..]);
        }
        attempt += 1;
    }
}

fn blocks(m: &Message) -> Result<&[Value], Error> {
    match m.fields.get("content") {
        Some(Value::Array(a)) => Ok(a),
        Some(Value::String(_)) => Ok(&[]),
        _ => Err(Error::Invalid),
    }
}
fn text(b: &Value) -> Result<String, Error> {
    b["text"].as_str().map(Into::into).ok_or(Error::Unsupported)
}
fn plain(text: impl Into<String>) -> Block {
    Block::Text {
        text: text.into(),
        signature: None,
    }
}

fn user_input(m: &Message, t: &Target) -> Result<Vec<Block>, Error> {
    let blocks = blocks(m)?.iter().map(|block| {
        if block["type"] != "image" {
            ScreenedBlock::Plain(block)
        } else if let Some(image) = Image::parse(block, usize::MAX) {
            ScreenedBlock::Image(image)
        } else {
            ScreenedBlock::OmittedImage
        }
    });
    project_input(blocks, t, NO_USER_IMAGE)
}

fn tool_input(m: &Message, t: &Target) -> Result<Vec<Block>, Error> {
    if let Some(Value::String(text)) = m.fields.get("content") {
        return Ok(vec![plain(if tool_text_fits(text) {
            text.as_str()
        } else {
            TOOL_OUTPUT_FRAME_FALLBACK
        })]);
    }
    let Some(screened) = screen_tool_blocks(blocks(m)?) else {
        return Ok(vec![plain(TOOL_OUTPUT_FRAME_FALLBACK)]);
    };
    project_input(screened, t, NO_TOOL_IMAGE)
}

/// Adjacent omitted images share one placeholder. Keep the rest of a result
/// usable when its image cannot be sent to a model.
fn project_input<'a>(
    blocks: impl IntoIterator<Item = ScreenedBlock<'a>>,
    t: &Target,
    placeholder: &str,
) -> Result<Vec<Block>, Error> {
    let note = if t.images { BAD_IMAGE } else { placeholder };
    let mut out = vec![];
    let mut omitted = false;
    for block in blocks {
        match block {
            ScreenedBlock::Plain(block) if block["type"] == "text" => {
                let text = text(block)?;
                omitted = text == note;
                out.push(plain(text));
            }
            ScreenedBlock::Image(image) if t.images => {
                omitted = false;
                out.push(Block::Image {
                    mime: image.mime().into(),
                    data: image.payload().into(),
                });
            }
            ScreenedBlock::Image(_) | ScreenedBlock::OmittedImage => {
                if !std::mem::replace(&mut omitted, true) {
                    out.push(plain(note));
                }
            }
            ScreenedBlock::Plain(_) => return Err(Error::Unsupported),
        }
    }
    Ok(out)
}

struct Pending {
    raw: String,
    id: String,
    name: String,
}
fn assistant(
    m: &Message,
    t: &Target,
    ids: &mut MistralIds,
) -> Result<(Vec<Block>, Vec<Pending>), Error> {
    let from = origin(m, t);
    let same = from == Origin::Same;
    let signed = |b: &Value, k: &str| {
        b[k].as_str()
            .filter(|s| same && !s.is_empty())
            .map(String::from)
    };
    let mut out = vec![];
    let mut calls: Vec<Pending> = vec![];
    if let Some(Value::String(s)) = m.fields.get("content") {
        out.push(Block::Text {
            text: s.clone(),
            signature: None,
        });
    }
    for b in blocks(m)? {
        match b["type"].as_str() {
            Some("text") => out.push(Block::Text {
                text: text(b)?,
                signature: signed(b, "text_signature"),
            }),
            Some("thinking") => {
                let text = b["thinking"].as_str().ok_or(Error::Invalid)?.to_owned();
                let signature = signed(b, "thinking_signature");
                let redacted = b["redacted"] == true;
                // Reasoning is private to its verified author. Never downgrade
                // a foreign or unattributed block to visible text.
                if same && (redacted || signature.is_some() || !text.trim().is_empty()) {
                    out.push(Block::Thinking {
                        text,
                        signature,
                        redacted,
                    });
                }
            }
            Some("toolCall") => {
                let raw = required(&b["id"])?;
                let name = required(&b["name"])?;
                if !b["arguments"].is_object() {
                    return Err(Error::Invalid);
                }
                // IDs identify calls inside one exchange. A settled ID may recur,
                // because providers and older sessions number calls per turn.
                if calls.iter().any(|c| c.raw == raw) {
                    return Err(Error::Invalid);
                }
                let id = distinct(call_id(raw, t, from, ids), raw, t, &calls);
                calls.push(Pending {
                    raw: raw.into(),
                    id: id.clone(),
                    name: name.into(),
                });
                out.push(Block::Call {
                    id,
                    name: name.into(),
                    args: b["arguments"].clone(),
                    signature: signed(b, "thought_signature"),
                });
            }
            _ => return Err(Error::Unsupported),
        }
    }
    Ok((out, calls))
}

/// Failed assistant turns are dropped with the prompt they left unanswered, as the
/// reference does. A compaction summary is not a prompt: the app made it, and it
/// holds everything before the cut, so it is never dropped (A33). A call with no
/// stored result gets an explicit error result, never a resend.
pub(super) fn normalize(messages: &[Message], t: &Target) -> Result<(String, Vec<Entry>), Error> {
    fn settle(out: &mut Vec<Entry>, pending: &mut Vec<Pending>) {
        out.extend(pending.drain(..).map(|c| Entry::Result {
            id: c.id,
            name: c.name,
            error: true,
            blocks: vec![Block::Text {
                text: "No result provided".into(),
                signature: None,
            }],
        }));
    }
    let mut system = String::new();
    let mut out = vec![];
    let mut pending = vec![];
    let mut ids = MistralIds::default();
    // Entries before this index are never dropped as unanswered.
    let mut kept = 0;
    for (index, m) in messages.iter().enumerate() {
        match m.role.as_str() {
            "system" if index == 0 => system = m.text(),
            "user" => {
                settle(&mut out, &mut pending);
                out.push(match m.fields.get("content") {
                    Some(Value::String(s)) => Entry::Prompt(s.clone()),
                    _ => Entry::User(user_input(m, t)?),
                });
                // The engine sends a compaction summary as user text that begins
                // with its fixed prefix (`compaction::provider_history`).
                if m.text().starts_with(super::SUMMARY_PREFIX) {
                    kept = out.len();
                }
            }
            "assistant" => {
                settle(&mut out, &mut pending);
                if m.fields
                    .get("stop_reason")
                    .is_some_and(|s| s == "error" || s == "aborted")
                {
                    while out.len() > kept
                        && matches!(out.last(), Some(Entry::User(_) | Entry::Prompt(_)))
                    {
                        out.pop();
                    }
                    continue;
                }
                let (blocks, calls) = assistant(m, t, &mut ids)?;
                pending = calls;
                if !blocks.is_empty() {
                    out.push(Entry::Assistant(blocks));
                }
                // Even a reply omitted in full settled its own prompt. A
                // later abort may only discard prompts after this boundary.
                kept = out.len();
            }
            "toolResult" => {
                let raw = required(m.fields.get("tool_call_id").ok_or(Error::Invalid)?)?;
                let index = pending
                    .iter()
                    .position(|c| c.raw == raw)
                    .ok_or(Error::Invalid)?;
                let call = pending.remove(index);
                if m.fields.get("tool_name").is_some_and(|v| v != &call.name) {
                    return Err(Error::Invalid);
                }
                out.push(Entry::Result {
                    id: call.id,
                    name: call.name,
                    error: m.fields.get("is_error").is_some_and(|v| v == true),
                    blocks: tool_input(m, t)?,
                });
            }
            _ => return Err(Error::Invalid),
        }
    }
    settle(&mut out, &mut pending);
    Ok((system, out))
}
