use super::{Action, Session};
use crate::terminal::{Event, Input};
use std::{fs, io::Cursor};

fn fixture() -> (tempfile::TempDir, String) {
    let root = tempfile::Builder::new()
        .prefix("path-tab-")
        .tempdir_in(".")
        .unwrap();
    let relative = root
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    fs::create_dir(root.path().join("Build")).unwrap();
    fs::create_dir(root.path().join("Design Notes")).unwrap();
    for file in ["Build.log", "Build/Readme.md", "Design Notes/road map.md"] {
        fs::write(root.path().join(file), b"fixture").unwrap();
    }
    (root, relative)
}

fn draft(marked: &str) -> Session {
    let (before, after) = marked.split_once('|').unwrap();
    let mut session = Session::new("path-completion");
    session.replace(&format!("{before}{after}"));
    for _ in after.chars() {
        session.input(Event::Key("\x1b[D".into()));
    }
    assert_eq!(session.cursor(), before.chars().count());
    session
}

fn tab(session: &mut Session) {
    let events = Input::default().feed(b"\t");
    assert_eq!(events.len(), 1);
    assert_eq!(
        session.input(events.into_iter().next().unwrap()),
        Action::None
    );
}

fn assert_draft(session: &Session, marked: &str) {
    let (before, after) = marked.split_once('|').unwrap();
    assert_eq!(session.draft(), format!("{before}{after}"));
    assert_eq!(session.cursor(), before.chars().count());
}

#[test]
fn directory_matches_case_insensitively_and_precedes_a_file() {
    let (_root, relative) = fixture();
    let mut session = draft(&format!("check ./{relative}/bui|"));
    tab(&mut session);
    assert_draft(&session, &format!("check ./{relative}/Build/|"));
}

#[test]
fn competing_directories_sort_by_the_label_with_its_trailing_slash() {
    let (root, relative) = fixture();
    for name in ["build", "build-cache"] {
        fs::create_dir_all(root.path().join("choices").join(name)).unwrap();
    }
    let mut session = draft(&format!("check {relative}/choices/bui|"));
    tab(&mut session);
    assert_draft(&session, &format!("check {relative}/choices/build-cache/|"));
}

#[test]
fn bare_relative_prefix_completes_without_a_slash() {
    let (_root, relative) = fixture();
    let prefix = relative
        .strip_suffix(relative.chars().last().unwrap())
        .unwrap();
    let mut session = draft(&format!("check {prefix}|"));
    tab(&mut session);
    assert_draft(&session, &format!("check {relative}/|"));
}

#[test]
fn file_completion_replaces_the_prefix_at_the_cursor_and_undo_restores_it() {
    let (_root, relative) = fixture();
    let original = format!("Keep this line\nélan={relative}/Build/REA| later");
    let mut session = draft(&original);
    tab(&mut session);
    assert_draft(
        &session,
        &format!("Keep this line\nélan={relative}/Build/Readme.md| later"),
    );
    session.input(Event::Key("\x1f".into()));
    assert_draft(&session, &original);
}

#[test]
fn quoted_directory_keeps_the_cursor_inside_and_the_file_closes_the_quote_once() {
    let (_root, relative) = fixture();
    let mut session = draft(&format!("read \"{relative}/Design N|\" afterward"));
    tab(&mut session);
    assert_draft(
        &session,
        &format!("read \"{relative}/Design Notes/|\" afterward"),
    );
    session.input(Event::Key("road m".into()));
    tab(&mut session);
    assert_draft(
        &session,
        &format!("read \"{relative}/Design Notes/road map.md\"| afterward"),
    );
}

#[test]
fn a_new_space_in_a_path_adds_quotes() {
    let (root, _) = fixture();
    let path = root.path().canonicalize().unwrap();
    let path = path.to_str().unwrap();
    let mut session = draft(&format!("read {path}/Des|"));
    tab(&mut session);
    assert_draft(&session, &format!("read \"{path}/Design Notes/|\""));
}

#[test]
fn no_match_or_missing_directory_preserves_text_and_cursor() {
    let (_root, relative) = fixture();
    for prefix in ["Build/absent", "missing/path"] {
        let original = format!("read {relative}/{prefix}| later");
        let mut session = draft(&original);
        tab(&mut session);
        assert_draft(&session, &original);
    }
}

#[test]
fn slash_command_arguments_do_not_probe_workspace_paths() {
    let (_root, relative) = fixture();
    let original = format!("/help {relative}/Bui| later");
    let mut session = draft(&original);
    tab(&mut session);
    assert_draft(&session, &original);
}

#[test]
fn command_completion_and_canonical_and_scripted_input_keep_their_behavior() {
    let (_root, relative) = fixture();
    let mut session = draft("/proc|");
    tab(&mut session);
    assert_draft(&session, "/processes |");
    let mut session = draft("/params reset top_p|");
    tab(&mut session);
    assert_draft(&session, "/params reset top_p |");

    let mut session = Session::new("path-completion");
    let mut input = Cursor::new(format!("read {relative}/bui\t tail\n"));
    let line = session.read_command(&mut input, &mut Vec::new()).unwrap();
    assert_eq!(line, Some(format!("read {relative}/bui tail")));
    assert_eq!(
        session.run("script\tprompt", |_| None),
        Action::Prompt("script\tprompt".into())
    );
}
