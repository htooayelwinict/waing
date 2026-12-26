use serde_json::Value;

/// The pinned SDK validates optional fields in a legacy tools/list wire reply.
pub(super) fn valid_optional_metadata(tool: &Value) -> bool {
    optional(&tool["description"], Value::is_string)
        && optional(&tool["outputSchema"], valid_output_schema)
        && optional(&tool["annotations"], valid_annotations)
        && optional(&tool["_meta"], Value::is_object)
        && optional(&tool["execution"], valid_execution)
        && optional(&tool["icons"], |icons| {
            icons
                .as_array()
                .is_some_and(|icons| icons.iter().all(valid_icon))
        })
}

fn optional(value: &Value, valid: impl FnOnce(&Value) -> bool) -> bool {
    value.is_null() || valid(value)
}

fn valid_output_schema(schema: &Value) -> bool {
    schema["type"] == "object"
        && optional(&schema["$schema"], Value::is_string)
        && optional(&schema["properties"], |properties| {
            properties.as_object().is_some_and(|properties| {
                properties
                    .values()
                    .all(|property| property.is_object() || wire_bool(property))
            })
        })
        && optional(&schema["required"], strings)
}

fn valid_annotations(annotations: &Value) -> bool {
    annotations.is_object()
        && optional(&annotations["title"], Value::is_string)
        && [
            "readOnlyHint",
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
        ]
        .iter()
        .all(|hint| optional(&annotations[*hint], wire_bool))
}

fn valid_execution(execution: &Value) -> bool {
    execution.is_object()
        && optional(&execution["taskSupport"], |support| {
            matches!(
                support.as_str(),
                Some("forbidden" | "optional" | "required")
            )
        })
}

fn valid_icon(icon: &Value) -> bool {
    icon["src"].is_string()
        && optional(&icon["mimeType"], Value::is_string)
        && optional(&icon["sizes"], strings)
        && optional(&icon["theme"], |theme| {
            matches!(theme.as_str(), Some("dark" | "light"))
        })
}

fn strings(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
}

fn wire_bool(value: &Value) -> bool {
    match value {
        Value::Bool(_) => true,
        Value::Number(number) => matches!(number.as_f64(), Some(0.0 | 1.0)),
        Value::String(text) => [
            "0", "1", "f", "t", "false", "true", "n", "y", "no", "yes", "off", "on",
        ]
        .iter()
        .any(|word| text.eq_ignore_ascii_case(word)),
        _ => false,
    }
}
