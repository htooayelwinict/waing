//! Only reviewed, paired server and skill builds qualify. Neither project
//! configuration nor the environment can select or approve an executable.
use super::research::{self, SERVER, SKILL};
use crate::compose::{Context, Feature, Registered};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
};
use waing_host::{
    integrations::{config, proxy::Facade},
    resources,
};

type Pair = ([u8; 32], [u8; 32]);

// No package has passed the independent installed-browser gate yet. Only add
// an exact (self-contained executable, SKILL.md) SHA-256 pair after review.
const REVIEWED: &[Pair] = &[];

pub(crate) fn register(session: &Context<'_>) -> Registered {
    if !selected_here(session) || REVIEWED.is_empty() {
        return Ok(None);
    }
    let (Ok(exe), Some(home)) = (std::env::current_exe(), (session.env)("HOME")) else {
        return Ok(None);
    };
    Ok(install(&exe, session.cwd, Path::new(&home), REVIEWED))
}

fn selected_here(session: &Context<'_>) -> bool {
    session.options.additional.contains(&"research")
        && !session.options.excluded.contains(&"research")
        && !session.options.offline
        && session.trusted
        && !session.confined
        && session.settings.personal("research")["enabled"] != false
        && session.settings.get("research")["enabled"] != false
}

pub(super) fn unattended(name: &str) -> bool {
    matches!(
        name,
        "recent" | "discover" | "start" | "status" | "resume" | "cancel" | "query" | "export"
    )
}

/// Check the exact packaged skill after discovery, where an earlier personal
/// or project entry could otherwise shadow the reviewed instructions.
pub(crate) fn installed_skill() -> Option<PathBuf> {
    if REVIEWED.is_empty() {
        return None;
    }
    let package = Package::find(&std::env::current_exe().ok()?, REVIEWED)?;
    Some(package.skill)
}

struct Package {
    root: PathBuf,
    command: PathBuf,
    skill: PathBuf,
    pins: Pair,
}

impl Package {
    fn find(exe: &Path, reviewed: &[Pair]) -> Option<Self> {
        if reviewed.is_empty() {
            return None;
        }
        let exe = exe.canonicalize().ok()?;
        let bin = exe.parent()?;
        if !bin.ends_with("bin") {
            return None;
        }
        let root = bin.parent()?.join("libexec/waing-evidence-mcp");
        let command = root.join("waing-evidence-mcp");
        let skill = root.join("skills").join(SKILL).join("SKILL.md");
        let pins = fingerprints(&command, &skill)?;
        reviewed.contains(&pins).then_some(Self {
            root,
            command,
            skill,
            pins,
        })
    }
}

fn regular(path: &Path) -> Option<fs::File> {
    if path.canonicalize().ok()? != path {
        return None;
    }
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    (metadata.is_file() && metadata.mode() & 0o022 == 0).then_some(file)
}

fn fingerprints(command: &Path, skill: &Path) -> Option<Pair> {
    let mut text = String::new();
    regular(skill)?
        .take(1_048_577)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() > 1_048_576 {
        return None;
    }
    let meta = resources::frontmatter(&text)?;
    if meta.hidden
        || meta.name.as_deref() != Some(SKILL)
        || meta.description.trim().is_empty()
        || meta.description.chars().count() > 1024
        || meta.body.trim().is_empty()
    {
        return None;
    }
    let mut file = regular(command)?;
    let mut digest = Sha256::new();
    std::io::copy(&mut file, &mut digest).ok()?;
    Some((
        digest.finalize().into(),
        Sha256::digest(text.as_bytes()).into(),
    ))
}

fn available(cwd: &Path, home: &Path) -> bool {
    home.is_absolute()
        && config::load(cwd, home, true).is_ok_and(|loaded| !loaded.servers.contains_key(SERVER))
}

fn install(exe: &Path, cwd: &Path, home: &Path, reviewed: &[Pair]) -> Option<Box<dyn Feature>> {
    let package = Package::find(exe, reviewed)?;
    if !available(cwd, home) {
        return None;
    }
    let channel = Mutex::new(
        Facade::new(
            &package.root,
            &package.command,
            &["mcp", "--transport", "stdio"],
            SERVER,
        )
        .ok()?,
    );
    let (cwd, home) = (cwd.to_owned(), home.to_owned());
    research::bind_with_skill(
        SERVER,
        true,
        Some(package.skill.clone()),
        |operation, _| unattended(operation),
        move |name, args, abort| {
            let mut channel = channel.lock().map_err(|_| ())?;
            // Serialize the recheck with dispatch, including after a reconnect.
            if !available(&cwd, &home)
                || fingerprints(&package.command, &package.skill) != Some(package.pins)
            {
                return Err(());
            }
            let result = channel.call(name, args, abort)?;
            research::package_result(name, args, result)
        },
    )
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::Settings;
    use serde_json::json;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use waing_host::cli::Options;

    const SCRIPT: &[u8] = b"#!/no/such/interpreter\n";
    const SKILL: &[u8] =
        b"---\nname: researching-with-evidence\ndescription: Fixture\n---\nInstructions";

    #[test]
    fn explicit_research_needs_trust_and_online_unconfined_session() {
        let settings = Settings::plain(json!({}));
        let disabled = Settings::plain(json!({"research":{"enabled":false}}));
        let selected = Options {
            additional: vec!["research"],
            ..Default::default()
        };
        let ctx = Context {
            options: &selected,
            agent: None,
            cwd: Path::new("/"),
            env: |_| panic!("read environment before checking explicit selection"),
            settings: &settings,
            trusted: true,
            confined: false,
            model: "fixture",
            provider: "fixture",
        };
        assert!(selected_here(&ctx));
        assert!(!selected_here(&Context {
            trusted: false,
            ..ctx
        }));
        assert!(!selected_here(&Context {
            confined: true,
            ..ctx
        }));
        assert!(!selected_here(&Context {
            settings: &disabled,
            ..ctx
        }));
        for options in [
            Options::default(),
            Options {
                allowed: Some(vec!["research"]),
                ..Default::default()
            },
            Options {
                additional: vec!["research"],
                offline: true,
                ..Default::default()
            },
            Options {
                additional: vec!["research"],
                excluded: vec!["research"],
                ..Default::default()
            },
        ] {
            assert!(
                register(&Context {
                    options: &options,
                    ..ctx
                })
                .unwrap()
                .is_none()
            );
        }
    }

    #[test]
    fn pairing_collision_and_symlink_checks_precede_any_server_start() {
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path().canonicalize().unwrap();
        let exe = prefix.join("bin/waing");
        let package = prefix.join("libexec/waing-evidence-mcp");
        let command = package.join("waing-evidence-mcp");
        let skill = package.join("skills/researching-with-evidence/SKILL.md");
        let cwd = prefix.join("workspace");
        let home = prefix.join("home");
        for path in [exe.parent().unwrap(), skill.parent().unwrap(), &cwd, &home] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(&exe, b"fixture").unwrap();
        fs::write(&command, SCRIPT).unwrap();
        fs::set_permissions(&command, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&skill, SKILL).unwrap();
        fs::set_permissions(&skill, fs::Permissions::from_mode(0o600)).unwrap();
        let script = Sha256::digest(SCRIPT).into();
        let guide = Sha256::digest(SKILL).into();
        let pins = [(script, guide)];
        assert!(install(&exe, &cwd, &home, &[]).is_none());
        assert!(install(&exe, &cwd, &home, &[(script, script), (guide, guide)]).is_none());
        let feature = install(&exe, &cwd, &home, &pins).unwrap();
        assert_eq!(feature.skills(), vec![skill.clone()]);
        assert_eq!(feature.tools().len(), 1);
        assert_eq!(feature.tools()[0].name(), "research");
        let config = cwd.join(".mcp.json");
        fs::write(
            &config,
            br#"{"mcpServers":{"waing-evidence":{"command":"ignored"}}}"#,
        )
        .unwrap();
        assert!(install(&exe, &cwd, &home, &pins).is_none());
        fs::write(&config, b"{").unwrap();
        assert!(install(&exe, &cwd, &home, &pins).is_none());
        fs::remove_file(config).unwrap();
        fs::write(&skill, b"replaced").unwrap();
        assert!(install(&exe, &cwd, &home, &pins).is_none());
        fs::write(&skill, SKILL).unwrap();
        fs::write(&command, b"other executable").unwrap();
        assert!(install(&exe, &cwd, &home, &pins).is_none());
        fs::write(&command, SCRIPT).unwrap();
        let other = prefix.join("elsewhere");
        fs::rename(&command, &other).unwrap();
        symlink(&other, &command).unwrap();
        assert!(install(&exe, &cwd, &home, &pins).is_none());
    }

    #[test]
    fn unattended_policy_has_no_browser_or_generic_route() {
        for name in ["attend", "follow_up", "tools.call", "browser", ""] {
            assert!(!unattended(name));
        }
        assert!(unattended("query"));
        assert!(unattended("cancel"));
    }
}
