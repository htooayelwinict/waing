//! Request projection costs shared by native transports and context policy.
use crate::Message;
use serde_json::Value;
fn chars(v: &Value) -> usize {
    v.as_str().map_or(0, |s| s.chars().count())
}
#[doc(hidden)]
pub fn json_chars(v: &Value) -> usize {
    // context_estimate.py::_safe_json uses compact separators and Python's
    // float spelling. Override only numbers, never digits inside JSON strings.
    struct PromptJson;
    impl serde_json::ser::Formatter for PromptJson {
        fn write_f64<W: std::io::Write + ?Sized>(
            &mut self,
            writer: &mut W,
            value: f64,
        ) -> std::io::Result<()> {
            // Debug shares Python's fixed/scientific cutoffs. Exponents in
            // Python always have a sign and at least two digits.
            let number = format!("{value:?}");
            if let Some((base, exponent)) = number.split_once('e') {
                let exponent: i32 = exponent.parse().expect("finite float exponent");
                write!(writer, "{base}e{exponent:+03}")
            } else {
                writer.write_all(number.as_bytes())
            }
        }
    }
    let mut bytes = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut bytes, PromptJson);
    serde::Serialize::serialize(v, &mut serializer).expect("JSON value into memory");
    std::str::from_utf8(&bytes)
        .expect("serialized JSON is UTF-8")
        .chars()
        .map(|c| if c < '\u{7f}' { 1 } else { 6 * c.len_utf16() })
        .sum()
}
fn block(b: &Value) -> usize {
    match b["type"].as_str() {
        Some("image" | "image_url" | "input_image") => 4800,
        Some("text") => chars(&b["text"]) + chars(&b["text_signature"]),
        Some("thinking") => chars(&b["thinking"]) + chars(&b["thinking_signature"]),
        Some("toolCall") => {
            chars(&b["id"])
                + chars(&b["name"])
                + json_chars(&b["arguments"])
                + chars(&b["thought_signature"])
        }
        _ => json_chars(b),
    }
}
// Keep the four-character unit used by the rest of the projection. In dense
// numeric lists a single digit and a separator can each cost a token. Count
// groups of up to three digits and each delimiter in a run of multiple fields.
// This is a reservation estimate, not a replacement for measured usage.
fn numeric_extra_units(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut units = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        let mut tokens = 0usize;
        let mut fields = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            let first = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            fields += 1;
            tokens += (i - first).div_ceil(3);
            while let Some(b',' | b';' | b'\t' | b'\r' | b'\n' | b' ') = bytes.get(i) {
                if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
                tokens += 1;
                i += 1;
            }
        }
        if fields > 1 {
            units = units.saturating_add(tokens.saturating_mul(4).saturating_sub(i - start));
        }
    }
    units
}

// In Luna's truncated read, each short word and its newline consumed
// separate tokens. Reserve at least two for consecutive short text rows.
// Alphabetic rows cannot overlap the numeric adjustment above.
fn short_row_extra_units(text: &str) -> usize {
    let mut extra = 0usize;
    let mut previous = None;
    for row in text.split_inclusive('\n') {
        let word = row.trim_end_matches(['\r', '\n']);
        if !row.ends_with('\n')
            || word.is_empty()
            || !word.bytes().all(|b| b.is_ascii_alphabetic())
        {
            previous = None;
            continue;
        }
        let deficit = 8usize.saturating_sub(row.len());
        if let Some(first) = previous {
            extra = extra.saturating_add(first).saturating_add(deficit);
            previous = Some(0);
        } else {
            previous = Some(deficit);
        }
    }
    extra
}

fn projected_part(part: &Value, units: &impl Fn(&str) -> usize) -> usize {
    match part["type"].as_str() {
        Some("input_text" | "output_text") => part["text"].as_str().map_or(0, units),
        None if part.get("text").is_some() => chars(&part["text"]),
        None if part.get("image").is_some() => 4800,
        None if part.get("cachePoint").is_some() => 0,
        _ => block(part),
    }
}

/// Estimate the actual projected messages and declarations before sending.
/// Historical usage may refer to different instructions, tools or a different route.
pub fn projected_tokens(items: &[Value], tools: &[Value]) -> usize {
    project(items, tools, |s| s.chars().count())
}

fn project(items: &[Value], tools: &[Value], units: impl Fn(&str) -> usize) -> usize {
    let schemas = if tools.is_empty() {
        0
    } else {
        json_chars(&serde_json::json!(tools)).div_ceil(4)
    };
    items.iter().fold(schemas, |total, item| {
        let result = item["type"] == "function_call_output";
        let content = match &item[if result { "output" } else { "content" }] {
            Value::String(s) => units(s),
            Value::Array(parts) if result || item.get("role").is_some() => parts
                .iter()
                .map(|part| {
                    let result = &part["toolResult"];
                    if let Some(nested) = result["content"].as_array() {
                        return chars(&result["toolUseId"]).saturating_add(
                            nested.iter().map(|p| projected_part(p, &units)).sum(),
                        );
                    }
                    projected_part(part, &units)
                })
                .sum(),
            _ => return total.saturating_add(json_chars(item).div_ceil(4)),
        };
        let extra: usize = [
            "reasoning",
            "reasoning_text",
            "tool_calls",
            "tool_call_id",
            "reasoning_content",
            "reasoning_details",
            "name",
        ]
        .iter()
        .filter_map(|key| item.get(*key))
        .map(json_chars)
        .sum();
        total.saturating_add(
            content
                .saturating_add(extra)
                .saturating_add(chars(&item["call_id"]))
                .div_ceil(4),
        )
    })
}

pub fn estimate(m: &Message) -> usize {
    let f = &m.fields;
    let mut n = match f.get("content") {
        Some(Value::Array(a)) => a.iter().map(block).sum(),
        Some(Value::String(s)) => s.chars().count(),
        _ if matches!(m.role.as_str(), "compactionSummary" | "branchSummary") => {
            f.get("summary").map_or(0, chars)
        }
        _ => return json_chars(&serde_json::to_value(m).unwrap()).div_ceil(4),
    };
    if m.role == "toolResult" {
        n += f.get("tool_call_id").map_or(0, chars) + f.get("tool_name").map_or(0, chars)
    }
    if matches!(
        m.role.as_str(),
        "toolResult" | "compactionSummary" | "branchSummary"
    ) {
        n += f
            .get("details")
            .filter(|v| !v.is_null())
            .map_or(0, json_chars)
    }
    if m.role == "assistant" {
        for key in [
            "reasoning_content",
            "reasoning_details",
            "codex_reasoning_items",
            "codex_message_items",
        ] {
            if let Some(v) = f
                .get(key)
                .filter(|v| !v.is_null())
                .or_else(|| f.get("provider_data")?.get(key))
                .filter(|v| !v.is_null())
            {
                n += if v.is_string() {
                    chars(v)
                } else {
                    json_chars(v)
                }
            }
        }
    }
    n.div_ceil(4)
}
/// Measure the projected body, including provider-specific system and tool fields.
pub fn output_room(body: &Value, window: u64, bedrock: bool) -> Option<u64> {
    measured_room(body, window, bedrock).map(|(room, _)| room)
}

/// Native Responses already reserves a margin against its history estimate.
/// Return whether dense fields require that margin against the wire estimate too.
pub fn responses_room(body: &Value, window: u64) -> Option<(u64, bool)> {
    measured_room(body, window, false)
}

fn measured_room(body: &Value, window: u64, bedrock: bool) -> Option<(u64, bool)> {
    if window == 0 {
        return Some((u64::MAX, false));
    }
    let (items, tools) = if bedrock {
        (&body["messages"], &body["toolConfig"]["tools"])
    } else {
        (&body["input"], &body["tools"])
    };
    let schemas = tools.as_array().map(Vec::as_slice).unwrap_or_default();
    let dense = std::cell::Cell::new(false);
    let units = |s: &str| {
        let ordinary = s.chars().count();
        if bedrock {
            return ordinary;
        }
        let extra = numeric_extra_units(s).saturating_add(short_row_extra_units(s));
        if extra > 0 {
            dense.set(true);
        }
        ordinary.saturating_add(extra)
    };
    let used = project(items.as_array()?, schemas, units) as u64;
    let system: u64 = body["system"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .map(|text| text.chars().count().div_ceil(4) as u64)
        .sum();
    // Codex keeps the effective instructions outside the Responses input list.
    let instructions = body["instructions"].as_str().map_or(0, units).div_ceil(4) as u64;
    Some((
        window
            .saturating_sub(used)
            .saturating_sub(system)
            .saturating_sub(instructions),
        dense.get(),
    ))
}

#[test]
fn responses_room_counts_instructions_once_in_either_wire_location() {
    use serde_json::json;
    let mut body = json!({"input":[{"role":"user","content":"user"}]});
    assert_eq!(output_room(&body, 19, false), Some(18));
    body["instructions"] = json!("policy");
    assert_eq!(output_room(&body, 19, false), Some(16));
    assert_eq!(output_room(&body, 18, false), Some(15));
    body.as_object_mut().unwrap().remove("instructions");
    body["input"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"system","content":"policy"}));
    assert_eq!(output_room(&body, 19, false), Some(16));
}

#[test]
fn dense_numeric_responses_input_cannot_spend_the_same_room_on_output() {
    use serde_json::json;
    // Luna's 265,726 measured input included system instructions and framing.
    // The numeric body alone was 132,750 one-digit fields and their separators.
    let rows = "1,".repeat(132_750);
    let mut body = json!({"input":[{"role":"user","content":[{"type":"input_text","text":rows}]}]});
    assert_eq!(output_room(&body, 272_000, false), Some(6_500));
    body["input"][0] = json!({"type":"function_call_output","output":"82,91;".repeat(70_000)});
    assert_eq!(output_room(&body, 272_000, false), Some(0));
}

#[test]
fn dense_numeric_estimate_keeps_other_input_and_ordinary_prose() {
    use serde_json::json;
    let normal = json!({"input":[{"role":"user","content":"Read file 1 now."}]});
    assert_eq!(output_room(&normal, 100, false), Some(96));
    let mixed =
        json!({"input":[{"role":"user","content":"abcdefgh1,2,3,4,"}],"instructions":"mode"});
    assert_eq!(output_room(&mixed, 100, false), Some(89));
}

#[test]
fn numeric_rows_allow_spaced_delimiters_and_windows_line_endings() {
    use serde_json::json;
    for (row, cost) in [("1, ", 3), ("1\r\n", 2), ("12,\t", 3)] {
        let body = json!({"input":[{"role":"user","content":row.repeat(100_000)}]});
        assert_eq!(
            output_room(&body, 320_000, false),
            Some(320_000 - cost * 100_000),
            "{row:?}"
        );
    }
}

#[test]
fn short_text_rows_reserve_the_line_breaks_in_tool_results() {
    use serde_json::json;
    for row in ["pad\n", "pad\r\n"] {
        let body = json!({"input":[{"type":"function_call_output","output":row.repeat(1998)}]});
        assert_eq!(responses_room(&body, 8192), Some((4196, true)));
    }
    let body = json!({"input":[{"role":"user","content":"OK\nNormal prose."}]});
    assert_eq!(responses_room(&body, 100), Some((96, false)));
    let mixed = json!({"input":[{"role":"user","content":"pad\nexample\n".repeat(100)}]});
    assert_eq!(responses_room(&mixed, 1000), Some((600, true)));
}
