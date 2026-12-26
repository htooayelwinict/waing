//! The evidence server emits text and a public JSON object. Only these two
//! representations are accepted. Never copy result metadata supplied by a server.
use super::*;
use std::io::Write;

const INLINE_BYTES: usize = 50 * 1024;
const INLINE_LINES: usize = 2_000;
const PREVIEW: usize = 4_096;

impl Research {
    pub(super) fn render(
        &self,
        chat: &Chat<'_>,
        op: &Operation,
        raw: Value,
    ) -> Result<ToolOutcome, ()> {
        let is_error = match raw.get("isError") {
            None => false,
            Some(v) => v.as_bool().ok_or(())?,
        };
        let export = op.name == "export";
        let (mut text, structured) = project(raw, export)?;
        let keys = chat.keys();
        for key in chat
            .secret
            .into_iter()
            .chain(keys.iter().map(String::as_str))
        {
            if !key.is_empty() {
                text = text.replace(key, "[redacted]");
            }
        }
        let mut marker = json!({
            "isError":is_error, "hasStructuredContent":structured, "spilled":false
        });
        if export {
            marker["omittedResultPaths"] = json!(["page"]);
        }
        let truncated = match (
            text.len() > INLINE_BYTES,
            text.split('\n').count() > INLINE_LINES,
        ) {
            (false, false) => return Ok(marked(op.name, text, marker)),
            (true, false) => "bytes",
            (false, true) => "lines",
            (true, true) => "bytes+lines",
        };
        // The private copy lives only as long as this session's feature.
        let mut file = tempfile::Builder::new()
            .prefix("waing-mcp-")
            .suffix(".txt")
            .tempfile()
            .map_err(|_| ())?;
        file.write_all(text.as_bytes()).map_err(|_| ())?;
        let name = file.path().file_name().and_then(|n| n.to_str()).ok_or(())?;
        marker["spilled"] = json!(true);
        marker["spillPath"] = json!(file.path().to_str().ok_or(())?);
        marker["truncatedBy"] = json!(truncated);
        if text.len() > PREVIEW {
            text.truncate(text.floor_char_boundary(PREVIEW));
            text.push('…');
        }
        let preview = format!(
            "MCP output exceeded the inline {truncated} limit. Full output retained as {name}.\nPreview:\n{text}"
        );
        self.spills
            .lock()
            .map_err(|_| ())?
            .push(file.into_temp_path());
        Ok(marked(op.name, preview, marker))
    }
}

fn project(mut raw: Value, export: bool) -> Result<(String, bool), ()> {
    let structured = raw
        .as_object_mut()
        .ok_or(())?
        .shift_remove("structuredContent")
        .filter(|v| !v.is_null());
    let mut texts = Vec::new();
    for block in raw["content"].as_array().ok_or(())? {
        if block["type"] != "text" {
            return Err(());
        }
        texts.push(block["text"].as_str().ok_or(())?);
    }
    // Never pass the original export text through, even when it disagrees with
    // the structured result. Remove the page before constructing any preview.
    if export {
        let source = structured.or_else(|| texts.iter().find_map(|s| serde_json::from_str(s).ok()));
        let Some(mut object) = source.filter(|v| v.is_object()) else {
            return Ok((
                "MCP facade omitted unstructured result content.".into(),
                false,
            ));
        };
        object.as_object_mut().ok_or(())?.shift_remove("page");
        object.sort_all_objects();
        return Ok((object.to_string(), true));
    }
    let encoded;
    if let Some(mut object) = structured {
        if !object.is_object() {
            return Err(());
        }
        if !texts
            .iter()
            .any(|text| serde_json::from_str::<Value>(text).ok().as_ref() == Some(&object))
        {
            object.sort_all_objects();
            encoded = object.to_string();
            texts.push(&encoded);
        }
        return Ok((texts.join("\n"), true));
    }
    if texts.is_empty() {
        texts.push("MCP tool returned no content.");
    }
    Ok((texts.join("\n"), false))
}
