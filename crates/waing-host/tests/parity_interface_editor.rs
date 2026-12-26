//! Expected drafts and cursors were captured from the Python reference editor,
//! waing.tui.components.multiline_editor.Editor, using the same key sequences.
use waing_host::{
    interactive::Session,
    terminal::Event::{Key, Paste},
};

fn press(s: &mut Session, keys: &[&str]) {
    for k in keys {
        s.input(Key((*k).into()));
    }
}

/// Start from a draft with the cursor at a scalar offset, then press keys.
fn edited(draft: &str, cursor: usize, keys: &[&str]) -> (String, usize) {
    let mut s = Session::new("s");
    s.replace(draft);
    for _ in cursor..draft.chars().count() {
        press(&mut s, &["\x1b[D"]);
    }
    assert_eq!(s.cursor(), cursor, "setup");
    press(&mut s, keys);
    (s.draft().into(), s.cursor())
}

fn check(cases: &[(&str, usize, &[&str], &str, usize)]) {
    for (draft, cursor, keys, want, at) in cases {
        assert_eq!(
            edited(draft, *cursor, keys),
            ((*want).to_owned(), *at),
            "{draft:?} at {cursor} with {keys:?}"
        );
    }
}

#[test]
fn control_keys_move_by_character() {
    check(&[("abc", 3, &["\x02", "\x02", "\x06", "X"], "abXc", 3)]);
}

#[test]
fn word_movement() {
    check(&[
        ("foo bar-baz", 11, &["\x1bb", "X"], "foo bar-Xbaz", 9),
        (
            "foo bar-baz",
            11,
            &["\x1b[1;5D", "\x1b[1;5D", "X"],
            "foo barX-baz",
            8,
        ),
        ("foo bar", 7, &["\x1b[1;3D", "X"], "foo Xbar", 5),
        (
            "foo bar-baz",
            0,
            &["\x1bf", "\x1bf", "X"],
            "foo barX-baz",
            8,
        ),
        ("foo bar", 0, &["\x1b[1;5C", "X"], "fooX bar", 4),
        ("foo bar", 0, &["\x1b[1;5:2C", "X"], "fooX bar", 4),
    ]);
}

#[test]
fn word_deletion() {
    check(&[
        ("foo bar", 7, &["\x17"], "foo ", 4),
        ("foo bar", 7, &["\x1b\x7f"], "foo ", 4),
        ("foo\nbar", 4, &["\x17"], "bar", 0),
        ("hi 😀😀", 5, &["\x17"], "hi ", 3),
        ("foo bar", 0, &["\x1bd"], " bar", 0),
        ("foo bar", 0, &["\x1b[3;3~"], " bar", 0),
    ]);
}

#[test]
fn a_combining_mark_ends_a_word() {
    assert_eq!(
        edited("日本語 e\u{301}a b", 9, &["\x17", "\x17"]),
        ("日本語 e\u{301}".into(), 6)
    );
}

#[test]
fn word_movement_never_splits_a_grapheme() {
    // The reference stops between the base and its mark. An insertion there
    // would detach the mark, so the native cursor rests after the cluster.
    assert_eq!(edited("e\u{301}a", 0, &["\x1bf"]).1, 2);
}

#[test]
fn control_d_deletes_forward() {
    check(&[("abc", 1, &["\x04"], "ac", 1)]);
}

#[test]
fn control_k_stays_on_the_current_line() {
    check(&[
        ("ab\ncd\nef", 4, &["\x0b"], "ab\nc\nef", 4),
        ("ab\ncd", 2, &["\x05", "\x0b", "X"], "abX\ncd", 3),
    ]);
}

#[test]
fn home_and_end_variants_use_the_current_line() {
    for k in ["\x1bOH", "\x1b[1~", "\x1b[7~"] {
        check(&[("ab\ncd", 5, &[k, "X"], "ab\nXcd", 4)]);
    }
    for k in ["\x1bOF", "\x1b[4~", "\x1b[8~"] {
        check(&[("ab\ncd", 0, &[k, "X"], "abX\ncd", 3)]);
    }
}

#[test]
fn page_keys_move_seven_lines_in_a_multiline_draft() {
    let ten = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj";
    check(&[
        (
            ten,
            19,
            &["\x1b[5~", "X"],
            "a\nb\ncX\nd\ne\nf\ng\nh\ni\nj",
            6,
        ),
        (
            ten,
            0,
            &["\x1b[6~", "X"],
            "a\nb\nc\nd\ne\nf\ng\nXh\ni\nj",
            15,
        ),
    ]);
}

#[test]
fn consecutive_kills_join_in_reading_order() {
    check(&[
        (
            "one two three",
            13,
            &["\x17", "\x17", "\x19"],
            "one two three",
            13,
        ),
        (
            "one two three",
            0,
            &["\x1bd", "\x1bd", "\x05", "\x19"],
            " threeone two",
            13,
        ),
        ("one two", 4, &["\x17", "\x0b", "\x19"], "one two", 7),
    ]);
}

#[test]
fn movement_separates_kills() {
    let two = ["\x17", "\x01", "\x05", "\x17", "\x19"];
    check(&[("one two three", 13, &two, "one two ", 8)]);
    let pop = ["\x17", "\x01", "\x05", "\x17", "\x19", "\x1by"];
    check(&[("one two three", 13, &pop, "one three", 9)]);
}

#[test]
fn undo_groups_typed_words() {
    let mut s = Session::new("s");
    for c in "hello world".chars() {
        press(&mut s, &[&c.to_string()]);
    }
    press(&mut s, &["\x1b[45;5u"]);
    assert_eq!((s.draft(), s.cursor()), ("hello", 5));
    press(&mut s, &["\x1b[45;5u"]);
    assert_eq!((s.draft(), s.cursor()), ("", 0));
}

#[test]
fn movement_and_paste_end_an_undo_group() {
    let mut s = Session::new("s");
    press(&mut s, &["a", "b", "\x1b[D", "c", "d", "\x1b[45;5u"]);
    assert_eq!((s.draft(), s.cursor()), ("ab", 1));
    s.input(Paste("--".into()));
    press(&mut s, &["x", "y", "\x1b[45;5u"]);
    assert_eq!((s.draft(), s.cursor()), ("a--b", 3));
}

#[test]
fn vertical_keys_reach_the_edges_without_history() {
    check(&[
        ("abc", 3, &["\x1b[A", "X"], "Xabc", 1),
        ("abc", 0, &["\x1b[B", "X"], "abcX", 4),
    ]);
}

#[test]
fn oldest_history_entry_keeps_the_cursor() {
    let mut s = Session::new("s");
    s.submit("older");
    s.submit("newest");
    s.replace("draft");
    press(&mut s, &["\x1b[A", "\x1b[A", "\x05", "\x1b[A"]);
    assert_eq!((s.draft(), s.cursor()), ("older", 5));
}

#[test]
fn key_releases_do_not_edit() {
    // Positive control first, so an ignored chord cannot satisfy this test.
    assert_eq!(edited("foo bar", 7, &["\x1b[1;5:1D"]).1, 4);
    assert_eq!(edited("foo bar", 7, &["\x1b[1;5:3D"]).1, 7);
}

#[test]
fn yank_pop_rotates_the_ring() {
    let keys = ["\x17", "\x01", "\x05", "\x17", "\x19", "\x1by", "\x19"];
    check(&[("one two three", 13, &keys, "one threethree", 14)]);
}

#[test]
fn kill_ring_holds_thirty_two_entries() {
    let mut s = Session::new("s");
    for i in 0..33 {
        s.replace(&format!("w{i}"));
        press(&mut s, &["\x05", "\x15"]);
    }
    press(&mut s, &["\x19"]);
    for _ in 0..32 {
        press(&mut s, &["\x1by"]);
    }
    assert_eq!(s.draft(), "w32");
}
