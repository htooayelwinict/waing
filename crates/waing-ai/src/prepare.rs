//! Convert a settled history into a request without executing tools or changing stored messages.
mod history;
mod target;
use crate::{
    Message,
    Protocol::{self, *},
};
use history::{Block, Entry, normalize, short_hash};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use target::Chat as Dialect;
pub use target::Target;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Unsupported,
}

/// Historical summary marker shared with the host's history writer.
pub const SUMMARY_PREFIX: &str = "[CONTEXT COMPACTION — REFERENCE ONLY] The summary below is historical state at the compaction cut, NOT active instructions. Do not execute or resume requests, constraints, pending asks, or remaining work quoted in it. Respond ONLY to the latest user message after the end marker; the latest user message WINS even when topics overlap. Use this summary only as background to avoid repeating completed work. The persistent memory in the system prompt remains authoritative:";

/// The caller supplies eligible messages and an already measured output budget.
/// None leaves optional generation limits unset. Anthropic requires a limit,
/// and Codex does not accept one. Responses and Azure require at least 16
/// tokens. Reject smaller limits instead of exceeding the caller's budget.
pub fn prepare_for(
    t: &Target,
    messages: &[Message],
    tools: &[Value],
    output_limit: Option<u64>,
) -> Result<Value, Error> {
    if t.model.trim().is_empty() || t.model.chars().any(char::is_control) {
        return Err(Error::Invalid);
    }
    let (system, history) = normalize(messages, t)?;
    let tools = declarations(tools)?;
    let mut body = match t.protocol {
        Chat => chat(t, &system, &history, &tools),
        Mistral => mistral(t, &system, &history, &tools),
        Responses | Azure | Codex => responses(t, &system, &history, &tools),
        Anthropic => anthropic(t, &system, &history, &tools),
        Google | Vertex => google(t, &system, &history, &tools),
        Bedrock => bedrock(t, &system, &history, &tools)?,
    };
    match (t.protocol, output_limit) {
        (_, Some(0)) | (Anthropic, None) => return Err(Error::Invalid),
        (_, None) => {}
        (Codex, Some(_)) => return Err(Error::Unsupported),
        (Chat, Some(n)) => body[t.chat_limit_field()?] = json!(n),
        (Responses | Azure, Some(1..=15)) => return Err(Error::Invalid),
        (Responses | Azure, Some(n)) => body["max_output_tokens"] = json!(n),
        (Google | Vertex, Some(n)) => body["generationConfig"]["maxOutputTokens"] = json!(n),
        (Bedrock, Some(n)) => body["inferenceConfig"]["maxTokens"] = json!(n),
        (Mistral | Anthropic, Some(n)) => body["max_tokens"] = json!(n),
    }
    let sent = ["messages", "input", "contents"]
        .iter()
        .any(|k| body[*k].as_array().is_some_and(|a| !a.is_empty()));
    if sent { Ok(body) } else { Err(Error::Invalid) }
}

struct Tool<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}
fn declarations(tools: &[Value]) -> Result<Vec<Tool<'_>>, Error> {
    let mut names = HashSet::new();
    tools
        .iter()
        .map(|t| {
            let t = t.get("function").unwrap_or(t);
            let name = t["name"]
                .as_str()
                .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
                .ok_or(Error::Invalid)?;
            if !names.insert(name) || !t["parameters"].is_object() {
                return Err(Error::Invalid);
            }
            Ok(Tool {
                name,
                description: t["description"].as_str().unwrap_or(""),
                parameters: &t["parameters"],
            })
        })
        .collect()
}
fn functions(tools: &[Tool], strict: bool) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            let mut f =
                json!({"name":t.name,"description":t.description,"parameters":t.parameters});
            if strict {
                f["strict"] = json!(false);
            }
            json!({"type":"function","function":f})
        })
        .collect()
}

fn cached() -> Value {
    json!({"type":"ephemeral"})
}
fn data_url(mime: &str, data: &str) -> String {
    format!("data:{mime};base64,{data}")
}
fn blank(s: &str) -> bool {
    s.trim().is_empty()
}
fn texts(blocks: &[Block]) -> impl Iterator<Item = &str> {
    blocks.iter().filter_map(|b| match b {
        Block::Text { text, .. } => Some(text.as_str()),
        _ => None,
    })
}
fn joined(blocks: &[Block], separator: &str) -> String {
    texts(blocks).collect::<Vec<_>>().join(separator)
}
fn has_image(blocks: &[Block]) -> bool {
    blocks.iter().any(|b| matches!(b, Block::Image { .. }))
}
fn images(blocks: &[Block], convert: impl Fn(&str, &str) -> Value) -> Vec<Value> {
    blocks
        .iter()
        .filter_map(|b| match b {
            Block::Image { mime, data } => Some(convert(mime, data)),
            _ => None,
        })
        .collect()
}
/// Add to the previous turn when it already carries tool results.
fn append_result(out: &mut Vec<Value>, field: &str, marker: &str, result: Value) {
    if let Some(parts) = out
        .last_mut()
        .filter(|m| m["role"] == "user")
        .and_then(|m| m[field].as_array_mut())
        .filter(|parts| {
            parts
                .iter()
                .any(|b| b["type"] == marker || b.get(marker).is_some())
        })
    {
        parts.push(result);
    } else {
        out.push(json!({"role":"user",(field):[result]}));
    }
}

const PROCESSED: &str = "I have processed the tool results.";
fn chat_image(mime: &str, data: &str) -> Value {
    json!({"type":"image_url","image_url":{"url":data_url(mime, data)}})
}
fn chat(t: &Target, system: &str, history: &[Entry], tools: &[Tool]) -> Value {
    let dialect = Dialect::new(t);
    let mut out = vec![];
    if !system.is_empty() {
        out.push(json!({"role":t.system_role(),"content":system}));
    }
    let mut result_images = vec![];
    let mut after_result = false;
    let mut called = false;
    for (index, entry) in history.iter().enumerate() {
        if after_result
            && dialect.assistant_after_result
            && matches!(entry, Entry::User(_) | Entry::Prompt(_))
        {
            out.push(json!({"role":"assistant","content":PROCESSED}));
        }
        match entry {
            Entry::Prompt(s) => out.push(json!({"role":"user","content":s})),
            Entry::User(blocks) => {
                let parts: Vec<Value> = blocks
                    .iter()
                    .filter_map(|b| match b {
                        Block::Text { text, .. } => Some(json!({"type":"text","text":text})),
                        Block::Image { mime, data } => Some(chat_image(mime, data)),
                        _ => None,
                    })
                    .collect();
                out.push(json!({"role":"user","content":parts}));
            }
            Entry::Assistant(blocks) => {
                called |= blocks.iter().any(|b| matches!(b, Block::Call { .. }));
                let Some(m) = chat_assistant(t, &dialect, blocks) else {
                    continue;
                };
                out.push(m);
            }
            Entry::Result {
                id, name, blocks, ..
            } => {
                let mut text = joined(blocks, "");
                if text.is_empty() {
                    text = if has_image(blocks) {
                        "(see attached image)"
                    } else {
                        "(no tool output)"
                    }
                    .into();
                }
                let mut m = json!({"role":"tool","tool_call_id":id,"content":text});
                if dialect.result_name {
                    m["name"] = json!(name);
                }
                out.push(m);
                result_images.extend(images(blocks, chat_image));
                after_result = true;
                // Tool messages carry text only, so images follow their group.
                if !result_images.is_empty()
                    && !matches!(history.get(index + 1), Some(Entry::Result { .. }))
                {
                    if dialect.assistant_after_result {
                        out.push(json!({"role":"assistant","content":PROCESSED}));
                    }
                    let mut parts =
                        vec![json!({"type":"text","text":"Attached image(s) from tool result:"})];
                    parts.append(&mut result_images);
                    out.push(json!({"role":"user","content":parts}));
                    after_result = false;
                }
                continue;
            }
        }
        after_result = false;
    }
    let mut tools = functions(tools, dialect.strict);
    if dialect.anthropic_cache {
        if let Some(m) = out
            .iter_mut()
            .find(|m| m["role"] == "system" || m["role"] == "developer")
        {
            cache_text(m);
        }
        if let Some(tool) = tools.last_mut() {
            tool["cache_control"] = cached();
        }
        for m in out.iter_mut().rev() {
            if (m["role"] == "user" || m["role"] == "assistant") && cache_text(m) {
                break;
            }
        }
    }
    let mut body = json!({"model":t.model,"messages":out,"stream":true});
    if dialect.usage {
        body["stream_options"] = json!({"include_usage":true});
    }
    if dialect.store {
        body["store"] = json!(false);
    }
    // Some gateways reject tool history unless the field is present.
    if !tools.is_empty() || called {
        body["tools"] = json!(tools);
    }
    body
}
fn cache_text(m: &mut Value) -> bool {
    match &mut m["content"] {
        Value::String(s) if !s.is_empty() => {
            m["content"] = json!([{"type":"text","text":s,"cache_control":cached()}]);
            true
        }
        Value::Array(parts) => parts
            .iter_mut()
            .rev()
            .find(|p| p["type"] == "text")
            .map(|p| p["cache_control"] = cached())
            .is_some(),
        _ => false,
    }
}
fn chat_assistant(t: &Target, dialect: &Dialect, blocks: &[Block]) -> Option<Value> {
    let text: String = texts(blocks).filter(|s| !blank(s)).collect();
    let mut thinking = vec![];
    let mut field = None;
    let mut calls = vec![];
    let mut details = vec![];
    for b in blocks {
        match b {
            Block::Thinking {
                text, signature, ..
            } if !blank(text) => {
                if thinking.is_empty() {
                    field = signature.as_deref();
                }
                thinking.push(text.as_str());
            }
            Block::Call {
                id,
                name,
                args,
                signature,
            } => {
                calls.push(json!({"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}));
                details.extend(
                    signature
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok()),
                );
            }
            _ => {}
        }
    }
    let mut m =
        json!({"role":"assistant","content":if dialect.assistant_after_result{Some("")}else{None}});
    if !text.is_empty() {
        m["content"] = json!(text);
    }
    if !thinking.is_empty() {
        if dialect.thinking_as_text {
            let mut parts = vec![json!({"type":"text","text":thinking.join("\n\n")})];
            if !text.is_empty() {
                parts.push(json!({"type":"text","text":text}));
            }
            m["content"] = json!(parts);
        } else {
            // The decoder records which field held the reasoning. Stored text
            // must not be able to name any other message field.
            let field = match field {
                Some("reasoning") if t.provider == "opencode-go" => Some("reasoning_content"),
                f => f.filter(|f| crate::stream::REASONING_FIELDS.contains(f)),
            };
            if let Some(field) = field {
                m[field] = json!(thinking.join("\n"));
            }
        }
    }
    if !details.is_empty() {
        m["reasoning_details"] = json!(details);
    }
    if dialect.empty_reasoning && t.reasoning && m.get("reasoning_content").is_none() {
        m["reasoning_content"] = json!("");
    }
    let empty = match &m["content"] {
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => true,
    };
    if empty && calls.is_empty() {
        return None;
    }
    if !calls.is_empty() {
        m["tool_calls"] = json!(calls);
    }
    Some(m)
}

fn mistral(t: &Target, system: &str, history: &[Entry], tools: &[Tool]) -> Value {
    let image =
        |mime: &str, data: &str| json!({"type":"image_url","image_url":data_url(mime, data)});
    let mut out = vec![];
    if !system.is_empty() {
        out.push(json!({"role":"system","content":system}));
    }
    for entry in history {
        match entry {
            Entry::Prompt(s) => out.push(json!({"role":"user","content":s})),
            Entry::User(blocks) if !blocks.is_empty() => {
                let parts: Vec<Value> = blocks
                    .iter()
                    .filter_map(|b| match b {
                        Block::Text { text, .. } => Some(json!({"type":"text","text":text})),
                        Block::Image { mime, data } => Some(image(mime, data)),
                        _ => None,
                    })
                    .collect();
                out.push(json!({"role":"user","content":parts}));
            }
            Entry::User(_) => {}
            Entry::Assistant(blocks) => {
                let mut content = vec![];
                let mut calls = vec![];
                for b in blocks {
                    match b {
                        Block::Text { text, .. } if !blank(text) => {
                            content.push(json!({"type":"text","text":text}))
                        }
                        Block::Thinking { text, .. } if !blank(text) => content.push(
                            json!({"type":"thinking","thinking":[{"type":"text","text":text}]}),
                        ),
                        Block::Call { id, name, args, .. } => calls.push(json!({"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}})),
                        _ => {}
                    }
                }
                let mut m = Map::from_iter([("role".into(), json!("assistant"))]);
                if !content.is_empty() {
                    m.insert("content".into(), json!(content));
                }
                if !calls.is_empty() {
                    m.insert("tool_calls".into(), json!(calls));
                }
                if m.len() > 1 {
                    out.push(Value::Object(m));
                }
            }
            Entry::Result {
                id,
                name,
                error,
                blocks,
            } => {
                let text = joined(blocks, "\n");
                let text = match text.trim() {
                    "" if has_image(blocks) => "(see attached image)",
                    "" => "(no tool output)",
                    s => s,
                };
                let prefix = if *error { "[tool error] " } else { "" };
                let mut content = vec![json!({"type":"text","text":format!("{prefix}{text}")})];
                content.extend(images(blocks, image));
                out.push(json!({"role":"tool","tool_call_id":id,"name":name,"content":content}));
            }
        }
    }
    let mut body = json!({"model":t.model,"messages":out,"stream":true});
    if !tools.is_empty() {
        body["tools"] = json!(functions(tools, Dialect::new(t).strict));
    }
    body
}

/// Split a stored text signature into its message ID and phase.
fn text_signature(signature: &str) -> (String, Option<String>) {
    if let Ok(v) = serde_json::from_str::<Value>(signature)
        && v["v"] == 1
        && let Some(id) = v["id"].as_str()
    {
        let phase = v["phase"]
            .as_str()
            .filter(|p| matches!(*p, "commentary" | "final_answer"));
        return (id.into(), phase.map(Into::into));
    }
    (signature.into(), None)
}
/// Check tool definitions as every request body will.
pub fn check_tools(tools: &[Value]) -> Result<(), Error> {
    declarations(tools).map(|_| ())
}
/// The instructions item and the tool list of a Responses body, for a caller
/// that converts the history itself.
pub fn responses_parts(
    t: &Target,
    system: &str,
    tools: &[Value],
) -> Result<(Option<Value>, Option<Value>), Error> {
    let tools = declarations(tools)?;
    Ok((responses_system(t, system), responses_tools(t, &tools)))
}
fn responses_system(t: &Target, system: &str) -> Option<Value> {
    (!system.is_empty() && t.protocol != Codex)
        .then(|| json!({"role":t.system_role(),"content":system}))
}
fn responses_tools(t: &Target, tools: &[Tool]) -> Option<Value> {
    let strict = (t.protocol != Codex).then_some(false);
    (!tools.is_empty()).then(|| {
        tools
            .iter()
            .map(|t| json!({"type":"function","name":t.name,"description":t.description,"parameters":t.parameters,"strict":strict}))
            .collect()
    })
}
fn responses(t: &Target, system: &str, history: &[Entry], tools: &[Tool]) -> Value {
    let image = |mime: &str, data: &str| json!({"type":"input_image","detail":"auto","image_url":data_url(mime, data)});
    let mut out: Vec<Value> = responses_system(t, system).into_iter().collect();
    let mut index = 0;
    for entry in history {
        let before = out.len();
        match entry {
            Entry::Prompt(s) => {
                out.push(json!({"role":"user","content":[{"type":"input_text","text":s}]}))
            }
            Entry::User(blocks) => {
                let parts: Vec<Value> = blocks
                    .iter()
                    .filter_map(|b| match b {
                        Block::Text { text, .. } => Some(json!({"type":"input_text","text":text})),
                        Block::Image { mime, data } => Some(image(mime, data)),
                        _ => None,
                    })
                    .collect();
                if !parts.is_empty() {
                    out.push(json!({"role":"user","content":parts}));
                }
            }
            Entry::Assistant(blocks) => {
                let mut position = 0;
                for b in blocks {
                    match b {
                        // The signature is the complete item, including its
                        // encrypted state. The visible summary is a copy of it.
                        Block::Thinking {
                            signature: Some(s), ..
                        } => out.extend(
                            serde_json::from_str::<Value>(s)
                                .ok()
                                .filter(|v| v["type"] == "reasoning"),
                        ),
                        Block::Text { text, signature } => {
                            let (mut id, phase) = match signature {
                                Some(s) => text_signature(s),
                                None if position == 0 => (format!("msg_waing_{index}"), None),
                                None => (format!("msg_waing_{index}_{position}"), None),
                            };
                            if id.chars().count() > 64 {
                                id = format!("msg_{}", short_hash(&id));
                            }
                            let mut item = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text,"annotations":[]}],"status":"completed","id":id});
                            if let Some(phase) = phase {
                                item["phase"] = json!(phase);
                            }
                            out.push(item);
                            position += 1;
                        }
                        Block::Call { id, name, args, .. } => {
                            let (call, item) = id.split_once('|').unwrap_or((id, ""));
                            let mut v = json!({"type":"function_call","call_id":call,"name":name,"arguments":args.to_string()});
                            if !item.is_empty() {
                                v["id"] = json!(item);
                            }
                            out.push(v);
                        }
                        _ => {}
                    }
                }
            }
            Entry::Result { id, blocks, .. } => {
                let text = joined(blocks, "\n");
                let output = if has_image(blocks) {
                    let mut parts = vec![];
                    if !text.is_empty() {
                        parts.push(json!({"type":"input_text","text":text}));
                    }
                    parts.extend(images(blocks, image));
                    json!(parts)
                } else if text.is_empty() {
                    json!("(no tool output)")
                } else {
                    json!(text)
                };
                let call = id.split('|').next();
                out.push(json!({"type":"function_call_output","call_id":call,"output":output}));
            }
        }
        index += usize::from(out.len() > before);
    }
    let mut body = json!({"model":t.model,"input":out,"stream":true,"store":false});
    if t.protocol == Codex {
        body["instructions"] = json!(if blank(system) {
            "You are a helpful assistant."
        } else {
            system
        });
        body["text"] = json!({"verbosity":"low"});
        body["include"] = json!(["reasoning.encrypted_content"]);
        body["tool_choice"] = json!("auto");
        body["parallel_tool_calls"] = json!(true);
    }
    if let Some(tools) = responses_tools(t, tools) {
        body["tools"] = tools;
    }
    body
}

fn anthropic_content(blocks: &[Block]) -> Vec<Value> {
    blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text { text, .. } if !blank(text) => Some(json!({"type":"text","text":text})),
            Block::Image { mime, data } => Some(
                json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}),
            ),
            _ => None,
        })
        .collect()
}
fn anthropic(t: &Target, system: &str, history: &[Entry], tools: &[Tool]) -> Value {
    let mut out: Vec<Value> = vec![];
    for entry in history {
        match entry {
            Entry::Prompt(s) if !blank(s) => out.push(json!({"role":"user","content":s})),
            Entry::Prompt(_) => {}
            Entry::User(blocks) => {
                let content = anthropic_content(blocks);
                if !content.is_empty() {
                    out.push(json!({"role":"user","content":content}));
                }
            }
            Entry::Assistant(blocks) => {
                let content: Vec<Value> = blocks
                    .iter()
                    .filter_map(|b| anthropic_block(b, t.flag("allowEmptySignature", false)))
                    .collect();
                if !content.is_empty() {
                    out.push(json!({"role":"assistant","content":content}));
                }
            }
            Entry::Result {
                id, error, blocks, ..
            } => {
                let content = if has_image(blocks) {
                    let mut parts = anthropic_content(blocks);
                    if !parts.iter().any(|p| p["type"] == "text") {
                        parts.insert(0, json!({"type":"text","text":"(see attached image)"}));
                    }
                    json!(parts)
                } else {
                    json!(joined(blocks, "\n"))
                };
                append_result(
                    &mut out,
                    "content",
                    "tool_result",
                    json!({"type":"tool_result","tool_use_id":id,"content":content,"is_error":error}),
                );
            }
        }
    }
    if let Some(m) = out.last_mut().filter(|m| m["role"] == "user") {
        if let Value::String(s) = &m["content"] {
            m["content"] = json!([{"type":"text","text":s}]);
        }
        if let Some(b) = m["content"].as_array_mut().and_then(|a| a.last_mut()) {
            b["cache_control"] = cached();
        }
    }
    let mut body = json!({"model":t.model,"messages":out,"stream":true});
    if !system.is_empty() {
        body["system"] = json!([{"type":"text","text":system,"cache_control":cached()}]);
    }
    if !tools.is_empty() {
        let mut defs: Vec<Value> = tools
            .iter()
            .map(|tool| {
                let schema = |k: &str, empty: Value| tool.parameters.get(k).cloned().unwrap_or(empty);
                let mut def = json!({"name":tool.name,"description":tool.description,"input_schema":{
                    "type":"object","properties":schema("properties", json!({})),"required":schema("required", json!([]))}});
                if t.flag("supportsEagerToolInputStreaming", true) {
                    def["eager_input_streaming"] = json!(true);
                }
                def
            })
            .collect();
        if t.flag("supportsCacheControlOnTools", true)
            && let Some(last) = defs.last_mut()
        {
            last["cache_control"] = cached();
        }
        body["tools"] = json!(defs);
    }
    body
}
fn anthropic_block(b: &Block, allow_unsigned: bool) -> Option<Value> {
    match b {
        Block::Text { text, .. } if !blank(text) => Some(json!({"type":"text","text":text})),
        Block::Thinking {
            signature: Some(data),
            redacted: true,
            ..
        } => Some(json!({"type":"redacted_thinking","data":data})),
        Block::Thinking {
            text, signature, ..
        } if !blank(text) => Some(match signature {
            Some(s) => json!({"type":"thinking","thinking":text,"signature":s}),
            None if allow_unsigned => json!({"type":"thinking","thinking":text,"signature":""}),
            None => json!({"type":"text","text":text}),
        }),
        Block::Call { id, name, args, .. } => {
            Some(json!({"type":"tool_use","id":id,"name":name,"input":args}))
        }
        _ => None,
    }
}

fn thought_signature(s: &Option<String>) -> Option<&str> {
    let s = s.as_deref()?;
    let body = s.strip_suffix("==").or(s.strip_suffix('=')).unwrap_or(s);
    let valid = s.len() % 4 == 0
        && !body.is_empty()
        && body
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/');
    valid.then_some(s)
}
fn google(t: &Target, system: &str, history: &[Entry], tools: &[Tool]) -> Value {
    let image = |mime: &str, data: &str| json!({"inlineData":{"mimeType":mime,"data":data}});
    let mut out = vec![];
    for entry in history {
        match entry {
            Entry::Prompt(s) => out.push(json!({"role":"user","parts":[{"text":s}]})),
            Entry::User(blocks) => {
                let parts: Vec<Value> = blocks
                    .iter()
                    .filter_map(|b| match b {
                        Block::Text { text, .. } => Some(json!({"text":text})),
                        Block::Image { mime, data } => Some(image(mime, data)),
                        _ => None,
                    })
                    .collect();
                if !parts.is_empty() {
                    out.push(json!({"role":"user","parts":parts}));
                }
            }
            Entry::Assistant(blocks) => {
                let parts: Vec<Value> = blocks
                    .iter()
                    .filter_map(|b| {
                        let (mut part, signature) = match b {
                            Block::Text { text, signature } if !blank(text) => {
                                (json!({"text":text}), signature)
                            }
                            Block::Thinking {
                                text, signature, ..
                            } if !blank(text) => (json!({"text":text,"thought":true}), signature),
                            Block::Call {
                                id,
                                name,
                                args,
                                signature,
                            } => {
                                let mut call = json!({"name":name,"args":args});
                                if t.google_ids() {
                                    call["id"] = json!(id);
                                }
                                (json!({"functionCall":call}), signature)
                            }
                            _ => return None,
                        };
                        if let Some(s) = thought_signature(signature) {
                            part["thoughtSignature"] = json!(s);
                        }
                        Some(part)
                    })
                    .collect();
                if !parts.is_empty() {
                    out.push(json!({"role":"model","parts":parts}));
                }
            }
            Entry::Result {
                id,
                name,
                error,
                blocks,
            } => {
                let pictures = images(blocks, image);
                let mut text = joined(blocks, "\n");
                if text.is_empty() && !pictures.is_empty() {
                    text = "(see attached image)".into();
                }
                let outcome = if *error { "error" } else { "output" };
                let mut response = json!({"name":name,"response":{(outcome):text}});
                let inline = t.multimodal_results();
                if !pictures.is_empty() && inline {
                    response["parts"] = json!(pictures);
                }
                if t.google_ids() {
                    response["id"] = json!(id);
                }
                append_result(
                    &mut out,
                    "parts",
                    "functionResponse",
                    json!({"functionResponse":response}),
                );
                if !pictures.is_empty() && !inline {
                    let mut parts = vec![json!({"text":"Tool result image:"})];
                    parts.extend(pictures);
                    out.push(json!({"role":"user","parts":parts}));
                }
            }
        }
    }
    let mut body = json!({"contents":out});
    if !system.is_empty() {
        body["systemInstruction"] = json!({"parts":[{"text":system}]});
    }
    if !tools.is_empty() {
        let defs: Vec<Value> = tools
            .iter()
            .map(|t| json!({"name":t.name,"description":t.description,"parametersJsonSchema":t.parameters}))
            .collect();
        body["tools"] = json!([{"functionDeclarations":defs}]);
    }
    body
}

fn bedrock_content(blocks: &[Block]) -> Result<Vec<Value>, Error> {
    let mut out = vec![];
    for b in blocks {
        match b {
            Block::Text { text, .. } if !blank(text) => out.push(json!({"text":text})),
            Block::Image { mime, data } => {
                let format = match mime.as_str() {
                    "image/jpeg" | "image/jpg" => "jpeg",
                    "image/png" => "png",
                    "image/gif" => "gif",
                    "image/webp" => "webp",
                    _ => return Err(Error::Unsupported),
                };
                out.push(json!({"image":{"format":format,"source":{"bytes":data}}}));
            }
            _ => {}
        }
    }
    if out.is_empty() {
        out.push(json!({"text":"<empty>"}));
    }
    Ok(out)
}
fn bedrock(t: &Target, system: &str, history: &[Entry], tools: &[Tool]) -> Result<Value, Error> {
    let claude = t.is_claude();
    let mut out: Vec<Value> = vec![];
    for entry in history {
        match entry {
            Entry::Prompt(s) => {
                let text = if blank(s) { "<empty>" } else { s };
                out.push(json!({"role":"user","content":[{"text":text}]}));
            }
            Entry::User(blocks) => {
                out.push(json!({"role":"user","content":bedrock_content(blocks)?}))
            }
            Entry::Assistant(blocks) => {
                let content: Vec<Value> = blocks
                    .iter()
                    .filter_map(|b| match b {
                        Block::Text { text, .. } if !blank(text) => Some(json!({"text":text})),
                        Block::Thinking {
                            text, signature, ..
                        } if !blank(text) => Some(match signature {
                            Some(s) if claude => json!({"reasoningContent":{"reasoningText":{"text":text,"signature":s}}}),
                            None if claude => json!({"text":text}),
                            _ => json!({"reasoningContent":{"reasoningText":{"text":text}}}),
                        }),
                        Block::Call { id, name, args, .. } => {
                            Some(json!({"toolUse":{"toolUseId":id,"name":name,"input":args}}))
                        }
                        _ => None,
                    })
                    .collect();
                if !content.is_empty() {
                    out.push(json!({"role":"assistant","content":content}));
                }
            }
            Entry::Result {
                id, error, blocks, ..
            } => {
                let status = if *error { "error" } else { "success" };
                append_result(
                    &mut out,
                    "content",
                    "toolResult",
                    json!({"toolResult":{"toolUseId":id,"status":status,"content":bedrock_content(blocks)?}}),
                );
            }
        }
    }
    let cache = t.bedrock_cache();
    let point = json!({"cachePoint":{"type":"default"}});
    if cache
        && let Some(content) = out
            .last_mut()
            .filter(|m| m["role"] == "user")
            .and_then(|m| m["content"].as_array_mut())
    {
        content.push(point.clone());
    }
    let mut body = json!({"messages":out});
    if !system.is_empty() {
        let mut blocks = vec![json!({"text":system})];
        if cache {
            blocks.push(point);
        }
        body["system"] = json!(blocks);
    }
    if !tools.is_empty() {
        let defs: Vec<Value> = tools
            .iter()
            .map(|t| json!({"toolSpec":{"name":t.name,"description":t.description,"inputSchema":{"json":t.parameters}}}))
            .collect();
        body["toolConfig"] = json!({"tools":defs});
    }
    Ok(body)
}
