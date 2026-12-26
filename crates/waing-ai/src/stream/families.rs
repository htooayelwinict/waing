use super::*;
use std::{
    collections::HashMap,
    sync::atomic::AtomicU64,
    time::{SystemTime, UNIX_EPOCH},
};
fn n(v: &Value) -> u64 {
    v.as_u64().unwrap_or_default()
}
/// Gemini usually omits call IDs. Tool execution treats a repeated ID as a replay,
/// so an invented one must stay unique across responses and after a restart.
fn invented_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!("call_{now}_{}", NEXT.fetch_add(1, Ordering::Relaxed))
}
fn objects(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], |a| a.as_slice())
}
fn response_kind(item: &Value) -> Option<Kind> {
    match item["type"].as_str() {
        Some("message") => Some(Kind::Text),
        Some("reasoning") => Some(Kind::Thinking),
        Some("function_call") => Some(Kind::Call),
        _ => None,
    }
}
fn response_text(item: &Value) -> Checked<String> {
    let mut body = String::new();
    for content in objects(&item["content"]) {
        body.push_str(
            match content["type"].as_str() {
                Some("output_text") => content["text"].as_str(),
                Some("refusal") => content["refusal"].as_str(),
                _ => None,
            }
            .ok_or(INVALID)?,
        );
    }
    Ok(body)
}
// A finalized item may supply omitted fields, but cannot change an identity
// the provider has already announced. Reasoning metadata may be enriched.
fn consistent_item(first: &Value, last: &Value, done: bool) -> bool {
    let same = |key: &str| {
        first
            .get(key)
            .is_none_or(|v| v.is_null() || last.get(key) == Some(v))
    };
    if !same("type") || !same("id") {
        return false;
    }
    match first["type"].as_str() {
        Some("function_call") => same("call_id") && same("name") && (!done || same("arguments")),
        Some("message") => same("role") && (!done || same("content")),
        _ => true,
    }
}
impl Turn {
    pub(super) fn event(
        &mut self,
        p: Protocol,
        v: &Value,
        emit: &mut dyn FnMut(&str),
    ) -> Checked<()> {
        use Protocol::*;
        if self.terminal {
            if p == Bedrock
                && v["metadata"].is_object()
                && v.as_object().is_some_and(|o| o.len() == 1)
            {
                let u = &v["metadata"]["usage"];
                self.measured.record(p, u);
                self.usage.cache_read = n(&u["cacheReadInputTokens"]);
                self.usage.cache_write = n(&u["cacheWriteInputTokens"]);
                self.usage.input = measurement::bedrock_prompt(u)
                    .unwrap_or_default()
                    .saturating_sub(self.usage.cache_read)
                    .saturating_sub(self.usage.cache_write);
                self.usage.output = n(&u["outputTokens"]);
                self.usage.total_tokens = n(&u["totalTokens"]);
                return Ok(());
            }
            if matches!(p, Chat | Mistral) && v["usage"].is_object() && self.repeats_end(v) {
                self.chat_usage(p, &v["usage"]);
                return Ok(());
            }
            // Gemini can repeat STOP on each chunk and send usage last.
            if !matches!(p, Google | Vertex) {
                return Err(INVALID);
            }
        }
        match p {
            Chat | Mistral => self.chat(p, v, emit),
            Responses | Azure | Codex => self.responses(v, emit),
            Anthropic => self.anthropic(v, emit),
            Google | Vertex => self.google(v, emit),
            Bedrock => self.bedrock(v, emit),
        }
    }
    /// Some gateways attach an empty choice to the usage that follows the finish.
    fn repeats_end(&self, v: &Value) -> bool {
        objects(&v["choices"]).iter().all(|choice| {
            let reason = choice
                .get("finish_reason")
                .unwrap_or(&choice["finishReason"]);
            let empty = |v: &Value| match v {
                Value::Null => true,
                Value::String(s) => s.is_empty(),
                Value::Array(a) => a.is_empty(),
                _ => false,
            };
            let delta = choice.get("delta").unwrap_or(&choice["message"]);
            (empty(reason) || reason.as_str().and_then(stop_reason) == self.stop)
                && (delta.is_null()
                    || delta
                        .as_object()
                        .is_some_and(|d| d.iter().all(|(k, v)| k == "role" || empty(v))))
        })
    }
    fn chat_usage(&mut self, p: Protocol, u: &Value) {
        self.measured.record(p, u);
        if !u.is_object() {
            return;
        }
        let any = |paths: &[&str]| {
            paths
                .iter()
                .filter_map(|path| u.pointer(path)?.as_u64())
                .find(|v| *v > 0)
                .unwrap_or_default()
        };
        let prompt = any(&["/prompt_tokens", "/promptTokens"]);
        let output = any(&["/completion_tokens", "/completionTokens"]);
        let mut read = any(&[
            "/prompt_tokens_details/cached_tokens",
            "/promptTokensDetails/cachedTokens",
            "/prompt_token_details/cached_tokens",
            "/promptTokenDetails/cachedTokens",
            "/num_cached_tokens",
            "/numCachedTokens",
            "/prompt_cache_hit_tokens",
        ]);
        if p == Protocol::Mistral {
            read = read.min(prompt);
        }
        let write = any(&["/prompt_tokens_details/cache_write_tokens"]);
        let usage = &mut self.usage;
        // Gateways repeat usage. A later zero must not erase a reported count.
        let keep = |field: &mut u64, v: u64| {
            if v > 0 {
                *field = v
            }
        };
        if prompt > 0 {
            usage.input = prompt.saturating_sub(read).saturating_sub(write);
        }
        keep(&mut usage.output, output);
        keep(&mut usage.cache_read, read);
        keep(&mut usage.cache_write, write);
        keep(
            &mut usage.reasoning,
            any(&["/completion_tokens_details/reasoning_tokens"]),
        );
        if prompt > 0 || output > 0 {
            let total = any(&["/total_tokens", "/totalTokens"]);
            usage.total_tokens = if p == Protocol::Mistral && total > 0 {
                total
            } else {
                usage.prompt().saturating_add(usage.output)
            };
        }
    }
    fn chat(&mut self, p: Protocol, v: &Value, emit: &mut dyn FnMut(&str)) -> Checked<()> {
        self.chat_usage(p, &v["usage"]);
        let Some(choice) = objects(&v["choices"]).first() else {
            return Ok(());
        };
        if v["usage"].is_null() {
            self.chat_usage(p, &choice["usage"]);
        }
        let d = choice.get("delta").unwrap_or(&choice["message"]);
        if p == Protocol::Mistral {
            self.mistral_content(&d["content"], emit)?;
        } else {
            let reasoning = super::REASONING_FIELDS
                .iter()
                .find_map(|k| Some((k, d[*k].as_str().filter(|s| !s.is_empty())?)));
            if let Some((field, text)) = reasoning {
                let at = self.only(Kind::Thinking)?;
                if self.parts[at].signature.is_empty() {
                    self.parts[at].signature = (*field).into();
                }
                self.append(at, text, emit);
            }
            if let Some(text) = d["content"].as_str().filter(|s| !s.is_empty()) {
                let at = self.only(Kind::Text)?;
                self.append(at, text, emit);
            }
            self.details.extend(
                objects(&d["reasoning_details"])
                    .iter()
                    .filter(|v| v["type"] == "reasoning.encrypted" && v["data"] != "")
                    .filter(|v| v["id"].is_string() && v["data"].is_string())
                    .cloned(),
            );
        }
        for (position, c) in objects(d.get("tool_calls").unwrap_or(&d["toolCalls"]))
            .iter()
            .enumerate()
        {
            let f = &c["function"];
            let id = c["id"].as_str().filter(|s| !s.is_empty());
            let at = match c["index"].as_u64() {
                Some(index) => {
                    // A call that began without an index keeps its earlier fragments.
                    if !self.slots.contains_key(&index)
                        && let Some(at) = self.call_named(id)
                    {
                        self.slots.insert(index, at);
                    }
                    self.slot(index, Kind::Call)?
                }
                None => self.unindexed_call(p, position as u64, id)?,
            };
            if p == Protocol::Mistral && !self.parts[at].started {
                self.finish_mistral_content();
            }
            self.identify(at, id, f["name"].as_str())?;
            match &f["arguments"] {
                Value::String(s) => self.append(at, s, emit),
                args @ Value::Object(_) => self.append(at, &args.to_string(), emit),
                _ => {}
            }
        }
        if let Some(reason) = choice["finish_reason"]
            .as_str()
            .or_else(|| choice["finishReason"].as_str())
            .filter(|s| !s.is_empty())
        {
            if p == Protocol::Chat && reason == "content_filter" {
                return Err("Provider finish_reason: content_filter");
            }
            self.stop(reason)?;
            self.terminal = true;
        }
        Ok(())
    }
    fn call_named(&self, id: Option<&str>) -> Option<usize> {
        self.parts
            .iter()
            .position(|c| c.kind == Kind::Call && id.is_some_and(|id| c.id == id))
    }
    /// Without an index the ID names the call. Anonymous fragments continue one.
    fn unindexed_call(&mut self, p: Protocol, position: u64, id: Option<&str>) -> Checked<usize> {
        if id.is_none() && p == Protocol::Mistral {
            return self.slot(position, Kind::Call);
        }
        let known = match id {
            Some(_) => self.call_named(id),
            None => self.parts.iter().rposition(|c| c.kind == Kind::Call),
        };
        match known {
            Some(at) => Ok(at),
            None => self.push(Kind::Call),
        }
    }
    pub(super) fn finish_mistral_content(&mut self) {
        if let Some(at) = self.mistral_content_at.take() {
            self.end(at);
        }
    }

    fn mistral_content(&mut self, content: &Value, emit: &mut dyn FnMut(&str)) -> Checked<()> {
        for item in match content {
            Value::Array(a) => a.as_slice(),
            v => std::slice::from_ref(v),
        } {
            let (kind, text) = match item {
                Value::String(s) => (Kind::Text, s.clone()),
                v if v["type"] == "text" => (Kind::Text, v["text"].as_str().unwrap_or("").into()),
                v if v["type"] == "thinking" => (
                    Kind::Thinking,
                    objects(&v["thinking"])
                        .iter()
                        .filter(|t| t["type"] == "text")
                        .filter_map(|t| t["text"].as_str())
                        .collect(),
                ),
                _ => continue,
            };
            if !text.is_empty() {
                let at = match self.mistral_content_at {
                    Some(at) if self.parts[at].kind == kind => at,
                    _ => {
                        self.finish_mistral_content();
                        let at = self.push(kind)?;
                        self.mistral_content_at = Some(at);
                        at
                    }
                };
                self.append(at, &text, emit);
            }
        }
        Ok(())
    }
    /// Attach state that is only complete once the whole turn has arrived.
    pub(super) fn settle(&mut self, provider: &str) {
        for detail in std::mem::take(&mut self.details) {
            if let Some(call) = self
                .parts
                .iter_mut()
                .find(|c| c.kind == Kind::Call && detail["id"] == c.id.as_str())
            {
                call.signature = detail.to_string();
            }
        }
        if provider == "opencode-go" {
            for part in &mut self.parts {
                if part.kind == Kind::Thinking && part.signature == "reasoning" {
                    part.signature = "reasoning_content".into();
                }
            }
        }
    }
    fn anthropic_usage(&mut self, u: &Value) {
        let usage = &mut self.usage;
        for (field, path) in [
            (&mut usage.input, "/input_tokens"),
            (&mut usage.output, "/output_tokens"),
            (&mut usage.cache_read, "/cache_read_input_tokens"),
            (&mut usage.cache_write, "/cache_creation_input_tokens"),
            (
                &mut usage.cache_write_1h,
                "/cache_creation/ephemeral_1h_input_tokens",
            ),
            (
                &mut usage.reasoning,
                "/output_tokens_details/thinking_tokens",
            ),
        ] {
            // The closing event repeats only some counts, and repeats others as 0.
            if let Some(v) = u.pointer(path).and_then(Value::as_u64).filter(|v| *v > 0) {
                *field = v;
            }
        }
    }
    fn anthropic(&mut self, v: &Value, emit: &mut dyn FnMut(&str)) -> Checked<()> {
        let idx = n(&v["index"]);
        if let Some(kind @ ("content_block_start" | "content_block_delta" | "content_block_stop")) =
            v["type"].as_str()
        {
            if !v["index"].is_u64() {
                return Err(INVALID);
            }
            let valid = match kind {
                "content_block_start" => self.open_blocks.insert(idx),
                "content_block_stop" if self.open_blocks.remove(&idx) => {
                    self.closed_blocks.insert(idx)
                }
                "content_block_stop" => {
                    self.lost_block = true;
                    !self.closed_blocks.contains(&idx)
                }
                _ => self.open_blocks.contains(&idx),
            };
            if !valid {
                return Err(INVALID);
            }
        }
        if v["type"] == "message_stop" && !self.open_blocks.is_empty() {
            return Err(INVALID);
        }

        let d = &v["delta"];
        match v["type"].as_str() {
            Some("message_start") => self.anthropic_usage(&v["message"]["usage"]),
            Some("content_block_start") => {
                let b = &v["content_block"];
                let kind = match b["type"].as_str() {
                    Some("tool_use") => Kind::Call,
                    Some("text") => Kind::Text,
                    Some("thinking" | "redacted_thinking") => Kind::Thinking,
                    _ => return Ok(()),
                };
                if self.slots.contains_key(&idx) {
                    return Err(INVALID);
                }
                let at = self.slot(idx, kind)?;
                match kind {
                    Kind::Call => {
                        self.identify(at, b["id"].as_str(), b["name"].as_str())?;
                        // An empty object is a placeholder for later fragments.
                        if b["input"].as_object().is_some_and(|o| !o.is_empty()) {
                            self.append(at, &b["input"].to_string(), emit);
                        }
                    }
                    Kind::Text => self.append(at, b["text"].as_str().unwrap_or(""), emit),
                    Kind::Thinking if b["type"] == "redacted_thinking" => {
                        self.parts[at].redacted = true;
                        self.parts[at].signature = b["data"].as_str().ok_or(INVALID)?.into();
                        self.append(at, "[Reasoning redacted]", emit);
                    }
                    Kind::Thinking => {
                        self.parts[at].signature = b["signature"].as_str().unwrap_or("").into();
                        self.append(at, b["thinking"].as_str().unwrap_or(""), emit);
                    }
                }
            }
            // Blocks such as server tools are not stored, so neither are their deltas.
            Some("content_block_delta") if !self.slots.contains_key(&idx) => (),
            Some("content_block_delta") => {
                let (kind, field) = match d["type"].as_str() {
                    Some("input_json_delta") => (Kind::Call, "partial_json"),
                    Some("text_delta") => (Kind::Text, "text"),
                    Some("thinking_delta") => (Kind::Thinking, "thinking"),
                    Some("signature_delta") => (Kind::Thinking, "signature"),
                    // Text can carry extras such as citations. A call cannot.
                    _ if !self.is_call(idx) => return Ok(()),
                    _ => return Err(INVALID),
                };
                let s = d[field].as_str().ok_or(INVALID)?;
                let at = self.slot(idx, kind)?;
                if field == "signature" {
                    self.parts[at].signature.push_str(s);
                } else {
                    self.append(at, s, emit);
                }
            }
            Some("message_delta") => {
                if d["stop_reason"] == "refusal" {
                    return Err("The model refused to complete the request");
                }
                if let Some(s) = d["stop_reason"].as_str() {
                    self.stop(s)?
                }
                self.anthropic_usage(&v["usage"]);
                self.usage.total_tokens = self.usage.prompt().saturating_add(self.usage.output);
            }
            Some("message_stop") => {
                // Gateways may leave the reason null on an otherwise complete turn.
                self.stop.get_or_insert("stop");
                self.terminal = true
            }
            Some("content_block_stop" | "ping") => (),
            _ => return Err(INVALID),
        }
        Ok(())
    }
    fn google(&mut self, v: &Value, emit: &mut dyn FnMut(&str)) -> Checked<()> {
        if v["promptFeedback"]["blockReason"].is_string() {
            return Err("Provider blocked prompt");
        }
        let u = &v["usageMetadata"];
        self.measured.record(Protocol::Google, u);
        if u.is_object() {
            self.usage.cache_read = n(&u["cachedContentTokenCount"]);
            self.usage.input = n(&u["promptTokenCount"]).saturating_sub(self.usage.cache_read);
            self.usage.reasoning = n(&u["thoughtsTokenCount"]);
            self.usage.output = n(&u["candidatesTokenCount"]).saturating_add(self.usage.reasoning);
            self.usage.total_tokens = n(&u["totalTokenCount"]);
        }
        let c = &v["candidates"][0];
        for part in objects(&c["content"]["parts"]) {
            let signature = part["thoughtSignature"].as_str().filter(|s| !s.is_empty());
            if let Some(s) = part["text"].as_str()
                && (!s.is_empty() || signature.is_some())
            {
                let kind = if part["thought"] == true {
                    Kind::Thinking
                } else {
                    Kind::Text
                };
                self.close_previous(kind);
                let at = self.current(kind)?;
                if s.is_empty() {
                    self.start(at);
                    self.events.push(if kind == Kind::Text {
                        "text_delta"
                    } else {
                        "thinking_delta"
                    });
                } else {
                    self.append(at, s, emit);
                }
                if let Some(s) = signature {
                    self.parts[at].signature = s.into();
                }
            }
            if let Some(f) = part.get("functionCall") {
                let provided = f["id"].as_str().filter(|s| !s.is_empty());
                let id = match provided {
                    Some(id) if !self.parts.iter().any(|c| c.id == id) => id.to_owned(),
                    _ => invented_id(),
                };
                self.close_previous(Kind::Call);
                let at = self.push(Kind::Call)?;
                self.identify(at, Some(&id), f["name"].as_str())?;
                let args = f.get("args").filter(|a| !a.is_null());
                self.append(at, &args.map_or("{}".into(), Value::to_string), emit);
                self.parts[at].signature = signature.unwrap_or("").into();
                self.end(at);
            }
        }
        if let Some(reason) = c["finishReason"].as_str() {
            // A repeated reason is normal, but a limit once reached stays reached.
            let earlier = self.stop.take().filter(|r| *r == "length");
            self.stop(reason)?;
            self.stop = earlier.or(self.stop);
            self.terminal = true;
        }
        Ok(())
    }
    fn bedrock(&mut self, v: &Value, emit: &mut dyn FnMut(&str)) -> Checked<()> {
        if v.as_object().is_none_or(|o| o.len() != 1) {
            return Err(INVALID);
        }
        if let Some(start) = v.get("contentBlockStart") {
            let idx = start["contentBlockIndex"].as_u64().ok_or(INVALID)?;
            if self.closed_blocks.contains(&idx) || !self.open_blocks.insert(idx) {
                return Err(INVALID);
            }
            let t = &start["start"]["toolUse"];
            if t.is_object() {
                let at = self.slot(idx, Kind::Call)?;
                self.identify(at, t["toolUseId"].as_str(), t["name"].as_str())?;
            }
        } else if let Some(b) = v.get("contentBlockDelta") {
            let idx = b["contentBlockIndex"].as_u64().ok_or(INVALID)?;
            if self.closed_blocks.contains(&idx) {
                return Err(INVALID);
            }
            let d = &b["delta"];
            if self.is_call(idx) != d["toolUse"].is_object() {
                return Err(INVALID);
            }
            self.open_blocks.insert(idx);
            if let Some(t) = d["text"].as_str() {
                let at = self.slot(idx, Kind::Text)?;
                if let Some(pending) = &mut self.nova_pending {
                    pending.entry(at).or_default().push_str(t);
                } else {
                    self.append(at, t, emit)
                }
            }
            let reasoning = &d["reasoningContent"];
            if let Some(t) = reasoning["text"].as_str() {
                let at = self.slot(idx, Kind::Thinking)?;
                self.append(at, t, emit)
            }
            if let Some(s) = reasoning["signature"].as_str().filter(|s| !s.is_empty()) {
                let at = self.slot(idx, Kind::Thinking)?;
                self.parts[at].signature = s.into();
            }
            if let Some(args) = d["toolUse"]["input"].as_str() {
                let at = self.slot(idx, Kind::Call)?;
                self.append(at, args, emit)
            }
        } else if let Some(end) = v.get("contentBlockStop") {
            let idx = end["contentBlockIndex"].as_u64().ok_or(INVALID)?;
            if !self.open_blocks.remove(&idx) {
                return Err(INVALID);
            }
            self.closed_blocks.insert(idx);
            if let Some(&at) = self.slots.get(&idx) {
                self.end(at);
            }
        } else if let Some(stop) = v.get("messageStop") {
            if self.open_blocks.iter().any(|idx| self.is_call(*idx)) {
                return Err(INVALID);
            }
            if let Some(pending) = self.nova_pending.take() {
                // Nova can split both delimiters and text across block indices.
                // Delay previews until every delimiter has been checked.
                for (at, visible) in nova_visible(pending)? {
                    self.append(at, &visible, emit);
                    self.end(at);
                }
            }
            self.stop(stop["stopReason"].as_str().ok_or(INVALID)?)?;
            self.terminal = true;
        } else if v.get("messageStart").is_none() && v.get("contentBlockStop").is_none() {
            return Err(INVALID);
        }
        Ok(())
    }
    /// An unnumbered completion may follow an announcement, a numbered
    /// delta, or neither. Refuse ambiguous matches rather than mixing calls.
    fn completion_index(&self, item: &Value) -> Checked<u64> {
        let mut announced = self
            .announced
            .iter()
            .filter(|(i, first)| !self.items.contains_key(i) && consistent_item(first, item, false))
            .map(|(&i, _)| i);
        if let Some(i) = announced.next() {
            return if announced.next().is_none() {
                Ok(i)
            } else {
                Err(INVALID)
            };
        }
        let kind = response_kind(item);
        let mut open = self.slots.iter().filter_map(|(&index, &at)| {
            let part = &self.parts[at];
            (Some(part.kind) == kind && !part.ended).then_some(index)
        });
        match (open.next(), open.next()) {
            (Some(index), None) => Ok(index),
            (None, _) => self
                .items
                .last_key_value()
                .map_or(Ok(0), |(k, _)| k.checked_add(1).ok_or(INVALID)),
            _ => Err(INVALID),
        }
    }
    fn responses(&mut self, v: &Value, emit: &mut dyn FnMut(&str)) -> Checked<()> {
        let index = v["output_index"].as_u64();
        let event = v["type"].as_str();
        self.measured.record_responses(v);
        if index.is_some_and(|i| self.items.contains_key(&i))
            && event.is_some_and(|name| {
                name.ends_with(".delta") || name == "response.reasoning_summary_part.done"
            })
        {
            return Err(INVALID);
        }
        let kind = match event {
            Some("response.output_text.delta" | "response.refusal.delta") => Kind::Text,
            Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
                Kind::Thinking
            }
            Some("response.function_call_arguments.delta") => Kind::Call,
            Some("response.reasoning_summary_part.done") => {
                let at = match index {
                    Some(index) => self.slots.get(&index).copied(),
                    None => self.parts.len().checked_sub(1),
                };
                if let Some(at) = at.filter(|&at| self.parts[at].kind == Kind::Thinking) {
                    if self.parts[at].ended {
                        return Err(INVALID);
                    }
                    self.append(at, "\n\n", emit);
                }
                return Ok(());
            }
            Some("response.output_item.added") => {
                let index = match index {
                    Some(i) => i,
                    None => self
                        .announced
                        .keys()
                        .chain(self.items.keys())
                        .max()
                        .map_or(Ok(0), |i| i.checked_add(1).ok_or(INVALID))?,
                };
                if !v["item"].is_object()
                    || self.items.contains_key(&index)
                    || self.announced.insert(index, v["item"].clone()).is_some()
                {
                    return Err(INVALID);
                }
                return Ok(());
            }
            Some("response.output_item.done") => {
                if !v["item"].is_object() {
                    return Err(INVALID);
                }
                let index = match index {
                    Some(index) => index,
                    None => self.completion_index(&v["item"])?,
                };
                if self.items.contains_key(&index)
                    || self
                        .announced
                        .get(&index)
                        .is_some_and(|first| !consistent_item(first, &v["item"], false))
                {
                    return Err(INVALID);
                }
                if let Some(kind) = response_kind(&v["item"]) {
                    // Bind a delta without an output index to its finished item.
                    if !self.slots.contains_key(&index)
                        && let Some(at) = self.parts.iter().position(|p| {
                            p.kind == kind
                                && !p.ended
                                && p.deferred_from
                                    .is_none_or(|(_, earliest)| index >= earliest)
                        })
                        && !self.slots.values().any(|&slot| slot == at)
                    {
                        self.slots.insert(index, at);
                    }
                    let at = self.slot(index, kind)?;
                    self.start(at);
                    if kind == Kind::Text {
                        let body = response_text(&v["item"])?;
                        let pending = &self.response_preview[self.confirmed_bytes..];
                        // A sparse done item may follow text supplied only at
                        // terminal. Delay the unseen suffix until its order is known.
                        self.defer_preview |= index > self.items.len() as u64;
                        if !self.defer_preview {
                            if pending.is_empty() && !body.is_empty() {
                                emit(&body);
                                self.response_preview.push_str(&body);
                            } else if !pending.starts_with(&body) {
                                return Err(INVALID);
                            }
                            self.confirmed_bytes += body.len();
                            self.parts[at].body = body;
                        }
                    }
                    self.end(at);
                }
                self.items.insert(index, v["item"].clone());
                return Ok(());
            }
            Some("response.completed" | "response.incomplete") => {
                return self.responses_terminal(v, emit);
            }
            Some("response.failed" | "error" | "response.cancelled") | None => {
                return Err("Provider response failed");
            }
            _ => return Ok(()),
        };
        let at = match index {
            Some(index) => self.slot(index, kind)?,
            None if self.parts.last().is_some_and(|part| part.ended) => self.push(kind)?,
            None => self.current(kind)?,
        };
        if self.parts[at].ended {
            return Err(INVALID);
        }
        let delta = v["delta"].as_str().ok_or(INVALID)?;
        if kind == Kind::Text {
            if self.defer_preview {
                let part = &mut self.parts[at];
                let earliest = self
                    .items
                    .last_key_value()
                    .map_or(0, |(k, _)| k.saturating_add(1));
                part.deferred_from
                    .get_or_insert((part.body.len(), earliest));
                self.append(at, delta, &mut |_| {});
                return Ok(());
            }
            self.response_preview.push_str(delta);
        }
        self.append(at, delta, emit);
        Ok(())
    }
    // A complete message can arrive without a delta. Publish its text to the
    // observer without inventing a provider text_delta event.
    fn completed_text(&mut self, at: usize, body: String, emit: &mut dyn FnMut(&str)) {
        self.start(at);
        if !body.is_empty() {
            emit(&body);
        }
        self.parts[at].body = body;
    }
    fn responses_terminal(&mut self, v: &Value, emit: &mut dyn FnMut(&str)) -> Checked<()> {
        let r = &v["response"];
        if r["status"] == "completed" && v["type"] == "response.completed" {
            self.stop("completed")?
        } else if r["status"] == "incomplete"
            && v["type"] == "response.incomplete"
            && matches!(
                r["incomplete_details"]["reason"].as_str(),
                Some("max_output_tokens" | "max_tokens")
            )
        {
            self.stop("length")?
        } else {
            return Err(INVALID);
        }
        let output = r["output"].as_array().ok_or(INVALID)?;
        let items = self.reconcile_output(output)?;
        self.responses_items(&items, emit)?;
        let u = &r["usage"];
        self.usage.cache_read = n(&u["input_tokens_details"]["cached_tokens"]);
        self.usage.cache_write = n(&u["input_tokens_details"]["cache_write_tokens"]);
        self.usage.input = n(&u["input_tokens"])
            .saturating_sub(self.usage.cache_read)
            .saturating_sub(self.usage.cache_write);
        self.usage.reasoning = n(&u["output_tokens_details"]["reasoning_tokens"]);
        self.usage.output = n(&u["output_tokens"]);
        self.usage.total_tokens = n(&u["total_tokens"]);
        self.terminal = true;
        Ok(())
    }
    /// Bind the two ordered copies without assuming identical array offsets.
    /// A gateway may strip reasoning and add terminal messages in the same turn.
    fn reconcile_output(&mut self, output: &[Value]) -> Checked<Vec<(u64, Value)>> {
        let mut done = std::mem::take(&mut self.items);
        let mut pending = std::mem::take(&mut self.announced);
        pending.retain(|index, _| !done.contains_key(index));
        let mut indexes: Vec<_> = done.keys().chain(pending.keys()).copied().collect();
        indexes.sort_unstable();

        // A closing copy must never add, drop or reorder a completed call.
        if !done.is_empty() && !output.is_empty() {
            let mut calls = output.iter().filter(|v| v["type"] == "function_call");
            for call in done.values().filter(|v| v["type"] == "function_call") {
                if !consistent_item(call, calls.next().ok_or(INVALID)?, true) {
                    return Err(INVALID);
                }
            }
            if calls.next().is_some() {
                return Err(INVALID);
            }
        }
        let mut items = Vec::new();
        let mut closing = output.iter().peekable();
        let mut next = 0u64;
        // Positions in the wire can be sparse. Only non-reasoning items
        // anchor the closing copy because reasoning may be omitted entirely.
        let anchors: Vec<_> = indexes
            .iter()
            .copied()
            .filter(|i| done.get(i).is_none_or(|v| v["type"] != "reasoning"))
            .collect();
        let mut anchors = anchors.as_slice();
        for &index in &indexes {
            while next < index && closing.len() > anchors.len() {
                let last = closing.peek().ok_or(INVALID)?;
                let matches = |i: &u64| {
                    done.get(i).map_or_else(
                        || {
                            pending
                                .get(i)
                                .is_some_and(|v| consistent_item(v, last, false))
                        },
                        |v| consistent_item(v, last, true),
                    )
                };
                // Match retained reasoning by stable ID before assigning a
                // terminal-only item to a gap in front of its original slot.
                let retained = last["type"] == "reasoning"
                    && last["id"].is_string()
                    && done
                        .values()
                        .take_while(|v| v["type"] == "reasoning")
                        .any(|v| v["id"] == last["id"]);
                if retained || matches(&index) || anchors.first().is_some_and(matches) {
                    break;
                }
                items.push((next, closing.next().ok_or(INVALID)?.clone()));
                next += 1;
            }
            if anchors.first() == Some(&index) {
                anchors = &anchors[1..];
            }
            next = index.saturating_add(1);
            if let Some(mut item) = done.remove(&index) {
                if let Some(&last) = closing.peek() {
                    let omitted = item["type"] == "reasoning"
                        && (last["type"] != "reasoning"
                            || (last["id"].is_string()
                                && item["id"] != last["id"]
                                && done
                                    .values()
                                    .take_while(|later| later["type"] == "reasoning")
                                    .any(|later| later["id"] == last["id"])));
                    if !omitted {
                        if !consistent_item(&item, last, true) {
                            return Err(INVALID);
                        }
                        if item["type"] == "reasoning"
                            && item["id"].is_string()
                            && item["encrypted_content"].as_str().is_none_or(str::is_empty)
                            && last["encrypted_content"].is_string()
                        {
                            item["encrypted_content"] = last["encrypted_content"].clone();
                        }
                        closing.next();
                    }
                }
                items.push((index, item));
            } else {
                let last = closing.next().ok_or(INVALID)?;
                if !consistent_item(&pending[&index], last, false) {
                    return Err(INVALID);
                }
                items.push((index, last.clone()));
            }
        }
        for last in closing {
            items.push((next, last.clone()));
            next = next.saturating_add(1);
        }
        Ok(items)
    }
    /// Replace the provisional stream with finished items. Streamed text and
    /// arguments must agree with them, because the user has already seen the text.
    fn responses_items(
        &mut self,
        items: &[(u64, Value)],
        emit: &mut dyn FnMut(&str),
    ) -> Checked<()> {
        let positions: HashMap<usize, u64> = std::mem::take(&mut self.slots)
            .into_iter()
            .map(|(index, at)| (at, index))
            .collect();
        let mut streamed: Vec<(Option<u64>, Part)> = std::mem::take(&mut self.parts)
            .into_iter()
            .enumerate()
            .map(|(at, part)| (positions.get(&at).copied(), part))
            .collect();
        let shown = std::mem::take(&mut self.response_preview);
        let mut remaining = shown.as_str();
        // Deltas after a gap were buffered at their own stream positions.
        // They may span several closing items, just like the visible prefix.
        let mut buffered = String::new();
        let mut consumed = 0;
        let mut ids = HashSet::new();
        // Take the block streamed at this index. Closing copies can shift their
        // indexes, so otherwise take one that no other item has claimed.
        let claimed = |index: Option<u64>, kind: Kind| {
            items
                .iter()
                .any(|(i, item)| Some(*i) == index && response_kind(item) == Some(kind))
        };
        let mut take = |index: u64, kind: Kind| {
            let of_kind = |(_, p): &(Option<u64>, Part)| p.kind == kind;
            streamed
                .iter()
                .position(|s| of_kind(s) && s.0 == Some(index))
                .or_else(|| {
                    streamed.iter().position(|s| {
                        of_kind(s)
                            && !claimed(s.0, kind)
                            && s.1
                                .deferred_from
                                .is_none_or(|(_, earliest)| s.0.is_none() && index >= earliest)
                    })
                })
                .map_or_else(|| Part::new(kind), |at| streamed.remove(at).1)
        };
        for (index, item) in items {
            let mut part;
            let body: String;
            let already_shown = !remaining.is_empty();
            match item["type"].as_str() {
                Some("message") => {
                    body = response_text(item)?;
                    part = take(*index, Kind::Text);
                    if let Some((start, _)) = part.deferred_from.take() {
                        buffered.push_str(&part.body[start..]);
                    }
                    if already_shown || (part.started && !self.defer_preview) {
                        remaining = remaining.strip_prefix(&body).ok_or(INVALID)?;
                    } else if consumed < buffered.len() {
                        if !buffered[consumed..].starts_with(&body) {
                            return Err(INVALID);
                        }
                        consumed += body.len();
                    }
                    if let Some(id) = item["id"].as_str().filter(|s| !s.is_empty()) {
                        part.signature = prepare::sign_text(id, item["phase"].as_str());
                    }
                }
                Some("reasoning") => {
                    part = take(*index, Kind::Thinking);
                    let summary: Vec<&str> = objects(&item["summary"])
                        .iter()
                        .filter_map(|s| s["text"].as_str().filter(|s| !s.is_empty()))
                        .collect();
                    body = if summary.is_empty() {
                        std::mem::take(&mut part.body)
                    } else {
                        summary.join("\n\n")
                    };
                    part.signature = item.to_string();
                }
                Some("function_call") => {
                    if item.get("status").is_some_and(|s| s != "completed") {
                        return Err(INVALID);
                    }
                    let call = item["call_id"].as_str().ok_or(INVALID)?;
                    if call.is_empty() || call.contains('|') || !ids.insert(call) {
                        return Err(INVALID);
                    }
                    body = item["arguments"].as_str().ok_or(INVALID)?.into();
                    part = take(*index, Kind::Call);
                    if !part.body.is_empty() && part.body != body {
                        return Err(INVALID);
                    }
                    part.id = match item["id"].as_str().filter(|s| !s.is_empty()) {
                        Some(extra) => format!("{call}|{extra}"),
                        None => call.into(),
                    };
                    part.name = item["name"].as_str().unwrap_or("").into();
                }
                _ => return Err(INVALID),
            }
            let fresh = !part.started;
            part.body.clear();
            self.parts.push(part);
            let at = self.parts.len() - 1;
            if self.parts[at].kind == Kind::Text
                && !already_shown
                && (self.defer_preview || (fresh && !shown.is_empty()))
            {
                self.completed_text(at, body, emit);
            } else if fresh && !(self.parts[at].kind == Kind::Text && already_shown) {
                self.append(at, &body, emit);
            } else {
                self.parts[at].body = body;
            }
            // A terminal item is complete, including a signature without text.
            // Finish it before publishing any successor, even after resegmentation.
            if !self.parts[at].body.is_empty() || !self.parts[at].signature.is_empty() {
                self.start(at);
            }
            self.end(at);
        }
        if !remaining.is_empty()
            || consumed != buffered.len()
            || streamed
                .iter()
                .any(|(_, p)| p.kind == Kind::Call || p.deferred_from.is_some())
        {
            return Err(INVALID);
        }
        // Reasoning that was streamed without a finished item stays unsigned.
        let unsigned = streamed
            .into_iter()
            .map(|(_, p)| p)
            .filter(|p| p.kind == Kind::Thinking);
        self.parts.splice(0..0, unsigned);
        Ok(())
    }
}

// Treat only text blocks as a continuous stream. Map the visible byte ranges
// back to their original slots so interleaved tool calls keep their positions.
fn nova_visible(blocks: BTreeMap<usize, String>) -> Checked<Vec<(usize, String)>> {
    let text: String = blocks.values().map(String::as_str).collect();
    let mut remaining = text.as_str();
    let mut keep = Vec::new();
    let mut start = 0;
    while let Some((before, body)) = remaining.split_once("<thinking>") {
        let (hidden, rest) = body.split_once("</thinking>").ok_or(INVALID)?;
        if before.contains("</thinking>") || hidden.contains("<thinking>") {
            return Err(INVALID);
        }
        if !before.is_empty() {
            keep.push(start..start + before.len());
        }
        remaining = if keep.is_empty() {
            rest.trim_start_matches(['\r', '\n'])
        } else {
            rest
        };
        start = text.len() - remaining.len();
    }
    if remaining.contains("</thinking>") {
        return Err(INVALID);
    }
    keep.push(start..text.len());
    let mut spans = keep.into_iter().peekable();
    let mut offset = 0;
    let mut result = Vec::new();
    for (at, raw) in blocks {
        let end = offset + raw.len();
        let mut visible = String::new();
        while let Some(span) = spans.peek() {
            if span.start >= end {
                break;
            }
            visible.push_str(&text[span.start.max(offset)..span.end.min(end)]);
            if span.end > end {
                break;
            }
            spans.next();
        }
        result.push((at, visible));
        offset = end;
    }
    Ok(result)
}
