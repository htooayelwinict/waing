use serde_json::Value;

/// The text signature the reference saves for an answer item
/// (`encode_text_signature`): the keys v, id, phase in that order, no spaces,
/// the ID escaped as Python's `json.dumps` escapes it. Written by hand because
/// `serde_json` writes the keys of a value sorted.
pub fn sign_text(id: &str, phase: Option<&str>) -> String {
    let mut quoted = String::new();
    for c in Value::from(id).to_string().chars() {
        if c.is_ascii() && c != '\u{7f}' {
            quoted.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                quoted.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    match phase.filter(|p| matches!(*p, "commentary" | "final_answer")) {
        Some(phase) => format!(r#"{{"v":1,"id":{quoted},"phase":"{phase}"}}"#),
        None => format!(r#"{{"v":1,"id":{quoted}}}"#),
    }
}
