//! Resolve a discovered definition against one turn, before admitting a child.
use serde_json::{Value, json};
use std::{io::Read, path::Path};
use waing_host::{
    delegation::tools::{Artifacts, ResultMode, Role, RolePolicy},
    files::Files,
    validation::ResultSchema,
};

/// subagent_roles.py:158-187. Read through the same confined filesystem
/// boundary as a local read, without page decorations or unbounded allocation.
fn context(path: &Path, data: &Value, keys: &[String]) -> String {
    let Some(root) = path.parent() else {
        return String::new();
    };
    let Ok(files) = Files::new(root) else {
        return String::new();
    };
    let mut remaining = 32768;
    let mut sections = Vec::new();
    for (field, kind) in [("skills", "skill"), ("context", "context")] {
        for item in data[field].as_array().into_iter().flatten() {
            let Some(entry) = item.as_str() else { continue };
            let mut bytes = Vec::new();
            let read = files.sources("read", &json!({"path":entry}), &|| false, &mut |file| {
                if !file.metadata().is_ok_and(|m| m.is_file()) {
                    return Ok(false);
                }
                Ok(file.take(65536).read_to_end(&mut bytes).is_ok())
            });
            if !matches!(read, Ok(true)) {
                continue;
            }
            let content = match std::str::from_utf8(&bytes) {
                Ok(text) => text,
                Err(e) if bytes.len() == 65536 && e.error_len().is_none() => {
                    std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap()
                }
                Err(_) => continue,
            };
            if keys
                .iter()
                .any(|key| !key.is_empty() && content.contains(key))
            {
                continue;
            }
            let content = content.replace("\r\n", "\n").replace('\r', "\n");
            let section: String = format!("Role {kind} ({entry}):\n")
                .chars()
                .chain(content.chars().take(16384))
                .take(remaining)
                .collect();
            remaining -= section.chars().count();
            sections.push(section);
            if remaining == 0 {
                return sections.join("\n\n");
            }
        }
    }
    sections.join("\n\n")
}

pub(super) fn resolve(path: &Path, data: &Value, active: &[String], keys: &[String]) -> Role {
    // The loader already checked the types and duplicate entries. Preserve
    // an explicit [] rather than defaulting it to the complete parent grant.
    let list = |field: &str| {
        data[field].as_array().map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
    };
    let schema = match &data["resultSchema"] {
        Value::Null => None,
        raw => match ResultSchema::new(raw) {
            Ok(schema) => Some(schema),
            Err(_) => return Role::Rejected("Unsupported result schema".into()),
        },
    };
    let result = match (data["resultTransport"].as_str(), schema) {
        (Some("tool_call"), Some(schema)) => ResultMode::Tool(schema),
        (Some("tool_call"), None) => return Role::Rejected("Unsupported result schema".into()),
        (_, schema) => ResultMode::Final(schema),
    };
    let artifacts = match data["artifactPolicy"].as_str() {
        Some("declared") => Artifacts::Declared,
        Some("declared_and_trace") => Artifacts::DeclaredAndTrace,
        _ => Artifacts::None,
    };
    Role::Validated(Box::new(RolePolicy {
        active: active.to_vec(),
        tools: list("allowedTools"),
        effects: list("allowedEffects"),
        seconds: data["defaultTimeoutSeconds"].as_u64().unwrap_or(1800) as u32,
        context: context(path, data, keys),
        reviewer: data["modelRole"] == "reviewer",
        artifacts,
        result,
    }))
}

/// The transport contract belongs to the frozen job, even across reloads.
/// See subagents.py:242-277.
pub(super) fn prompt(job: &waing_host::delegation::tools::Job) -> String {
    let mut prompt = job.context.clone();
    let Some(policy) = &job.policy else {
        return prompt;
    };
    let artifacts = if policy.artifacts == Artifacts::None {
        "Set artifacts to [] because this role does not retain declared files."
    } else {
        "Artifacts may list only declared workspace-relative UTF-8 regular files."
    };
    let contract = match &policy.result {
        ResultMode::Final(None) => return prompt,
        ResultMode::Final(Some(schema)) => format!(
            "Typed result contract:\n- The final response must be only one JSON object, without Markdown fences.\n- Use exactly {{\"summary\": string, \"output\": value, \"artifacts\": string[]}}.\n- output must satisfy the JSON Schema Draft 2020-12 schema below.\n- {artifacts}\nOutput schema: {}",
            schema.schema()
        ),
        ResultMode::Tool(_) => {
            let name = job
                .submission
                .as_ref()
                .expect("tool job has submission")
                .name();
            format!(
                "Typed result tool contract:\n- After the result is complete, call {name} exactly once.\n- Put the concise summary, typed output, and artifacts in the tool arguments.\n- {artifacts}\n- Make the result tool the only call in the terminal assistant message.\n- After an accepted submission, make no further tool call or analysis.\n- Do not print or fence a JSON envelope as final text."
            )
        }
    };
    if !prompt.is_empty() {
        prompt.push_str("\n\n");
    }
    prompt.push_str(&contract);
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_context_has_independent_character_caps_and_confined_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let folder = root.join("roles");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(root.join("outside"), "outside").unwrap();
        std::os::unix::fs::symlink(root.join("outside"), folder.join("link")).unwrap();
        std::fs::write(folder.join("private"), "synthetic-private-value").unwrap();
        std::fs::write(folder.join("guide"), "水".repeat(17000)).unwrap();
        std::fs::write(folder.join("note"), "b".repeat(17000)).unwrap();
        let data = json!({"skills":["link","private","guide"],"context":["note"]});
        let text = context(
            &folder.join("role.json"),
            &data,
            &["synthetic-private-value".into()],
        );
        let first = format!("Role skill (guide):\n{}", "水".repeat(16384));
        let next = "Role context (note):\n";
        let count = 32768 - first.chars().count() - next.len();
        assert_eq!(text, format!("{first}\n\n{next}{}", "b".repeat(count)));
    }
}
