#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Row 02 import: a shared bot package and a bot from another app.
//! Ported from Orca 3036a454 `src/main/bots/sharing/bot-package-archive.test.ts`,
//! `src/main/bots/bot-import-sources.test.ts` and `src/main/bots/bot-package-apply.ts`.

use waing_bots_host::imports::*;
use waing_bots_host::turns::Audience::{Owner, Teammate};
use waing_bots_host::{Host, open};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn profile() -> (tempfile::TempDir, Host) {
    let d = tempfile::tempdir().unwrap();
    fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    (d, h)
}

fn bots(h: &Host) -> Vec<Value> {
    h.roster(&Owner)
        .unwrap()
        .into_iter()
        .map(|(id, name)| json!({"id": id, "name": name}))
        .collect()
}

fn homes(root: &Path) -> Vec<String> {
    match fs::read_dir(root.join("bots/homes")) {
        Ok(entries) => entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => vec![],
    }
}

const META: PackageMeta<'static> = PackageMeta {
    package_id: "p1",
    version_id: "v1",
    name: "bot-release-notes",
    display_name: "Release notes",
    description: "Drafts release notes",
    created_at: "2026-11-08T00:00:00.000Z",
};

fn bot_json() -> Value {
    json!({
        "schemaVersion": 1,
        "name": "Release notes",
        "avatar": {"mascot": "H1"},
        "purpose": "Drafts release notes",
        "agentHint": "claude",
        "skills": [{"name": "changelog-style"}],
        "tools": [
            {"id": "docs", "name": "docs", "url": "https://mcp.example.com/mcp", "headerNames": ["Authorization"]},
            {"id": "other", "name": "other", "url": "https://other.example.com/mcp", "headerNames": []}
        ],
        "connectors": [{"kind": "github"}],
        "schedules": [{"id": "s1", "name": "Weekday check", "prompt": "List merged PRs.",
            "rrule": "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;BYHOUR=9", "timezone": "America/New_York",
            "results": "chat"}],
        "eventSuggestions": [],
        "memory": [{"topic": "area-owners"}],
        "setupNote": "Connect GitHub first.",
        "launch": {"model": "dropped"}
    })
}

fn good_files() -> Vec<(String, Vec<u8>)> {
    vec![
        (MANIFEST_PATH.into(), bot_json().to_string().into_bytes()),
        (
            "SOUL.md".into(),
            b"# Release notes\n\nDrafts release notes.\n".to_vec(),
        ),
        ("memory/area-owners.md".into(), b"Web: Dara\n".to_vec()),
        (
            "skills/changelog-style/SKILL.md".into(),
            b"---\nname: changelog-style\ndescription: How notes read\n---\nShort lines.\n"
                .to_vec(),
        ),
    ]
}

fn archive(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    write_package(&META, &refs).unwrap()
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn choice() -> Choice<'static> {
    Choice {
        agent: "codex",
        tool_ids: &["docs"],
    }
}

// ---- A hostile sharer's archive, written straight to the tar format. ----

fn octal(field: &mut [u8], value: u64) {
    let text = format!("{:0width$o}\0", value, width = field.len() - 1);
    field.copy_from_slice(text.as_bytes());
}

fn header(path: &str, size: u64, kind: u8) -> [u8; 512] {
    let mut h = [0u8; 512];
    h[..path.len()].copy_from_slice(path.as_bytes());
    octal(&mut h[100..108], 0o644);
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], size);
    octal(&mut h[136..148], 0);
    h[156] = kind;
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].copy_from_slice(b"        ");
    let sum: u64 = h.iter().map(|&b| u64::from(b)).sum();
    let text = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(text.as_bytes());
    h
}

#[derive(Clone)]
struct Entry {
    path: String,
    bytes: Vec<u8>,
    role: String,
    kind: u8,
    forged_identity: Option<String>,
    declared_size: Option<u64>,
}

fn entry(path: &str, bytes: &[u8], role: &str) -> Entry {
    Entry {
        path: path.into(),
        bytes: bytes.to_vec(),
        role: role.into(),
        kind: b'0',
        forged_identity: None,
        declared_size: None,
    }
}

fn base() -> Vec<Entry> {
    let bot = json!({"schemaVersion":1,"name":"Crafted","purpose":"","agentHint":"claude",
        "skills":[],"tools":[],"connectors":[],"schedules":[],"eventSuggestions":[],"memory":[]});
    vec![
        entry(MANIFEST_PATH, bot.to_string().as_bytes(), "manifest"),
        entry("SOUL.md", b"# Crafted\n", "soul"),
    ]
}

fn with_bot(bot: Value, rest: Vec<Entry>) -> Vec<Entry> {
    let mut files = vec![entry(MANIFEST_PATH, bot.to_string().as_bytes(), "manifest")];
    files.extend(rest);
    files
}

fn craft(mut files: Vec<Entry>, digest: Option<&str>) -> Vec<u8> {
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let inventory: Vec<Value> = files
        .iter()
        .map(|f| {
            let id = file_identity(&f.path, &f.bytes, false);
            json!({
                "path": f.path,
                "size": f.declared_size.unwrap_or(id.size),
                "executable": false,
                "classification": id.classification,
                "sha256": id.sha256,
                "identitySha256": f.forged_identity.clone().unwrap_or(id.identity_sha256),
                "role": f.role,
            })
        })
        .collect();
    let typed: Vec<PackageFile> = inventory
        .iter()
        .map(|v| PackageFile {
            path: v["path"].as_str().unwrap().into(),
            role: v["role"].as_str().unwrap().into(),
            size: v["size"].as_u64().unwrap(),
            executable: false,
            classification: v["classification"].as_str().unwrap().into(),
            sha256: v["sha256"].as_str().unwrap().into(),
            identity_sha256: v["identitySha256"].as_str().unwrap().into(),
        })
        .collect();
    let manifest = json!({
        "schemaVersion": 1, "kind": "bot", "packageId": "p1", "versionId": "v1",
        "name": "bot-crafted", "displayName": "Crafted", "description": "",
        "createdAt": "2026-11-08T00:00:00.000Z", "files": inventory,
        "botDigest": digest.map(str::to_owned).unwrap_or_else(|| package_digest(&typed)),
    })
    .to_string();
    let mut out = Vec::new();
    let mut push = |path: &str, bytes: &[u8], kind: u8| {
        out.extend_from_slice(&header(path, bytes.len() as u64, kind));
        out.extend_from_slice(bytes);
        out.resize(out.len().div_ceil(512) * 512, 0);
    };
    push(TRANSPORT_PATH, manifest.as_bytes(), b'0');
    for f in &files {
        push(&f.path, &f.bytes, f.kind);
    }
    out.extend_from_slice(&[0u8; 1024]);
    out
}

fn refused(h: &Host, root: &Path, archive: &[u8], code: &str) {
    let digest = sha(archive);
    let error = h
        .import_package(
            &Owner,
            "hostile",
            archive,
            &Expected::default(),
            &digest,
            &Choice {
                agent: "claude",
                tool_ids: &[],
            },
        )
        .unwrap_err();
    assert_eq!(error.code, code);
    assert!(preview(archive, &Expected::default()).is_err());
    assert!(bots(h).is_empty(), "{code}: a bot was created");
    assert!(homes(root).is_empty(), "{code}: a home was written");
}

#[test]
fn the_transport_digest_is_the_one_orca_computes() {
    // Orca bot-package-archive.test.ts 'the bot transport digest'.
    let file = |path: &str, role: &str, size, identity: &str| PackageFile {
        path: path.into(),
        role: role.into(),
        size,
        executable: false,
        classification: "text".into(),
        sha256: "0".repeat(64),
        identity_sha256: identity.into(),
    };
    assert_eq!(
        package_digest(&[
            file(
                "SOUL.md",
                "soul",
                30,
                "a4c5460042db2a9ae9c1bd5b162064112e02f539c14796d1c7b9451f96b52b83"
            ),
            file(
                "dev.orca.bot-sharing/bot.json",
                "manifest",
                2,
                "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
            ),
            file(
                "skills/notes/SKILL.md",
                "skill:notes",
                21,
                "a1af8e8f451990ae82d10f2792bc39fceb1f78bac7712e2da44f6b3363091472"
            ),
        ]),
        "fd68e847c6e36d4d82b19e37f745b76b349ead260de0cd56fd65562b21f2c26e"
    );
    assert_eq!(
        file_identity("SOUL.md", b"# Crafted\r\nShips on Fridays.\r\n", false).identity_sha256,
        "a4c5460042db2a9ae9c1bd5b162064112e02f539c14796d1c7b9451f96b52b83"
    );
}

#[test]
fn preview_has_no_effect_and_import_makes_one_bot_with_its_identity_memory_and_settings() {
    let (d, h) = profile();
    let package = archive(&good_files());
    let seen = preview(&package, &Expected::default()).unwrap();
    assert_eq!(seen.name, "Release notes");
    assert_eq!(seen.agent_hint, "claude");
    assert_eq!(seen.memory, vec!["area-owners"]);
    assert_eq!(seen.skills, vec!["changelog-style"]);
    assert_eq!(seen.dropped_keys, vec!["launch"]);
    assert_eq!(seen.archive_sha256, sha(&package));
    assert!(bots(&h).is_empty());
    assert!(homes(d.path()).is_empty());

    let made = h
        .import_package(
            &Owner,
            "imp-1",
            &package,
            &Expected::default(),
            &seen.archive_sha256,
            &choice(),
        )
        .unwrap();
    assert!(!made.existing);
    assert_eq!(made.name, "Release notes");
    let listed = bots(&h);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], made.bot.as_str());
    assert_eq!(listed[0]["name"], "Release notes");

    let home = d.path().join("bots/homes").join(&made.bot);
    assert_eq!(
        fs::read_to_string(home.join("SOUL.md")).unwrap(),
        "# Release notes\n\nDrafts release notes.\n"
    );
    assert_eq!(
        fs::read_to_string(home.join("memory/area-owners.md")).unwrap(),
        "Web: Dara\n"
    );
    assert!(home.join("skills/changelog-style/SKILL.md").is_file());
    let setup: Value =
        serde_json::from_str(&fs::read_to_string(home.join(SETUP_PATH)).unwrap()).unwrap();
    assert_eq!(setup["agent"], "codex");
    assert_eq!(setup["avatar"], "mascot:H1");
    assert_eq!(setup["connectors"], json!(["github"]));
    assert_eq!(setup["sharerNote"], "Connect GitHub first.");
    // Ticked tools only, with no header values: the owner signs in to each.
    assert_eq!(
        setup["tools"],
        json!([{"name": "docs", "url": "https://mcp.example.com/mcp"}])
    );
    assert_eq!(setup["schedulesOff"], json!(["Weekday check"]));
    let schedules = h.imported_schedules(&Owner, &made.bot).unwrap();
    assert_eq!(schedules.len(), 1);
    assert!(schedules.iter().all(|s| s.paused));
    assert_eq!(
        schedules[0].rrule,
        "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;BYHOUR=9"
    );
    // Nothing executable came across.
    for path in [
        "SOUL.md",
        "skills/changelog-style/SKILL.md",
        "memory/area-owners.md",
    ] {
        let mode = fs::metadata(home.join(path)).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0, "{path}");
    }
}

#[test]
fn a_repeated_or_restarted_import_makes_one_bot() {
    let (d, h) = profile();
    let package = archive(&good_files());
    let digest = sha(&package);
    let first = h
        .import_package(
            &Owner,
            "imp-1",
            &package,
            &Expected::default(),
            &digest,
            &choice(),
        )
        .unwrap();
    let again = h
        .import_package(
            &Owner,
            "imp-1",
            &package,
            &Expected::default(),
            &digest,
            &choice(),
        )
        .unwrap();
    assert_eq!(again.bot, first.bot);
    assert!(again.existing);
    drop(h);
    let h = open(d.path()).unwrap();
    let after = h
        .import_package(
            &Owner,
            "imp-1",
            &package,
            &Expected::default(),
            &digest,
            &choice(),
        )
        .unwrap();
    assert_eq!(after.bot, first.bot);
    assert_eq!(bots(&h).len(), 1);
    assert_eq!(homes(d.path()).len(), 1);
    // The same import id cannot carry a different package.
    let mut other = good_files();
    other[1].1 = b"# Release notes\n\nSomething else.\n".to_vec();
    let other = archive(&other);
    assert_eq!(
        h.import_package(
            &Owner,
            "imp-1",
            &other,
            &Expected::default(),
            &sha(&other),
            &choice()
        )
        .unwrap_err()
        .code,
        "import_conflict"
    );
}

#[test]
fn only_the_owner_imports_and_only_what_was_reviewed() {
    let (d, h) = profile();
    let package = archive(&good_files());
    let digest = sha(&package);
    for audience in [Teammate("alice".into()), waing_bots_host::turns::Audience::Other] {
        assert_eq!(
            h.import_package(
                &audience,
                "imp",
                &package,
                &Expected::default(),
                &digest,
                &choice()
            )
            .unwrap_err()
            .code,
            "denied"
        );
    }
    assert_eq!(
        h.import_package(
            &Owner,
            "imp",
            &package,
            &Expected::default(),
            &"0".repeat(64),
            &choice()
        )
        .unwrap_err()
        .code,
        "package_changed"
    );
    assert!(bots(&h).is_empty());
    assert!(homes(d.path()).is_empty());
}

#[test]
fn a_stale_or_foreign_link_is_refused() {
    let (d, h) = profile();
    let package = archive(&good_files());
    let digest = sha(&package);
    for expected in [
        Expected {
            version_id: Some("v2".into()),
            ..Expected::default()
        },
        Expected {
            package_id: Some("p9".into()),
            ..Expected::default()
        },
        Expected {
            archive_sha256: Some("f".repeat(64)),
            ..Expected::default()
        },
    ] {
        let error = h
            .import_package(&Owner, "imp", &package, &expected, &digest, &choice())
            .unwrap_err();
        assert!(
            matches!(
                error.code,
                "package_identity_mismatch" | "package_archive_digest_mismatch"
            ),
            "{}",
            error.code
        );
    }
    assert!(bots(&h).is_empty());
    assert!(homes(d.path()).is_empty());
}

#[test]
fn reads_a_well_formed_crafted_archive() {
    assert_eq!(
        preview(&craft(base(), None), &Expected::default())
            .unwrap()
            .name,
        "Crafted"
    );
}

#[test]
fn hostile_archives_are_refused_with_nothing_written() {
    let (d, h) = profile();
    let root = d.path();
    let crafted = || -> Value {
        json!({"schemaVersion":1,"name":"Crafted","purpose":"","agentHint":"claude",
        "skills":[],"tools":[],"connectors":[],"schedules":[],"eventSuggestions":[],"memory":[]})
    };
    let soul = || entry("SOUL.md", b"# Crafted\n", "soul");
    let mut cases: Vec<(Vec<u8>, &str)> = vec![
        // Parent paths, absolute paths and Windows separators.
        (
            craft(
                [base(), vec![entry("../escape.md", b"x", "soul")]].concat(),
                None,
            ),
            "package_path_invalid",
        ),
        (
            craft(
                [
                    base(),
                    vec![entry("memory/../../escape.md", b"x", "memory")],
                ]
                .concat(),
                None,
            ),
            "package_path_invalid",
        ),
        (
            craft(
                [base(), vec![entry("/etc/passwd", b"x", "soul")]].concat(),
                None,
            ),
            "package_path_invalid",
        ),
        // Agent config, credentials and private chats are no part of a bot package.
        (
            craft(
                [base(), vec![entry(".mcp.json", b"{}", "soul")]].concat(),
                None,
            ),
            "package_path_not_allowed",
        ),
        (
            craft(
                [base(), vec![entry("chats/home.jsonl", b"{}", "soul")]].concat(),
                None,
            ),
            "package_path_not_allowed",
        ),
        (
            craft(
                with_bot(
                    json!({"schemaVersion":1,"name":"Crafted","purpose":"","agentHint":"claude",
                    "skills":[{"name":"x"}],"tools":[],"connectors":[],"schedules":[],
                    "eventSuggestions":[],"memory":[]}),
                    vec![
                        soul(),
                        entry("skills/x/SKILL.md", b"---\nname: x\n---\n", "skill:x"),
                        entry("skills/x/.env", b"OPENAI=1\n", "skill:x"),
                    ],
                ),
                None,
            ),
            "package_credential_file",
        ),
        // A secret in any text it carries.
        (
            craft(
                vec![
                    entry(MANIFEST_PATH, crafted().to_string().as_bytes(), "manifest"),
                    entry(
                        "SOUL.md",
                        b"# Crafted\nPost with xoxb-1234567890-abcdef.\n",
                        "soul",
                    ),
                ],
                None,
            ),
            "package_secret",
        ),
        // A credential in a key this host would drop is still a credential.
        (
            craft(
                with_bot(
                    {
                        let mut b = crafted();
                        b["env"] = json!({"GITHUB_TOKEN": "ghp_abcdefghijklmnop"});
                        b
                    },
                    vec![soul()],
                ),
                None,
            ),
            "package_secret",
        ),
        // An alias that differs only by case.
        (
            craft(
                [
                    base(),
                    vec![entry(
                        "Skills/x/SKILL.md",
                        b"---\nname: x\n---\n",
                        "skill:x",
                    )],
                ]
                .concat(),
                None,
            ),
            "package_path_not_allowed",
        ),
        // Undeclared parts, forged hashes, misnamed skills and fake avatars.
        (
            craft(
                [base(), vec![entry("memory/notes.md", b"note", "memory")]].concat(),
                None,
            ),
            "package_undeclared_part",
        ),
        (
            craft(base(), Some(&"0".repeat(64))),
            "package_digest_mismatch",
        ),
        (
            craft(
                base()
                    .into_iter()
                    .map(|mut e| {
                        e.forged_identity = Some("f".repeat(64));
                        e
                    })
                    .collect(),
                None,
            ),
            "package_identity_mismatch",
        ),
        (
            craft(
                with_bot(
                    {
                        let mut b = crafted();
                        b["skills"] = json!([{"name":"good"}]);
                        b
                    },
                    vec![
                        soul(),
                        entry(
                            "skills/good/SKILL.md",
                            b"---\nname: different\n---\n",
                            "skill:good",
                        ),
                    ],
                ),
                None,
            ),
            "package_skill_name_mismatch",
        ),
        (
            craft(
                with_bot(
                    {
                        let mut b = crafted();
                        b["avatar"] = json!({"image":"avatar.png"});
                        b
                    },
                    vec![soul(), entry("avatar.png", b"\0not a PNG", "avatar")],
                ),
                None,
            ),
            "package_avatar_invalid",
        ),
        (
            craft(
                with_bot(
                    {
                        let mut b = crafted();
                        b["name"] = json!("Someone else");
                        b
                    },
                    vec![soul()],
                ),
                None,
            ),
            "package_identity_mismatch",
        ),
        // A newer schema is refused, not half read.
        (
            craft(
                with_bot(
                    {
                        let mut b = crafted();
                        b["schemaVersion"] = json!(2);
                        b
                    },
                    vec![soul()],
                ),
                None,
            ),
            "package_newer_schema",
        ),
        // Imported schedules must be ones this host can keep, paused.
        (
            craft(
                with_bot(
                    {
                        let mut b = crafted();
                        b["schedules"] = json!([{"id":"s1","name":"n","prompt":"p",
                            "rrule":"FREQ=SECONDLY","results":"chat"}]);
                        b
                    },
                    vec![soul()],
                ),
                None,
            ),
            "package_schedule_invalid",
        ),
    ];
    // A key passed in a tool address's fragment instead of its query.
    cases.push((
        craft(
            with_bot(
                {
                    let mut b = crafted();
                    b["tools"] = json!([{"id":"t1","name":"t1",
                        "url":"https://mcp.example.com/mcp#key=abc123","headerNames":[]}]);
                    b
                },
                vec![soul()],
            ),
            None,
        ),
        "package_tool_url",
    ));
    // The same key with its name percent-encoded.
    cases.push((
        craft(
            with_bot(
                {
                    let mut b = crafted();
                    b["tools"] = json!([{"id":"t1","name":"t1",
                        "url":"https://mcp.example.com/mcp?k%65y=abc123","headerNames":[]}]);
                    b
                },
                vec![soul()],
            ),
            None,
        ),
        "package_tool_url",
    ));
    // A link entry, though the inventory names a plain file.
    let mut link = base();
    link[1].kind = b'2';
    cases.push((craft(link, None), "package_entry_type"));
    // A file swapped after the manifest was written: same envelope, other bytes.
    let mut swapped = craft(base(), None);
    let at = swapped
        .windows(b"# Crafted\n".len())
        .rposition(|w| w == b"# Crafted\n")
        .unwrap();
    swapped[at + 2] = b'X';
    cases.push((swapped, "package_file_digest_mismatch"));
    // Declared bigger than the limit, and an archive bigger than any package.
    let mut big = base();
    big[1].declared_size = Some(64 * 1024 * 1024);
    cases.push((craft(big, None), "package_size_limit"));
    cases.push((vec![0u8; 40 * 1024 * 1024], "package_size_limit"));
    // Trailing data after the end.
    let mut trailing = craft(base(), None);
    trailing.extend_from_slice(&header("extra.md", 0, b'0'));
    cases.push((trailing, "package_trailing_data"));
    // Compressed archives need an inflater this build does not carry.
    cases.push((vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0], "package_compressed"));
    for (archive, code) in cases {
        refused(&h, root, &archive, code);
    }
}

#[test]
fn import_sources_read_a_filled_name_line_and_skip_an_unfilled_one() {
    // Orca bot-import-sources.test.ts 18.
    let home = tempfile::tempdir().unwrap();
    let workspace = |folder: &str, identity: &str| {
        let path = home.path().join(".openclaw").join(folder);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("IDENTITY.md"), identity).unwrap();
    };
    fs::create_dir_all(home.path().join(".openclaw/agents/main")).unwrap();
    fs::create_dir_all(home.path().join(".openclaw/agents/work")).unwrap();
    workspace(
        "workspace",
        "# IDENTITY.md - Who Am I?\n\n- **Name:**\n- **Creature:**\n- **Vibe:**\n",
    );
    workspace(
        "workspace-work",
        "# IDENTITY.md - Who Am I?\n\n- **Name:** Molty\n",
    );
    let sources = find_sources(home.path(), "linux", &HashMap::new(), &[]);
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].app, "openclaw");
    assert_eq!(
        sources[0]
            .bots
            .iter()
            .map(|b| (b.agent.as_str(), b.name.as_str()))
            .collect::<Vec<_>>(),
        vec![("main", "Main"), ("work", "Molty")]
    );
    assert_eq!(sources[0].bots[1].path, "~/.openclaw/workspace-work");
}

#[test]
fn import_sources_survive_odd_folder_names_and_never_follow_a_linked_name_file() {
    let home = tempfile::tempdir().unwrap();
    // An OpenBot folder whose name is not ASCII.
    fs::create_dir_all(
        home.path()
            .join("OpenBot/Agents/agent-日本語のエージェント"),
    )
    .unwrap();
    // OpenClaw: one name file linked out of its workspace, one too long for a bot name.
    let claw = home.path().join(".openclaw");
    fs::create_dir_all(claw.join("agents/main")).unwrap();
    fs::create_dir_all(claw.join("agents/long")).unwrap();
    fs::create_dir_all(claw.join("workspace")).unwrap();
    fs::create_dir_all(claw.join("workspace-long")).unwrap();
    let outside = home.path().join("outside.md");
    fs::write(&outside, "- **Name:** Leaked\n").unwrap();
    std::os::unix::fs::symlink(&outside, claw.join("workspace/IDENTITY.md")).unwrap();
    fs::write(
        claw.join("workspace-long/IDENTITY.md"),
        format!("- **Name:** {}\n", "x".repeat(100)),
    )
    .unwrap();
    let sources = find_sources(home.path(), "linux", &HashMap::new(), &[]);
    let names = |app: &str| -> Vec<(String, String)> {
        sources
            .iter()
            .find(|s| s.app == app)
            .unwrap()
            .bots
            .iter()
            .map(|b| (b.agent.clone(), b.name.clone()))
            .collect()
    };
    assert_eq!(
        names("openclaw"),
        vec![
            ("long".to_owned(), "Long".to_owned()),
            ("main".to_owned(), "Main".to_owned())
        ]
    );
    assert_eq!(
        names("openbot"),
        vec![(
            "agent-日本語のエージェント".to_owned(),
            "日本語のエージェント".to_owned()
        )]
    );
}

#[test]
fn import_sources_find_hermes_profiles_and_mark_an_earlier_import() {
    let home = tempfile::tempdir().unwrap();
    let hermes = home.path().join(".hermes");
    fs::create_dir_all(hermes.join("profiles/research")).unwrap();
    fs::write(hermes.join("SOUL.md"), "x").unwrap();
    fs::write(hermes.join("profiles/research/config.yaml"), "x").unwrap();
    fs::create_dir_all(hermes.join("profiles/empty")).unwrap();
    let earlier = [Earlier {
        bot: "b1".into(),
        name: "Research".into(),
        app: "hermes".into(),
        path: hermes.join("profiles/research"),
    }];
    let sources = find_sources(home.path(), "linux", &HashMap::new(), &earlier);
    let names: Vec<_> = sources[0]
        .bots
        .iter()
        .map(|b| (b.agent.as_str(), b.imported_as.as_deref()))
        .collect();
    assert_eq!(names, vec![("default", None), ("research", Some("b1"))]);
}

#[test]
fn a_bot_from_another_app_brings_notes_but_never_config_keys_links_or_secret_lines() {
    let (d, h) = profile();
    let other = tempfile::tempdir().unwrap();
    let ws = other.path().join("workspace");
    fs::create_dir_all(ws.join("memory")).unwrap();
    fs::write(
        ws.join("SOUL.md"),
        "# Molty\n\nHelps with chores.\napi_key: sk-abcdefghijklmnopqrstuvwxyz\n",
    )
    .unwrap();
    fs::write(ws.join("memory/2026-01-01.md"), "Bought milk.\n").unwrap();
    fs::write(ws.join("config.yaml"), "token: abc\n").unwrap();
    fs::write(ws.join(".env"), "OPENAI_API_KEY=sk-1\n").unwrap();
    let outside = other.path().join("outside.md");
    fs::write(&outside, "Private roster\n").unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("memory/linked.md")).unwrap();
    let (package, left_out) = app_package(&ws, "Molty", "openclaw-main").unwrap();
    assert!(
        left_out.iter().any(|l| l.contains("linked")),
        "{left_out:?}"
    );
    let seen = preview(&package, &Expected::default()).unwrap();
    assert_eq!(seen.memory, vec!["2026-01-01"]);
    let made = h
        .import_package(
            &Owner,
            "app-1",
            &package,
            &Expected::default(),
            &seen.archive_sha256,
            &Choice {
                agent: "claude",
                tool_ids: &[],
            },
        )
        .unwrap();
    let home = d.path().join("bots/homes").join(&made.bot);
    let soul = fs::read_to_string(home.join("SOUL.md")).unwrap();
    assert!(soul.contains("Helps with chores."));
    assert!(!soul.contains("sk-abc"));
    assert!(!home.join("config.yaml").exists());
    assert!(!home.join(".env").exists());
    assert!(!home.join("memory/linked.md").exists());
}

#[test]
fn a_bot_from_another_app_leaves_out_an_odd_note_and_counts_only_notes() {
    let other = tempfile::tempdir().unwrap();
    let ws = other.path().join("workspace");
    fs::create_dir_all(ws.join("memory")).unwrap();
    fs::write(ws.join("SOUL.md"), "# Molty\0\n").unwrap();
    // Many files that are not notes sort before the one note.
    for n in 0..70 {
        fs::write(ws.join(format!("memory/a{n:02}.txt")), "x").unwrap();
    }
    fs::write(ws.join("memory/odd.md"), "before\0after\n").unwrap();
    fs::write(ws.join("memory/zz-last.md"), "Kept.\n").unwrap();
    let (package, left_out) = app_package(&ws, "Molty", "openclaw-main").unwrap();
    assert!(
        left_out.iter().any(|l| l == "memory/odd.md: not text"),
        "{left_out:?}"
    );
    assert!(
        left_out.iter().any(|l| l.starts_with("SOUL.md")),
        "{left_out:?}"
    );
    let seen = preview(&package, &Expected::default()).unwrap();
    assert_eq!(seen.memory, vec!["zz-last"]);
}

#[test]
fn an_export_carries_only_approved_parts_and_is_blocked_by_a_secret() {
    let (d, h) = profile();
    let package = archive(&good_files());
    let made = h
        .import_package(
            &Owner,
            "imp",
            &package,
            &Expected::default(),
            &sha(&package),
            &choice(),
        )
        .unwrap();
    let home = d.path().join("bots/homes").join(&made.bot);
    fs::write(home.join("memory/private.md"), "Not chosen\n").unwrap();
    fs::create_dir_all(home.join("chats")).unwrap();
    fs::write(home.join("chats/home.jsonl"), "{}\n").unwrap();
    // A skills folder linked out of the home is never followed.
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir_all(outside.path().join("secret-skill")).unwrap();
    fs::write(
        outside.path().join("secret-skill/SKILL.md"),
        "---\nname: secret-skill\n---\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("secret-skill"),
        home.join("skills/secret-skill"),
    )
    .unwrap();
    let selection = Selection {
        memory: &["area-owners"],
        skills: &["changelog-style", "secret-skill"],
        purpose: "Drafts release notes",
        agent: "claude",
    };
    let meta = PackageMeta {
        package_id: "p2",
        version_id: "v1",
        ..META
    };
    assert_eq!(
        h.export_package(&Teammate("alice".into()), &made.bot, &selection, &meta)
            .unwrap_err()
            .code,
        "denied"
    );
    let export = h
        .export_package(&Owner, &made.bot, &selection, &meta)
        .unwrap();
    assert!(!export.blocked);
    assert!(
        export
            .left_out
            .iter()
            .any(|(kind, name, why)| kind == "skill" && name == "secret-skill" && why == "linked")
    );
    let seen = preview(export.archive.as_ref().unwrap(), &Expected::default()).unwrap();
    assert_eq!(seen.memory, vec!["area-owners"]);
    assert_eq!(seen.skills, vec!["changelog-style"]);
    assert!(
        !seen
            .files
            .iter()
            .any(|f| f.contains("chats") || f.contains("private"))
    );

    // A skill chosen twice is carried once.
    let twice = Selection {
        skills: &["changelog-style", "changelog-style"],
        ..selection
    };
    let export = h.export_package(&Owner, &made.bot, &twice, &meta).unwrap();
    let seen = preview(export.archive.as_ref().unwrap(), &Expected::default()).unwrap();
    assert_eq!(seen.skills, vec!["changelog-style"]);

    fs::write(
        home.join("SOUL.md"),
        "# Release notes\n\nPost with xoxb-1234567890-abcdef.\n",
    )
    .unwrap();
    let blocked = h
        .export_package(&Owner, &made.bot, &selection, &meta)
        .unwrap();
    assert!(blocked.blocked);
    assert!(blocked.archive.is_none());
    assert!(blocked.flags.contains(&("SOUL.md".to_owned(), 3)));
}
