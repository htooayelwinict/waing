use std::{fs, path::Path};
use waing_host::{
    interactive::{Action, Session},
    terminal::{Event, Input},
};

fn chat_directory() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("Design Notes")).unwrap();
    fs::write(root.path().join("Design Notes/Readme Draft.md"), "").unwrap();
    fs::create_dir(root.path().join(".git")).unwrap();
    fs::write(root.path().join(".git/00-readme.txt"), "").unwrap();
    root
}

fn complete_attachment(cwd: &Path, before: &str, after: &str) -> Session {
    let mut session = Session::new("attachment-completion");
    session.set_path_completion_directory(cwd);
    session.replace(&format!("{before}{after}"));
    for _ in after.chars() {
        session.input(Event::Key("\x1b[D".into()));
    }
    assert_eq!(session.cursor(), before.chars().count());
    let mut events = Input::default().feed(b"\t").into_iter();
    assert_eq!(session.input(events.next().unwrap()), Action::None);
    assert!(events.next().is_none());
    session
}

#[test]
fn tab_selects_recursive_attachment_from_session_directory() {
    let cwd = chat_directory();
    let session = complete_attachment(cwd.path(), "Réview @eAdMe", "please.");

    assert_eq!(
        (session.draft(), session.cursor()),
        ("Réview @\"Design Notes/Readme Draft.md\" please.", 39),
        "Tab should select the nested attachment, skipping the match inside .git"
    );
}

#[test]
fn tab_keeps_cursor_inside_quoted_attachment_directory() {
    let cwd = chat_directory();
    let session = complete_attachment(cwd.path(), "Open @\"sign N", "\" afterward");

    assert_eq!(
        (session.draft(), session.cursor()),
        ("Open @\"Design Notes/\" afterward", 20),
        "Tab should select the directory before its file and reuse the closing quote"
    );
}
