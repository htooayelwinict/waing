//! Shared image representation for result admission and SDK projections.
pub const FRAME: usize = 1 << 20;
use serde::ser::{SerializeMap, Serializer};
use serde_json::{Value, json};
use std::io::{self, Write};

const MEDIA_BYTES: usize = 5 * 1024 * 1024;
pub const TOOL_OUTPUT_FRAME_FALLBACK: &str = "[Tool output exceeded the frame limit]";

pub enum ScreenedBlock<'a> {
    Plain(&'a Value),
    Image(Image<'a>),
    OmittedImage,
}

/// Screen the final tool blocks without copying payloads or changing the source.
/// Only admitted image payloads are excluded from the serialized frame budget.
pub fn screen_tool_blocks(blocks: &[Value]) -> Option<Vec<ScreenedBlock<'_>>> {
    let mut media_bytes = MEDIA_BYTES;
    let mut nodes = FRAME - 1; // The enclosing array is one node.
    let mut frame = FrameBudget(FRAME);
    let mut screened = Vec::new();
    frame.write_all(b"[").ok()?;
    for block in blocks {
        if !screened.is_empty() {
            frame.write_all(b",").ok()?;
        }
        let entry = if block["type"] == "image" {
            if let Some(image) = Image::parse(block, media_bytes) {
                media_bytes -= image.decoded_len;
                ScreenedBlock::Image(image)
            } else {
                ScreenedBlock::OmittedImage
            }
        } else {
            ScreenedBlock::Plain(block)
        };
        match &entry {
            ScreenedBlock::Plain(value) => {
                if !fits_structure(value, 63, &mut nodes) {
                    return None;
                }
                serde_json::to_writer(&mut frame, value).ok()?;
            }
            ScreenedBlock::Image(image) => {
                if !fits_structure(block, 63, &mut nodes) {
                    return None;
                }
                let fields = block.as_object()?;
                let mut serializer = serde_json::Serializer::new(&mut frame);
                let mut map = serializer.serialize_map(Some(fields.len())).ok()?;
                for (key, value) in fields {
                    if key == "data" {
                        map.serialize_entry(key, image.header).ok()?;
                    } else {
                        map.serialize_entry(key, value).ok()?;
                    }
                }
                map.end().ok()?;
            }
            ScreenedBlock::OmittedImage => {
                let omitted = omitted_tool_image();
                if !fits_structure(&omitted, 63, &mut nodes) {
                    return None;
                }
                serde_json::to_writer(&mut frame, &omitted).ok()?;
            }
        }
        screened.push(entry);
    }
    frame.write_all(b"]").ok()?;
    Some(screened)
}

pub fn omitted_tool_image() -> Value {
    json!({"type":"text","text":"[Tool image omitted: invalid image or size limit exceeded]"})
}

pub fn tool_text_fits(text: &str) -> bool {
    // The loop publishes legacy text as one ordinary tool-result block.
    const TEXT_BLOCK_ENVELOPE: usize = br#"[{"type":"text","text":}]"#.len();
    serde_json::to_writer(FrameBudget(FRAME - TEXT_BLOCK_ENVELOPE), text).is_ok()
}

pub fn value_fits_frame(value: &Value) -> bool {
    let mut nodes = FRAME;
    fits_structure(value, 64, &mut nodes)
        && serde_json::to_writer(FrameBudget(FRAME), value).is_ok()
}

// Bound the number of nodes and leave half of the decoder's depth for the
// enclosing message, conversation and checkpoint.
fn fits_structure(value: &Value, depth: usize, nodes: &mut usize) -> bool {
    let Some(remaining) = nodes.checked_sub(1) else {
        return false;
    };
    *nodes = remaining;
    match value {
        Value::Array(items) => {
            depth > 0 && items.iter().all(|v| fits_structure(v, depth - 1, nodes))
        }
        Value::Object(fields) => {
            depth > 0 && fields.values().all(|v| fits_structure(v, depth - 1, nodes))
        }
        _ => true,
    }
}

// Count escaped JSON bytes without building an encoded body.
struct FrameBudget(usize);

impl Write for FrameBudget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or(io::ErrorKind::WriteZero)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Image<'a> {
    mime: &'a str,
    payload: &'a str,
    header: &'a str,
    decoded_len: usize,
}

impl<'a> Image<'a> {
    pub fn parse(block: &'a Value, max_bytes: usize) -> Option<Self> {
        if block["type"] != "image" {
            return None;
        }
        let data = block["data"].as_str()?;
        let (mime, payload, header) = if let Some(url) = data.strip_prefix("data:") {
            let (media_type, payload) = url.split_once(";base64,")?;
            let mut parts = media_type.split(';');
            let mime = parts.next()?;
            if !parts.all(parameter_assignment) {
                return None;
            }
            (mime, payload, &data[..data.len() - payload.len()])
        } else {
            let mime = block
                .get("mime_type")
                .or_else(|| block.get("mimeType"))?
                .as_str()?;
            (mime, data, "")
        };
        let subtype = mime.strip_prefix("image/")?;
        if subtype.is_empty()
            || !subtype
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'))
        {
            return None;
        }
        let unpadded = payload.trim_end_matches('=');
        let remainder = unpadded.len() % 4;
        let padding = payload.len() - unpadded.len();
        let decoded_len = unpadded.len() - unpadded.len().div_ceil(4);
        if unpadded.is_empty()
            || remainder == 1
            || (padding != 0 && (padding > 2 || remainder + padding != 4))
            || decoded_len > max_bytes
            || !unpadded.bytes().all(|byte| sextet(byte).is_some())
        {
            return None;
        }
        let last = sextet(*unpadded.as_bytes().last()?)?;
        if (remainder == 2 && last & 0x0f != 0) || (remainder == 3 && last & 0x03 != 0) {
            return None;
        }
        Some(Self {
            mime,
            payload,
            header,
            decoded_len,
        })
    }

    pub fn mime(&self) -> &'a str {
        self.mime
    }

    pub fn payload(&self) -> &'a str {
        self.payload
    }

    pub fn decoded(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.decoded_len);
        let (mut bits, mut count) = (0u16, 0);
        for byte in self.payload.trim_end_matches('=').bytes() {
            let digit = sextet(byte).expect("validated base64 digit");
            bits = (bits << 6) | u16::from(digit);
            count += 6;
            if count >= 8 {
                count -= 8;
                bytes.push((bits >> count) as u8);
            }
        }
        bytes
    }
}

fn parameter_assignment(parameter: &str) -> bool {
    let Some((name, value)) = parameter.split_once('=') else {
        return false;
    };
    if name.is_empty() || !name.bytes().all(parameter_token) || value.is_empty() {
        return false;
    }
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        if parameter_token(byte) {
            continue;
        }
        if byte != b'%' {
            return false;
        }
        let (Some(high), Some(low)) = (
            bytes.next().and_then(|b| char::from(b).to_digit(16)),
            bytes.next().and_then(|b| char::from(b).to_digit(16)),
        ) else {
            return false;
        };
        let escaped = high * 16 + low;
        if escaped < 0x20 || escaped == 0x7f {
            return false;
        }
    }
    true
}

fn parameter_token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!$&'*+-.^_~".contains(&byte)
}

fn sextet(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}
