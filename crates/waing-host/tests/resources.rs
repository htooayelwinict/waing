use Scope::*;
use waing_host::resources::*;
#[test]
fn trusted_roles() {
    let r = [
        Candidate::new("r", Global, "global.json"),
        Candidate::new("r", Project, "project.json"),
    ];
    assert_eq!(roles(&r, true, false)[0].scope, Project);
    assert_eq!(roles(&r, false, false).len(), 1);
    assert!(roles(&r, true, true).is_empty())
}
#[test]
fn lazy_skill() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("SKILL.md");
    let r = [
        Candidate::new("s", Global, &p),
        Candidate::new("s", Packaged, "missing"),
    ];
    let list = skills(&r, false, false);
    assert_eq!(list.len(), 1);
    assert!(skills(&r, true, true).is_empty());
    std::fs::write(&p, "---\nname: s\n---\nbody").unwrap();
    assert!(
        list[0]
            .invoke("next")
            .unwrap()
            .ends_with("body\n</skill>\n\nnext")
    )
}
#[test]
fn prompts() {
    assert_eq!(substitute("$1 ${2:-x} ${@:1:1} $@", &["$2"]), "$2 x $2 $2")
}
#[test]
fn discovery() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    for n in [
        "visible",
        "git-hidden",
        "ignore-hidden",
        "fd-hidden",
        "node_modules",
    ] {
        std::fs::create_dir(p.join(n)).unwrap();
        std::fs::write(p.join(n).join("SKILL.md"), "body").unwrap()
    }
    for (file, name) in [
        (".gitignore", "git"),
        (".ignore", "ignore"),
        (".fdignore", "fd"),
    ] {
        std::fs::write(p.join(file), format!("{name}-hidden/")).unwrap()
    }
    let paths = discover(p, Kind::Skills, Global, false, false).unwrap();
    assert_eq!(
        paths,
        vec![p.join("visible/SKILL.md").canonicalize().unwrap()]
    );
    assert_eq!(
        discover(
            &p.join("git-hidden/SKILL.md"),
            Kind::Skills,
            Global,
            false,
            false
        )
        .unwrap()
        .len(),
        1
    );
    assert!(
        discover(p, Kind::Skills, Project, false, false)
            .unwrap()
            .is_empty()
    )
}
#[test]
fn feature_gate() {
    assert!(!experimental(Some("true")));
    assert!(experimental(Some("1")));
    assert!(!experimental(None))
}
#[test]
fn inline() {
    assert_eq!(image_type(b"GIF89a"), Some("image/gif"));
    assert_eq!(
        append_file("hi", "a&b", None),
        "hi\n<file name=\"a&amp;b\"></file>"
    )
}
#[test]
fn ancestors() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    let cwd = p.join("sub");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(p.join(".git")).unwrap();
    for (file, body) in [
        ("AGENTS.md", "a"),
        ("CLAUDE.md", "c"),
        ("sub/CLAUDE.md", "child"),
    ] {
        std::fs::write(p.join(file), body).unwrap()
    }
    let list = context_files(&cwd, p);
    assert_eq!(
        list.iter().map(|(_, v)| v.as_str()).collect::<Vec<_>>(),
        ["a", "child"]
    )
}
#[test]
fn projection() {
    let src = waing_host::config::source_info("p", &serde_json::json!({}));
    assert_eq!(
        capability_source(&src),
        serde_json::json!({"provider":"default-resources","path":"p","source":"","scope":"temporary","origin":"top-level"})
    )
}
#[test]
fn byte_page() {
    let bytes = b"0123456789";
    let page = read_page(Some(bytes), 0, 4).unwrap();
    assert_eq!(page, (&b"0123"[..], Some(4)));
    assert_eq!(
        read_page(Some(bytes), 4, 10).unwrap(),
        (&b"456789"[..], None)
    );
    assert_eq!(read_page(None, 0, 0), Err("unauthorized"));
    assert_eq!(read_page(Some(bytes), 0, 51201), Err("invalid_range"))
}
#[test]
fn project_section() {
    assert_eq!(
        context_section(&[("p".into(), "text".into())]),
        "\n\n<project_context>\n\nProject-specific instructions and guidelines:\n\n<project_instructions path=\"p\">\ntext\n</project_instructions>\n\n</project_context>\n"
    )
}
#[test]
fn theme_fallback() {
    assert_eq!(
        reload_theme(Some("a"), &["b"]),
        (
            Some("b"),
            Some("Theme \"a\" was removed; using \"b\".".into())
        )
    );
    assert_eq!(reload_theme(Some("b"), &["a", "b"]), (Some("b"), None))
}
