//! One read-only settings snapshot for the working directory of a session.
use super::{merge, needs_trust, trusted};
use serde_json::{Value, json};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// A resource-free directory needs no approval in the reference. This is
/// distinct from permission to load files which appear after the check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectTrust {
    NotRequired,
    Approved,
    Denied,
}

pub struct Profile {
    pub project: ProjectTrust,
    pub settings: Value,
    /// Invalid scopes are nonfatal. Keep only paths for the caller's warning.
    pub ignored: Vec<PathBuf>,
    /// The `toolPolicy` value of the global settings and of the trusted
    /// project's, each as written and None when the key is absent. Kept
    /// apart because a project may only tighten the policy
    /// (settings_manager.py:787-813), which the merged settings cannot show.
    pub tool_policy: [Option<Value>; 2],
    /// The global settings alone, before any project's.
    pub personal: Value,
}

fn document(path: &Path, ignored: Option<&mut Vec<PathBuf>>) -> Result<Value, &'static str> {
    use std::io::Read;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    // A policy refresh can run under the session writer lock. Never
    // wait for a FIFO peer, including a replacement between stat and open.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    if fs::metadata(path).is_ok_and(|m| !m.is_file()) {
        return Err("expected a regular file");
    }
    let result = match options.open(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(json!({})),
        Err(_) => Err("cannot read file"),
        Ok(mut file) => {
            if !file.metadata().is_ok_and(|m| m.is_file()) {
                return Err("expected a regular file");
            }
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|_| "cannot read file")
                .and_then(|_| {
                    serde_json::from_slice::<Value>(&bytes)
                        .ok()
                        .filter(Value::is_object)
                        .ok_or("expected a JSON object")
                })
        }
    };
    match (result, ignored) {
        (Err(_), Some(paths)) => {
            paths.push(path.to_owned());
            Ok(json!({}))
        }
        (result, _) => result,
    }
}

impl Profile {
    /// The caller supplies the resolved session directory and agent root.
    /// As in project_trust.py:177-207, only the global scope can supply the
    /// default decision. Never consult the project's settings to admit it.
    pub fn load(
        home: Option<&Path>,
        agent: Option<&Path>,
        cwd: &Path,
        approval: Option<bool>,
    ) -> Result<Self, &'static str> {
        let mut ignored = Vec::new();
        let global = match agent {
            Some(a) => document(&a.join("settings.json"), Some(&mut ignored))?,
            None => json!({}),
        };
        let decision = match approval {
            Some(answer) => Some(answer),
            None if home.is_some_and(|h| !needs_trust(cwd, h)) => None,
            None => {
                let saved = match agent {
                    Some(a) => trusted(cwd, &document(&a.join("trust.json"), None)?)?,
                    None => None,
                };
                Some(saved.unwrap_or_else(|| global["defaultProjectTrust"] == "always"))
            }
        };
        let project = match decision {
            Some(true) => ProjectTrust::Approved,
            Some(false) => ProjectTrust::Denied,
            None => ProjectTrust::NotRequired,
        };
        let overlay = if project == ProjectTrust::Approved {
            document(&cwd.join(".waing/settings.json"), Some(&mut ignored))?
        } else {
            json!({})
        };
        let tool_policy = [global.get("toolPolicy").cloned(), overlay.get("toolPolicy").cloned()];
        Ok(Self {
            project,
            settings: merge(global.clone(), &overlay),
            ignored,
            tool_policy,
            personal: global,
        })
    }
}

// Python int(value, 10) accepts decimal digits from any script and a
// single underscore between adjacent digits. Invalid and negative values
// both resolve to zero in app.py:96–101.
fn retry_decimal(text: &str) -> Option<u64> {
    // Unicode 15.1, as in Python 3.13. Each Nd block is ten digits.
    // Generated with unicodedata.decimal(chr(n), -1) == 0.
    const ZEROES: &[u32] = &[
        0x30, 0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66, 0xbe6, 0xc66, 0xce6, 0xd66,
        0xde6, 0xe50, 0xed0, 0xf20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90,
        0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0, 0xaa50, 0xabf0,
        0xff10, 0x104a0, 0x10d30, 0x11066, 0x110f0, 0x11136, 0x111d0, 0x112f0, 0x11450, 0x114d0,
        0x11650, 0x116c0, 0x11730, 0x118e0, 0x11950, 0x11c50, 0x11d50, 0x11da0, 0x11f50, 0x16a60,
        0x16ac0, 0x16b50, 0x1d7ce, 0x1d7d8, 0x1d7e2, 0x1d7ec, 0x1d7f6, 0x1e140, 0x1e2f0, 0x1e4f0,
        0x1e950, 0x1fbf0,
    ];
    let text = text.trim();
    let mut value = 0u64;
    let mut after_digit = false;
    for ch in text.strip_prefix('+').unwrap_or(text).chars() {
        if ch == '_' && after_digit {
            after_digit = false;
            continue;
        }
        let n = ch as u32;
        let i = ZEROES.partition_point(|&zero| zero <= n).checked_sub(1)?;
        let digit = n - ZEROES[i];
        if digit > 9 {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u64::from(digit))?;
        after_digit = true;
    }
    after_digit.then_some(value)
}

/// The defaults come from SettingsManager.get_retry_settings. app.py:68-85
/// then coerces supplied numbers with int() and clamps negatives to zero.
pub fn session_retry(settings: &Value) -> (usize, u64) {
    let retry = &settings["retry"];
    let enabled = match &retry["enabled"] {
        Value::Null => true,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    };
    let number = |key: &str, default| match retry.get(key) {
        None => default,
        Some(Value::String(s)) => retry_decimal(s).unwrap_or(0),
        Some(Value::Number(n)) => n
            .as_u64()
            .unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as u64),
        Some(Value::Bool(b)) => u64::from(*b),
        _ => 0,
    };
    let attempts = if enabled { number("maxRetries", 3) } else { 0 };
    (
        usize::try_from(attempts).unwrap_or(usize::MAX),
        number("baseDelayMs", 2000),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mixed_decimal_scripts_and_invalid_separators_match_python() {
        for (attempts, delay, expected) in [
            ("  +٢_３ ", "00_4", (23, 4)),
            ("2__3", "_99", (0, 0)),
            ("³", "09_", (0, 0)),
            ("-1", "+_1", (0, 0)),
        ] {
            let settings = json!({"retry":{"maxRetries":attempts,"baseDelayMs":delay}});
            assert_eq!(session_retry(&settings), expected);
        }
    }

    // Same inputs as ai.env_config.load_model_config("WAING_WORKER_LLM",
    // worker_conf) with the process environment cleared except for MODEL.
    #[test]
    fn worker_environment_matches_clean_and_overridden_python_profiles() {
        use crate::config::{environment, selection};
        let prefix = "WAING_WORKER_LLM";
        let clean = selection(prefix, &environment("", &[]));
        assert_eq!(clean.provider, "openrouter");
        assert_eq!(clean.model.as_deref(), Some("moonshotai/kimi-k2.6"));
        assert!(!clean.enabled);
        let file = "WAING_WORKER_LLM_MODEL=file\nWAING_WORKER_LLM_PROVIDER=OpenAI\nWAING_WORKER_LLM_ENABLED=on\n";
        let old = selection(
            prefix,
            &environment(file, &[("WAING_WORKER_LLM_MODEL", "gpt-5.4")]),
        );
        assert_eq!(old.provider, "openai");
        assert_eq!(old.model.as_deref(), Some("gpt-5.4"));
        assert!(old.enabled);
    }

    // Captured using the Python SettingsManager.create + resolve_project_trust
    // (no UI), set_project_trusted and app._resolve_session_retry_settings.
    #[test]
    fn clean_and_old_profiles_match_python_without_rewriting_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let cwd = home.join("repo");
        fs::create_dir(&cwd).unwrap();
        let clean = super::super::agent_dir(&home, None);
        let profile = Profile::load(Some(&home), Some(&clean), &cwd, None).unwrap();
        assert_eq!(profile.project, ProjectTrust::NotRequired);
        assert_eq!(profile.settings, json!({}));
        assert_eq!(session_retry(&profile.settings), (3, 2000));
        assert!(!home.join(".waing").exists());

        let agent = super::super::agent_dir(&home, Some("~/old/agent"));
        let project = cwd.join(".waing");
        fs::create_dir_all(&agent).unwrap();
        fs::create_dir(&project).unwrap();
        let global = r#"{"queueMode":"all","websockets":false,"defaultProjectTrust":"always","retry":{"maxRetries":"2","baseDelayMs":22,"maxDelayMs":900}}"#;
        fs::write(agent.join("settings.json"), global).unwrap();
        fs::write(
            project.join("settings.json"),
            r#"{"retry":{"baseDelayMs":"7"}}"#,
        )
        .unwrap();
        let load = |flag| Profile::load(Some(&home), Some(&agent), &cwd, flag).unwrap();
        let old = load(None);
        assert_eq!(old.project, ProjectTrust::Approved);
        assert_eq!(
            old.settings,
            json!({
                "defaultProjectTrust":"always",
                "retry":{"maxRetries":"2","baseDelayMs":"7","provider":{"maxRetryDelayMs":900}},
                "steeringMode":"all","transport":"sse"
            })
        );
        assert_eq!(session_retry(&old.settings), (2, 7));
        // The person's own file alone, whatever the project adds.
        assert_eq!(session_retry(&old.personal), (2, 22));
        fs::write(
            agent.join("trust.json"),
            json!({(home.to_str().unwrap()):true,(cwd.to_str().unwrap()):false}).to_string(),
        )
        .unwrap();
        let denied = load(None);
        assert_eq!(denied.project, ProjectTrust::Denied);
        assert_eq!(session_retry(&denied.settings), (2, 22));
        assert_eq!(load(Some(true)).settings, old.settings);
        assert_eq!(
            fs::read_to_string(agent.join("settings.json")).unwrap(),
            global
        );
    }

    #[test]
    fn malformed_trust_cannot_fall_back_to_always() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        let agent = cwd.join(".waing/agent");
        fs::create_dir_all(&agent).unwrap();
        fs::write(
            agent.join("settings.json"),
            r#"{"defaultProjectTrust":"always"}"#,
        )
        .unwrap();
        fs::write(cwd.join(".waing/settings.json"), "{").unwrap();
        fs::write(agent.join("trust.json"), r#"{"bad":1}"#).unwrap();
        assert!(Profile::load(Some(cwd), Some(&agent), cwd, None).is_err());
        let denied = Profile::load(Some(cwd), Some(&agent), cwd, Some(false)).unwrap();
        assert_eq!(denied.project, ProjectTrust::Denied);
        assert!(denied.ignored.is_empty());
    }
}
