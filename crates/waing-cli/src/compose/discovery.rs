//! Session resources in Python resource_candidates.py order: configured
//! packages, user, trusted project, settings, CLI, then built-in defaults.
use super::{
    Chat, Features, Loaded, Path, PathBuf, Source, Value, config, home, packaged, resources,
    skill_name,
};
use resources::{Candidate, Kind, Scope};
use std::{collections::HashSet, sync::Arc};

pub(crate) struct Skill {
    pub name: String,
    pub path: PathBuf,
    pub allowed: Vec<String>,
    pub(super) description: String,
    pub(super) hidden: bool,
}
/// The validated file from this generation, never reopened by a spawn.
pub(crate) struct Role {
    pub data: Value,
    pub name: String,
    pub path: PathBuf,
}
/// Snapshot data only. Never retain parser messages or the input document
/// with a diagnostic (agent_roles.py:175-196).
#[derive(Debug)]
pub(crate) struct RoleDiagnostic {
    pub code: &'static str,
    pub source: PathBuf,
    pub message: String,
}

#[derive(Default)]
pub(crate) struct Resources {
    pub diagnostics: Vec<RoleDiagnostic>,
    pub skills: Vec<Skill>,
    pub roles: Vec<Role>,
    pub refused_schemas: HashSet<String>,
}

impl Chat<'_> {
    /// Keep a generation alive without holding the lock during a tool.
    pub(crate) fn resources(&self) -> Arc<Resources> {
        self.bound
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .resources
            .clone()
    }
}

impl Source {
    pub(super) fn files(&self, packages: Option<&Loaded>, kind: Kind) -> Vec<(PathBuf, Scope)> {
        let (label, args): (_, &[String]) = match kind {
            Kind::Skills => ("skills", &self.named),
            Kind::Prompts => ("prompts", &self.templates),
            Kind::Roles => ("roles", &[]),
            Kind::Themes => ("themes", &[]),
        };
        let mut files: Vec<_> = packages
            .iter()
            .flat_map(|p| p.host().candidates(kind))
            .map(|c| (c.path, c.scope))
            .collect();
        let mut roots = vec![];
        // Match packages/selection.rs. Resolve the agent directory before
        // appending the resource kind so a linked kind cannot bypass trust.
        if let Some(agent) = self.agent.as_ref().and_then(|dir| dir.canonicalize().ok()) {
            roots.push((agent.join(label), Scope::Global));
        }
        if self.project {
            roots.push((self.cwd.join(".waing").join(label), Scope::Project));
        }
        for name in self
            .settings
            .paths(label)
            .into_iter()
            .chain(args.iter().map(String::as_str))
        {
            let path = match home() {
                Some(home) if !name.is_empty() => config::agent_dir(&home, Some(name)),
                _ => PathBuf::from(name),
            };
            roots.push((self.cwd.join(path), Scope::Temporary));
        }
        if kind == Kind::Roles
            && let Some(shipped) = packaged()
        {
            roots.push((shipped.join(label), Scope::Packaged));
        }
        for (root, scope) in roots {
            let paths = if scope == Scope::Temporary && kind == Kind::Skills && root.is_file() {
                // An explicit skill need not have an extension (skills.py:85).
                root.canonicalize().into_iter().collect()
            } else {
                resources::discover(&root, kind, scope, self.project, false).unwrap_or_default()
            };
            for file in paths {
                // Match packages/selection.rs even without a package store.
                if !self.project
                    && scope == Scope::Global
                    && file.starts_with(&self.cwd)
                    && !file.starts_with(&root)
                {
                    continue;
                }
                files.push((file, scope));
            }
        }
        let mut seen = HashSet::new();
        files.retain(|(path, _)| seen.insert(path.clone()) && path.is_file());
        files
    }
    pub(super) fn given(&self, packages: Option<&Loaded>) -> Vec<String> {
        self.files(packages, Kind::Skills)
            .into_iter()
            .filter_map(|(path, _)| path.into_os_string().into_string().ok())
            .collect()
    }
    pub(super) fn roles(&self, packages: Option<&Loaded>) -> (Vec<Role>, Vec<RoleDiagnostic>, HashSet<String>) {
        let mut refused_schemas = HashSet::new();
        let mut diagnostics = Vec::new();
        let mut definitions = std::collections::HashMap::new();
        let candidates: Vec<_> = self
            .files(packages, Kind::Roles)
            .into_iter()
            .filter_map(|(path, scope)| {
                let source = path.canonicalize().unwrap_or_else(|_| path.clone());
                let data = std::fs::read(&path)
                    .map_err(|_| "OSError")
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).map_err(|_| "JSONDecodeError"));
                match data.and_then(|data| {
                    let Some(name) = role_name(&data) else {
                        // Invalid schemas are not role candidates. Remember just
                        // their names so a spawn cannot silently run untyped.
                        if (self.project || scope != Scope::Project)
                            && (data.get("resultSchema").is_some() || data.get("resultTransport").is_some())
                            && let Some(name) = data["name"].as_str()
                            && name.len() <= 64
                        {
                            refused_schemas.insert(name.to_owned());
                        }
                        return Err("ValueError");
                    };
                    let candidate = Candidate::new(name, scope, path.clone());
                    definitions.insert(path, data);
                    Ok(candidate)
                }) {
                    Ok(candidate) => Some(candidate),
                    Err(kind) => {
                        let name = source.file_name().unwrap_or_default().to_string_lossy();
                        diagnostics.push(RoleDiagnostic {
                            code: "invalid_agent_role",
                            message: format!("invalid agent role {name}: {kind}"),
                            source,
                        });
                        None
                    }
                }
            })
            .collect();
        let mut roles: Vec<_> = resources::roles(&candidates, self.project, false)
            .into_iter()
            .map(|c| Role {
                data: definitions.remove(&c.path).expect("validated role candidate"),
                name: c.name.clone(),
                path: c.path.clone(),
            })
            .collect();
        roles.sort_by(|a, b| a.name.cmp(&b.name));
        (roles, diagnostics, refused_schemas)
    }
}

// agent_roles.py validates each file before scope priority is applied.
// The strict supported result-schema subset is checked before admission.
fn role_name(data: &Value) -> Option<&str> {
    let name = data.get("name")?.as_str()?;
    if name.len() > 64
        || !name.as_bytes().first()?.is_ascii_lowercase()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    let tool_call = data.get("resultTransport").and_then(Value::as_str) == Some("tool_call");
    if tool_call && !data.get("resultSchema")?.is_object() {
        return None;
    }
    for (key, value) in data.as_object()? {
        let valid = match key.as_str() {
            "name" | "description" => value.is_string(),
            "modelRole" => matches!(value.as_str(), Some("worker" | "reviewer")),
            "canSpawn" => value.is_boolean(),
            "maxDepth" => matches!(value.as_u64(), Some(0 | 1)),
            "defaultTimeoutSeconds" => matches!(value.as_u64(), Some(1..=3600)),
            "artifactPolicy" => matches!(
                value.as_str(),
                Some("none" | "declared" | "declared_and_trace")
            ),
            "resultTransport" => tool_call || value == "final_response",
            "allowedTools" | "allowedEffects" if value.is_null() => true,
            "allowedTools" | "allowedEffects" | "context" | "skills" => {
                let mut seen = HashSet::new();
                for entry in value.as_array()? {
                    let word = entry.as_str()?;
                    if word.is_empty() || !seen.insert(word) {
                        return None;
                    }
                    match key.as_str() {
                        "allowedEffects"
                            if !matches!(word, "read" | "write" | "execute" | "network") =>
                        {
                            return None;
                        }
                        "context" | "skills"
                            if word.starts_with(['/', '\\'])
                                || word.split(['/', '\\']).any(|part| part == "..") =>
                        {
                            return None;
                        }
                        _ => {}
                    }
                }
                true
            }
            "resultSchema" => {
                value.is_null()
                    || (value.is_object()
                        && schema_bounds(value, tool_call, 0)
                        && value.to_string().len() <= 65536)
            }
            _ => false,
        };
        if !valid {
            return None;
        }
    }
    Some(name)
}

fn schema_bounds(value: &Value, tool_call: bool, depth: usize) -> bool {
    match value {
        Value::Array(a) => depth < 32 && a.iter().all(|v| schema_bounds(v, tool_call, depth + 1)),
        Value::Object(m) => {
            depth < 32
                && m.iter().all(|(key, v)| {
                    !(tool_call
                        && matches!(
                            key.as_str(),
                            "$ref"
                                | "$dynamicRef"
                                | "$recursiveRef"
                                | "$id"
                                | "$anchor"
                                | "$dynamicAnchor"
                        ))
                        && schema_bounds(v, tool_call, depth + 1)
                })
        }
        _ => true,
    }
}

pub(super) fn skills(given: &[&str], shipped: Option<&Path>, features: &Features) -> Vec<Skill> {
    let extra = features
        .parts
        .iter()
        .flat_map(|p| p.skills())
        .chain(shipped.map(|dir| dir.join("skills")))
        .flat_map(|root| {
            resources::discover(&root, Kind::Skills, Scope::Packaged, true, false)
                .unwrap_or_default()
        });
    let mut found = vec![];
    let mut files = HashSet::new();
    let mut names = HashSet::new();
    for path in given.iter().map(PathBuf::from).chain(extra) {
        if !files.insert(path.clone()) || !path.is_file() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(meta) = resources::frontmatter(&text) else {
            continue;
        };
        let name = meta
            .name
            .or_else(|| path.parent()?.file_name()?.to_str().map(str::to_owned))
            .unwrap_or_default();
        if !skill_name(&name)
            || meta.description.trim().is_empty()
            || meta.description.chars().count() > 1024
            || !names.insert(name.clone())
        {
            continue;
        }
        found.push(Skill {
            name,
            path,
            description: meta.description,
            allowed: meta.allowed,
            hidden: meta.hidden,
        });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::super::{Plan, Settings, tests::bare};
    use super::*;
    use serde_json::json;
    use waing_host::automation::Packages;

    // tests/test_resource_agent_role_loader.py:45-66. One diagnostic in
    // each generation, never the parser input or a duplicate on reload.
    #[test]
    fn invalid_agent_role_reports_only_its_resolved_source_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut plan = bare(Features::default());
        plan.source.agent = Some(dir.path().to_owned());
        plan.source.project = false;
        let root = dir.path().join("roles");
        std::fs::create_dir(&root).unwrap();
        let broken = root.join("broken.json");
        std::fs::write(&broken, r#"{"name":"secret-role","description":"DO_NOT_LEAK""#).unwrap();
        std::fs::write(root.join("valid.json"), r#"{"name":"control"}"#).unwrap();
        for _ in 0..2 {
            plan.extensions().unwrap().reload().unwrap();
            let bound = plan.bound.read().unwrap();
            let snapshot = &bound.resources;
            assert!(snapshot.roles.iter().any(|r| r.name == "control"));
            assert!(!snapshot.roles.iter().any(|r| r.name == "secret-role"));
            let diagnostics = &snapshot.diagnostics;
            assert_eq!(diagnostics.len(), 1);
            let issue = &diagnostics[0];
            assert_eq!(issue.code, "invalid_agent_role");
            assert_eq!(issue.source, broken.canonicalize().unwrap());
            assert_eq!(issue.message, "invalid agent role broken.json: JSONDecodeError");
            let rendered = format!("{issue:?}");
            assert!(!rendered.contains("DO_NOT_LEAK") && !rendered.contains("secret-role"));
        }
    }

    #[test]
    fn invalid_role_fields_do_not_reserve_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut plan = bare(Features::default());
        plan.source.agent = Some(dir.path().canonicalize().unwrap());
        plan.source.project = false;
        let root = dir.path().join("roles");
        std::fs::create_dir(&root).unwrap();
        for (i, mut data) in [
            json!({"unknown": true}),
            json!({"description": false}),
            json!({"canSpawn": 1}),
            json!({"maxDepth": 2}),
            json!({"allowedTools": ["read", "read"]}),
            json!({"allowedEffects": ["install"]}),
            json!({"skills": ["../x"]}),
            json!({"context": ["/file"]}),
            json!({"defaultTimeoutSeconds": 0}),
            json!({"artifactPolicy": "all"}),
            json!({"resultTransport": "tool_call"}),
            json!({"resultSchema": []}),
            json!({"resultTransport": "tool_call", "resultSchema": {"$ref":"#"}}),
        ]
        .into_iter()
        .enumerate()
        {
            data["name"] = json!(format!("invalid_{i}"));
            std::fs::write(root.join(format!("{i}.json")), data.to_string()).unwrap();
        }
        std::fs::write(root.join("valid.json"), r#"{"name":"control"}"#).unwrap();
        let (roles, _, _) = plan.source.roles(None);
        assert!(roles.iter().any(|r| r.name == "control"));
        assert!(!roles.iter().any(|r| r.name.starts_with("invalid_")));
    }

    #[test]
    fn chat_resources_keep_hidden_skills_and_reload_role_winners() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap();
        let mut plan = bare(Features::default());
        let write = |path: &str, body: &str| {
            let path = repo.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        for path in [
            "agent/roles/global.json",
            "extra.json",
            ".waing/roles/a.json",
            ".waing/roles/b.json",
        ] {
            write(path, r#"{"name":"reviewer"}"#);
        }
        write("agent/roles/broken.json", "{");
        write("agent/roles/other.json", r#"{"name":"other"}"#);
        write(
            ".waing/roles/other.json",
            r#"{"name":"other","modelRole":"bad"}"#,
        );
        write(
            "agent/skills/coordination/SKILL.md",
            "---\ndescription: Built in\nallowed-tools: read, grep read\n---\nBody",
        );
        write(
            "agent/skills/hidden/SKILL.md",
            "---\ndescription: Private\ndisable-model-invocation: on\nallowed-tools: [read, ' grep ', null, true, read, '']\n---\nPrivate",
        );
        write(
            "agent/skills/demo/SKILL.md",
            "---\ndescription: Own\n---\nOriginal",
        );
        write(
            ".waing/skills/demo/SKILL.md",
            "---\ndescription: Project\n---\nShadowed",
        );
        plan.source.cwd = repo.clone();
        plan.source.agent = Some(repo.join("agent"));
        plan.source.settings =
            Settings::plain(json!({"roles":["extra.json"],"enableSkillCommands":false}));
        let snapshot = |plan: &Plan<'_>| {
            Chat {
                id: "s",
                file: None,
                cwd: &repo,
                secret: None,
                child: &plan.child,
                held: [&plan.secrets, &plan.protected],
                bound: &plan.bound,
            }
            .resources()
        };
        plan.extensions().unwrap().reload().unwrap();
        let first = snapshot(&plan);
        let winner = |loaded: &Resources| {
            loaded
                .roles
                .iter()
                .find(|r| r.name == "reviewer")
                .unwrap()
                .path
                .clone()
        };
        assert_eq!(winner(&first), repo.join("extra.json"));
        for skill in ["coordination", "hidden"] {
            let found = first.skills.iter().find(|s| s.name == skill).unwrap();
            assert_eq!(found.allowed, ["read", "grep"]);
            assert!(plan.expand(&format!("/skill:{skill}")).is_none());
        }
        assert!(plan.expand("/skill:demo").is_none());
        plan.source.project = true;
        plan.source.settings.0["enableSkillCommands"] = json!(true);
        plan.extensions().unwrap().reload().unwrap();
        let second = snapshot(&plan);
        assert_eq!(
            second
                .roles
                .iter()
                .find(|r| r.name == "other")
                .unwrap()
                .path,
            repo.join("agent/roles/other.json")
        );
        assert_eq!(winner(&second), repo.join(".waing/roles/a.json"));
        assert_eq!(winner(&first), repo.join("extra.json"));
        assert_eq!(
            second.roles.iter().filter(|r| r.name == "reviewer").count(),
            1
        );
        assert!(plan.expand("/skill:demo").unwrap().contains("Original"));
        assert!(plan.expand("/skill:hidden").is_none());
        assert!(plan.expand("/skill:coordination").is_none());
    }
}
