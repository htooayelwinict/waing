#![cfg(unix)]
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
};
use waing_host::files::*;
fn fixture() -> (tempfile::TempDir, Files) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::write(p.join("a.txt"), "one\nTwo\nthree\n").unwrap();
    fs::create_dir(p.join("dir")).unwrap();
    fs::write(p.join("dir/b.txt"), "two").unwrap();
    fs::write(p.join(".gitignore"), "skip*").unwrap();
    fs::write(p.join("skip.txt"), "two").unwrap();
    let f = Files::new(p).unwrap();
    (d, f)
}
macro_rules! case {
    ($name:ident,$tool:literal,$args:tt,$text:expr,$details:expr) => {
        #[test]
        fn $name() {
            let (_d, f) = fixture();
            assert_eq!(
                f.execute($tool, json!($args), || false),
                Ok(Output {
                    text: $text.into(),
                    details: $details,
                    image: None
                })
            );
        }
    };
}
case!(lines,"read",{"path":"@a.txt","offset":2,"limit":1},"Two\n\n[2 more lines in file. Use offset=3 to continue.]",Value::Null);
case!(bytes,"read",{"path":"a.txt","byte_offset":1,"byte_limit":2},"ne\n\n[Showing bytes 1-2 of 14. Use byte_offset=3 to continue.]",json!({"byteRange":{"start":1,"endExclusive":3,"totalBytes":14}}));
case!(
    list,
    "ls",
    {},
    ".gitignore\na.txt\ndir/\nskip.txt",
    Value::Null
);
case!(list_limit,"ls",{"limit":2},".gitignore\na.txt\n\n[2 entries limit reached. Use limit=4 for more]",json!({"entryLimitReached":2}));
case!(find,"find",{"pattern":"**/*.txt"},"a.txt\ndir/b.txt",Value::Null);
case!(find_limit,"find",{"pattern":"*.txt","limit":1},"a.txt\n\n[1 results limit reached. Use limit=2 for more, or refine pattern]",json!({"resultLimitReached":1}));
case!(context,"grep",{"pattern":"two","ignoreCase":true,"context":1,"limit":1},"a.txt-1- one\na.txt:2: Two\na.txt-3- three\n\n[1 matches limit reached. Use limit=2 for more, or refine pattern]",json!({"matchLimitReached":1}));
case!(no_match,"grep",{"pattern":"z"},"No matches found",Value::Null);
macro_rules! error {
    ($name:ident,$tool:literal,$args:tt,$msg:literal) => {
        #[test]
        fn $name() {
            let (_d, f) = fixture();
            assert_eq!(f.execute($tool, json!($args), || false), Err($msg.into()));
        }
    };
}
error!(offset,"read",{"path":"a.txt","offset":9},"Offset 9 is beyond end of file (4 lines total)");
error!(mixed,"read",{"path":"a.txt","limit":1,"byte_limit":2},"Cannot combine line pagination (offset/limit) with byte pagination (byte_offset/byte_limit)");
error!(duplicate,"edit",{"path":"a.txt","edits":[{"oldText":"e","newText":"a"}]},"Found 3 occurrences of the text in a.txt. The text must be unique. Please provide more context to make it unique.");
error!(empty,"edit",{"path":"a.txt","edits":[{"oldText":"","newText":"a"}]},"oldText must not be empty in a.txt.");
error!(absent,"edit",{"path":"a.txt","edits":[{"oldText":"missing","newText":"a"}]},"Could not find the exact text in a.txt. The old text must match exactly including all whitespace and newlines.");
error!(identical,"edit",{"path":"a.txt","edits":[{"oldText":"one","newText":"one"}]},"No changes made to a.txt. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected.");
case!(grep_regex_ignore_case,"grep",{"pattern":"^t(w|h).+$","ignoreCase":true,"path":"a.txt"},"a.txt:2: Two\na.txt:3: three",Value::Null);
case!(grep_regex_alternation,"grep",{"pattern":r"^(?:on[e]|t\w{2,4})$","path":"a.txt"},"a.txt:1: one\na.txt:3: three",Value::Null);
case!(grep_regex_boundary,"grep",{"pattern":r"(?i)\btwo\b","path":"a.txt"},"a.txt:2: Two",Value::Null);
case!(grep_regex_negation,"grep",{"pattern":"^[^o]+$","path":"a.txt"},"a.txt:3: three",Value::Null);
case!(grep_regex_nullable_loop,"grep",{"pattern":"^(?:o?)*$","path":"a.txt"},"a.txt:4: ",Value::Null);
case!(grep_regex_lazy,"grep",{"pattern":"^.{3}?$","path":"a.txt"},"a.txt:1: one\na.txt:2: Two",Value::Null);
case!(grep_regex_open_repeat,"grep",{"pattern":"o{1,}n+e","path":"a.txt"},"a.txt:1: one",Value::Null);
case!(grep_regex_escape,"grep",{"pattern":r"\.txt$"},"No matches found",Value::Null);
case!(grep_regex_context,"grep",{"pattern":r"^[Tt][a-z]+o$","path":"a.txt","limit":1,"context":1},"a.txt-1- one\na.txt:2: Two\na.txt-3- three\n\n[1 matches limit reached. Use limit=2 for more, or refine pattern]",json!({"matchLimitReached":1}));
error!(grep_regex_bad_class,"grep",{"pattern":"["},"unterminated character set at position 0");
error!(grep_regex_bad_group,"grep",{"pattern":"("},"missing ), unterminated subpattern at position 0");
error!(grep_regex_bad_repeat,"grep",{"pattern":"a**"},"multiple repeat at position 2");
error!(grep_regex_bad_range,"grep",{"pattern":"[z-a]"},"bad character range z-a at position 1");
error!(grep_regex_bad_count,"grep",{"pattern":"a{3,1}"},"min repeat greater than max repeat at position 2");
error!(grep_regex_backref,"grep",{"pattern":r"(a)\1"},"Unsupported regular expression: backreference at position 3");
error!(grep_regex_lookahead,"grep",{"pattern":"(?=a)"},"Unsupported regular expression: lookahead at position 0");
error!(grep_regex_lookbehind,"grep",{"pattern":"(?<!a)b"},"Unsupported regular expression: lookbehind at position 0");
error!(grep_regex_valid_named_backref,"grep",{"pattern":"(?P<name>a)(?P=name)"},"Unsupported regular expression: named capture (named backreferences unsupported) at position 0");
error!(grep_regex_named_backref,"grep",{"pattern":"(?P=name)"},"Unsupported regular expression: backreference at position 0");
error!(grep_regex_negative_lookahead,"grep",{"pattern":"(?!x)"},"Unsupported regular expression: lookahead at position 0");

#[test]
fn grep_regex_unicode_and_digits() {
    let (d, f) = fixture();
    fs::write(d.path().join("u.txt"), "雪🙂 snow\r\nline 42\r\n²\r\n٣\r\n").unwrap();
    for (pattern, expected) in [
        (r"^\w.\ssnow$", "u.txt:1: 雪🙂 snow"),
        (r"(\w+)\s+\d{2,3}", "u.txt:2: line 42"),
        (r"^\d$", "u.txt:4: ٣"),
    ] {
        let out = f
            .execute("grep", json!({"pattern":pattern,"path":"u.txt"}), || false)
            .unwrap();
        assert_eq!(out.text, expected);
    }
}

#[test]
fn grep_regex_limits_and_ambiguous_repeats() {
    let (d, f) = fixture();
    for pattern in [
        "a.*".repeat(2000),
        "(".repeat(128) + "x" + &")".repeat(128),
        "(a{1000}){1000}".into(),
        "a{99999999999999999999999999}".into(),
    ] {
        assert_eq!(
            f.execute("grep", json!({"pattern":pattern}), || false)
                .unwrap_err(),
            "Regular expression exceeds complexity limit"
        );
    }
    fs::write(d.path().join("x"), "a".repeat(32768)).unwrap();
    let out = f
        .execute("grep", json!({"path":"x","pattern":"((a|aa)*)*b"}), || {
            false
        })
        .unwrap();
    assert_eq!(out.text, "No matches found");
    let expensive = format!("[^{}]", "a".repeat(3000));
    let error = f
        .execute("grep", json!({"pattern":expensive, "path":"x"}), || false)
        .unwrap_err();
    assert_eq!(error, "Regular expression exceeds complexity limit");
}

#[test]
fn grep_regex_can_abort_within_a_long_line() {
    let (d, f) = fixture();
    fs::write(d.path().join("x"), "a".repeat(32768)).unwrap();
    let polls = Cell::new(0);
    let result = f.execute("grep", json!({"path":"x","pattern":"(a|aa)*b"}), || {
        polls.set(polls.get() + 1);
        polls.get() >= 25
    });
    assert_eq!(result.unwrap_err(), "Operation aborted");
}

#[test]
fn missing() {
    let (d, f) = fixture();
    assert_eq!(
        f.execute("read", json!({"path":"missing"}), || false),
        Err(format!(
            "File not found: {}/missing",
            d.path().canonicalize().unwrap().display()
        ))
    );
}
#[test]
fn cancel() {
    let (d, f) = fixture();
    for (name, args) in [
        ("read", json!({"path":"a.txt"})),
        ("ls", json!({})),
        ("find", json!({"pattern":"*"})),
        ("grep", json!({"pattern":"one"})),
        ("write", json!({"path":"new/file","content":"x"})),
        (
            "edit",
            json!({"path":"a.txt","edits":[{"oldText":"one","newText":"a"}]}),
        ),
    ] {
        assert_eq!(
            f.execute(name, args, || true),
            Err("Operation aborted".into())
        );
        assert_eq!(
            fs::read(d.path().join("a.txt")).unwrap(),
            b"one\nTwo\nthree\n"
        );
        assert!(!d.path().join("new").exists());
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 4);
    }
}
#[test]
fn binary() {
    let (d, f) = fixture();
    fs::write(d.path().join("a.txt"), [255, 0]).unwrap();
    assert_eq!(
        f.execute("read", json!({"path":"a.txt"}), || false)
            .unwrap()
            .text,
        "�\0"
    );
}
#[test]
fn image() {
    let (d, f) = fixture();
    fs::write(d.path().join("a.txt"), b"GIF89a").unwrap();
    assert_eq!(
        f.execute("read", json!({"path":"a.txt"}), || false)
            .unwrap()
            .image,
        Some(json!({"type":"image","mime_type":"image/gif","data":"R0lGODlh"}))
    );
}
#[test]
fn oversized() {
    let (d, f) = fixture();
    fs::write(d.path().join("a.txt"), "x".repeat(51201)).unwrap();
    let o = f
        .execute("read", json!({"path":"a.txt"}), || false)
        .unwrap();
    assert_eq!(o.details["truncation"]["firstLineExceedsLimit"], true);
    assert_eq!(
        o.text,
        "[Line 1 is 50.0KB, exceeds 50.0KB limit. Use bash: sed -n '1p' a.txt | head -c 51200]"
    );
}
#[test]
fn head() {
    assert_eq!(truncate("é\nb", 1, 5, false)["content"], "é");
}
#[test]
fn tail() {
    let t = truncate("éé", 2, 3, true);
    assert_eq!(t["lastLinePartial"], true);
    assert_eq!(t["content"], "é");
}
#[test]
fn spool() {
    let (_d, f) = fixture();
    let mut s = Spool::create(&f, 2, 3).unwrap();
    s.append(&[195]).unwrap();
    s.append(&[169, 195, 169]).unwrap();
    s.finish();
    assert_eq!(s.snapshot()["content"], "é");
    assert!(s.append(b"x").is_err());
}
#[test]
fn schema() {
    let a = action_family(&[
        action("get", json!({"p":{"type":"string"}}), None),
        action("set", json!({}), None),
    ]);
    assert_eq!(a["properties"]["action"]["enum"], json!(["get", "set"]));
    assert_eq!(a["oneOf"][0]["required"], json!(["action", "p"]));
    assert_eq!(a["oneOf"].as_array().unwrap().len(), 2);
    assert_eq!(
        a["oneOf"][1],
        json!({"type":"object","properties":{"action":{"const":"set"}},"required":["action"],"additionalProperties":false})
    );
    assert_eq!(a["additionalProperties"], false);
}
#[test]
fn write() {
    let (d, f) = fixture();
    let o = f
        .execute("write", json!({"path":"sub/x","content":"é\n"}), || false)
        .unwrap();
    assert_eq!(o.text, "Successfully wrote 2 bytes to sub/x");
    assert_eq!(
        o.details,
        json!({"path":d.path().canonicalize().unwrap().join("sub/x"),"bytes_written":3,"total_bytes":3,"content_sha256":"edd3a863872a04239eb29ad4bc12fc892b3d4ae57cc7e786a3697816f8e141c2","line_count":1,"final_newline":true})
    );
    assert_eq!(fs::read(d.path().join("sub/x")).unwrap(), "é\n".as_bytes());
}
fn edit(f: &Files, old: &str, new: &str) -> Output {
    f.execute(
        "edit",
        json!({"path":"a.txt","edits":[{"oldText":old,"newText":new}]}),
        || false,
    )
    .unwrap()
}
#[test]
fn diff() {
    let (_d, f) = fixture();
    let o = edit(&f, "Two", "X");
    assert_eq!(o.details["diff"], " 1 one\n-2 Two\n+2 X\n 3 three\n 4 ");
    assert_eq!(
        o.details["patch"],
        "--- a.txt\n+++ a.txt\n@@ -1,3 +1,3 @@\n one\n-Two\n+X\n three\n"
    );
    assert_eq!(o.details["first_changed_line"], 2);
}
#[test]
fn fuzzy() {
    let (d, f) = fixture();
    edit(&f, "one  ", "Hi");
    assert_eq!(
        fs::read_to_string(d.path().join("a.txt")).unwrap(),
        "Hi\nTwo\nthree\n"
    );
}
#[test]
fn concurrent() {
    let (d, f) = fixture();
    let p = d.path().join("a.txt");
    fs::write(&p, "a\nb").unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).unwrap();
    // Delay publication while a second edit enters on the very same path.
    use std::{sync::mpsc, time::Duration};
    let (ready, prepared) = mpsc::channel();
    let (notify, observed) = mpsc::channel();
    std::thread::scope(|s| {
        let dir = d.path();
        let files = &f;
        s.spawn(move || {
            let waiting = Cell::new(false);
            files
                .execute(
                    "edit",
                    json!({"path":"a.txt","edits":[{"oldText":"a","newText":"A"}]}),
                    || {
                        if !waiting.get() && fs::read_dir(dir).unwrap().count() > 4 {
                            waiting.set(true);
                            ready.send(()).unwrap();
                            assert_eq!(observed.recv_timeout(Duration::from_secs(5)), Ok(1));
                            // The next poll is inside the critical section.
                            assert_eq!(
                                observed.recv_timeout(Duration::from_millis(150)),
                                Err(mpsc::RecvTimeoutError::Timeout)
                            );
                        }
                        false
                    },
                )
                .unwrap();
            assert!(waiting.get());
        });
        prepared.recv_timeout(Duration::from_secs(5)).unwrap();
        let polls = Cell::new(0);
        files
            .execute(
                "edit",
                json!({"path":"a.txt","edits":[{"oldText":"b","newText":"B"}]}),
                || {
                    polls.set(polls.get() + 1);
                    if polls.get() <= 2 {
                        let _ = notify.send(polls.get());
                    }
                    false
                },
            )
            .unwrap();
        assert!(polls.get() >= 2);
    });
    assert_eq!(fs::read(&p).unwrap(), b"A\nB");
    assert_eq!(p.metadata().unwrap().permissions().mode() & 511, 0o640);
}
#[test]
fn interrupted() {
    let (d, f) = fixture();
    let r = f.execute("write", json!({"path":"a.txt","content":"bad"}), || {
        fs::read_dir(d.path()).unwrap().count() > 4
    });
    assert_eq!(r, Err("Operation aborted".into()));
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 4);
    assert_eq!(
        fs::read(d.path().join("a.txt")).unwrap(),
        b"one\nTwo\nthree\n"
    );
}
#[test]
fn links() {
    let (d, f) = fixture();
    let p = d.path().join("link");
    symlink("a.txt", &p).unwrap();
    assert_eq!(
        f.execute("read", json!({"path":"link"}), || false)
            .unwrap()
            .text,
        "one\nTwo\nthree\n"
    );
    fs::remove_file(&p).unwrap();
    symlink("../absent", &p).unwrap();
    assert!(
        matches!(f.execute("read",json!({"path":"link"}),||false),Err(e) if e.starts_with("outside_workspace:"))
    );
}
case!(classes,"find",{"pattern":"[b-c].txt"},"dir/b.txt",Value::Null);
#[test]
fn nested_missing() {
    let (d, f) = fixture();
    assert_eq!(
        f.execute("read", json!({"path":"missing/child"}), || false),
        Err(format!(
            "File not found: {}/missing/child",
            d.path().canonicalize().unwrap().display()
        ))
    );
}
#[test]
fn quote() {
    let (d, f) = fixture();
    fs::write(d.path().join("it’s.txt"), "quote").unwrap();
    assert_eq!(
        f.execute("read", json!({"path":"it's.txt"}), || false)
            .map(|o| o.text),
        Ok("quote".into())
    );
}
#[test]
fn long_patch() {
    let (d, f) = fixture();
    fs::write(d.path().join("a.txt"), "a\nb\nc\nd\ne\nf\n").unwrap();
    assert_eq!(
        edit(&f, "a", "X").details["patch"],
        "--- a.txt\n+++ a.txt\n@@ -1,5 +1,5 @@\n-a\n+X\n b\n c\n d\n e\n"
    );
}
#[test]
fn prepared_edit() {
    assert_eq!(
        prepare(
            "edit",
            json!({"path":"x","oldText":"a","newText":"b"}),
            false
        ),
        json!({"path":"x","edits":[{"oldText":"a","newText":"b"}]})
    );
}
#[test]
fn prepared_read() {
    assert_eq!(
        prepare("read", json!({"path":"x","limit":1,"byte_limit":2}), false),
        json!({"path":"x","limit":1})
    );
}
#[test]
fn durable() {
    assert_eq!(
        artifact_page("aé".as_bytes(), 0, 2).map(|o| o.text),
        Ok("a\n\n[Showing bytes 0-0 of 3. Use byte_offset=1 to continue.]".into())
    );
}
#[test]
fn durable_small() {
    assert_eq!(
        artifact_page("aé".as_bytes(), 1, 1),
        Err("byte_limit is too small to reach the next UTF-8 boundary".into())
    );
}
#[test]
fn durable_offset() {
    assert_eq!(
        artifact_page("aé".as_bytes(), 2, 1),
        Err("byte_offset must align to a UTF-8 boundary".into())
    );
}
#[test]
fn bounded() {
    let (d, f) = fixture();
    let mut s = Spool::create(&f, 20, 1024).unwrap();
    start_probe();
    for _ in 0..128 {
        s.append(&[b'x'; 8192]).unwrap()
    }
    s.finish();
    let peak = PEAK.get();
    assert!(peak < 128 * 1024, "peak spool growth {peak}");
    assert!(s.buffered_bytes() <= 2048);
    let snap = s.persist().unwrap();
    assert_eq!(snap["totalBytes"], 1048576);
    let p = d.path().join(snap["fullOutputPath"].as_str().unwrap());
    drop(s);
    assert_eq!(fs::read(&p).unwrap(), vec![b'x'; 1048576]);
    assert_eq!(p.metadata().unwrap().permissions().mode() & 511, 0o600);
}
#[test]
fn persist() {
    let (d, f) = fixture();
    let mut s = Spool::create(&f, 20, 8).unwrap();
    s.append(b"first-part").unwrap();
    let a = s.persist().unwrap();
    s.append(b"-second-part").unwrap();
    s.finish();
    let b = s.persist().unwrap();
    assert_eq!(a["fullOutputPath"], b["fullOutputPath"]);
    assert_eq!(b["content"], "ond-part");
    assert_eq!(
        fs::read(d.path().join(b["fullOutputPath"].as_str().unwrap())).unwrap(),
        b"first-part-second-part"
    );
}

// Additional confinement checks exercise publication while a parent link is
// retargeted. Both candidate directories are inside the same disposable root.
#[test]
fn retarget_before_publish() {
    let (d, f) = fixture();
    let link = d.path().join("alias");
    symlink("dir", &link).unwrap();
    let result = f.execute(
        "write",
        json!({"path":"alias/b.txt","content":"bad"}),
        || {
            if fs::read_dir(d.path().join("dir")).unwrap().count() > 1 {
                fs::remove_file(&link).unwrap();
                symlink(".", &link).unwrap();
            }
            false
        },
    );
    assert_eq!(result, Err("Path changed".into()));
    assert_eq!(fs::read_dir(d.path().join("dir")).unwrap().count(), 1);
    assert_eq!(fs::read(d.path().join("dir/b.txt")).unwrap(), b"two");
    assert!(!d.path().join("b.txt").exists());
}
#[test]
fn denied_before_write() {
    let outer = tempfile::tempdir().unwrap();
    let root = outer.path().join("inside");
    fs::create_dir(&root).unwrap();
    let f = Files::new(&root).unwrap();
    let outside = outer.path().join("absent");
    symlink("../absent", root.join("link")).unwrap();
    for path in ["link", "../absent", outside.to_str().unwrap(), "~/absent"] {
        assert!(
            matches!(f.execute("write",json!({"path":path,"content":"x"}),||false),Err(e) if e.starts_with("outside_workspace:"))
        );
        assert!(!outside.exists());
        assert_eq!(
            fs::read_link(root.join("link")).unwrap(),
            std::path::Path::new("../absent")
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }
}
#[test]
fn overlap_leaves_original() {
    let (d, f) = fixture();
    let path = d.path().join("a.txt");
    fs::write(&path, "a\nb").unwrap();
    let result=f.execute("edit",json!({"path":"a.txt","edits":[{"oldText":"a","newText":"A"},{"oldText":"a\nb","newText":"B"}]}),||false);
    assert_eq!(result,Err("edits[0] and edits[1] overlap in a.txt. Merge them into one edit or target disjoint regions.".into()));
    assert_eq!(fs::read(path).unwrap(), b"a\nb");
}
#[test]
fn grep_line_limit() {
    let (d, f) = fixture();
    fs::write(
        d.path().join("a.txt"),
        format!("needle {}", "x".repeat(500)),
    )
    .unwrap();
    let o = f
        .execute(
            "grep",
            json!({"path":"a.txt","pattern":"needle","literal":true}),
            || false,
        )
        .unwrap();
    assert_eq!(o.details, json!({"linesTruncated":true}));
    assert_eq!(
        o.text,
        format!(
            "a.txt:1: needle {}... [truncated]\n\n[Some lines truncated to 500 chars. Use read tool to see full lines]",
            "x".repeat(493)
        )
    );
}

#[test]
// Deliberate safety difference from Python, which can insert at zero
// when normalization turns an absent whitespace needle into an empty one.
fn no_zero_width_fuzzy_replacement() {
    let (d, f) = fixture();
    let path = d.path().join("a.txt");
    let original = fs::read(&path).unwrap();
    for old in ["   ", "\t"] {
        let result = f.execute(
            "edit",
            json!({"path":"a.txt","edits":[{"oldText":old,"newText":"X"}]}),
            || false,
        );
        assert!(result.is_err(), "absent whitespace matched an empty range");
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    fs::write(&path, "one   two").unwrap();
    edit(&f, "   ", "+");
    assert_eq!(fs::read_to_string(path).unwrap(), "one+two");
}

#[test]
fn stale_in_place_edit_is_rejected() {
    let (d, f) = fixture();
    let path = d.path().join("a.txt");
    let result = f.execute(
        "edit",
        json!({"path":"a.txt","edits":[{"oldText":"one","newText":"ONE"}]}),
        || {
            if fs::read_dir(d.path()).unwrap().count() > 4 {
                fs::write(&path, "one\nTWO\nthree\n").unwrap();
            }
            false
        },
    );
    assert!(result.is_err(), "published a stale edit");
    assert_eq!(fs::read(path).unwrap(), b"one\nTWO\nthree\n");
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 4);
}

#[test]
fn new_file_is_private() {
    let (d, f) = fixture();
    f.execute("write", json!({"path":"new","content":"x"}), || false)
        .unwrap();
    assert_eq!(
        d.path()
            .join("new")
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o077,
        0
    );
}

// Measure only the calling test thread so concurrent fixtures cannot affect the probe.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
thread_local! {
    static LARGEST: Cell<usize> = const { Cell::new(0) };
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}
#[global_allocator]
static ALLOCATOR: Probe = Probe;
struct Probe;
// SAFETY: forward each allocation and deallocation unchanged to System.
// The constant-initialized counter requires no heap allocation.
unsafe impl GlobalAlloc for Probe {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LARGEST.with(|n| n.set(n.get().max(layout.size())));
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            LIVE.set(LIVE.get() + layout.size() as isize);
            PEAK.set(PEAK.get().max(LIVE.get()));
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.set(LIVE.get() - layout.size() as isize);
        unsafe { System.dealloc(ptr, layout) }
    }
}

// Peak growth including many small allocations. Callers retain their inputs
// until the sample ends so releases of existing buffers cannot mask growth.
fn start_probe() {
    LIVE.set(0);
    PEAK.set(0);
    LARGEST.set(0);
}

fn small_page(args: Value) -> Output {
    let (d, f) = fixture();
    fs::File::create(d.path().join("large"))
        .unwrap()
        .set_len(2 * 1024 * 1024)
        .unwrap();
    use std::os::unix::fs::FileExt;
    let file = fs::OpenOptions::new()
        .write(true)
        .open(d.path().join("large"))
        .unwrap();
    file.write_all_at(b"Z", 2097151).unwrap();
    start_probe();
    let page = f.execute("read", args.clone(), || false).unwrap();
    let peak = PEAK.get();
    assert!(
        peak < 1024 * 1024,
        "peak heap growth {peak} bytes for one page"
    );
    page
}

#[test]
fn bounded_byte_read() {
    let page = small_page(json!({"path":"large","byte_offset":2097151,"byte_limit":1}));
    assert_eq!(
        page.text,
        "Z\n\n[Showing bytes 2097151-2097151 of 2097152. End of file.]"
    );
    assert_eq!(
        page.details["byteRange"],
        json!({"start":2097151,"endExclusive":2097152,"totalBytes":2097152})
    );
}

#[test]
fn bounded_line_read() {
    let page = small_page(json!({"path":"large","limit":1}));
    assert_eq!(page.details["truncation"]["totalBytes"], 2097152);
    assert_eq!(
        page.text,
        "[Line 1 is 2.0MB, exceeds 50.0KB limit. Use bash: sed -n '1p' large | head -c 51200]"
    );
}

#[test]
fn line_page_preserves_split_utf8_and_trailing_empty_line() {
    let (d, f) = fixture();
    let selected = format!("{}🌱", "a".repeat(8189));
    fs::write(d.path().join("a.txt"), format!("x\n{selected}\ny\n")).unwrap();
    let page = f
        .execute("read", json!({"path":"a.txt","offset":2,"limit":1}), || {
            false
        })
        .unwrap();
    assert_eq!(
        page.text,
        format!("{selected}\n\n[2 more lines in file. Use offset=3 to continue.]")
    );
}

#[test]
fn invalid_write_creates_no_parents() {
    let (d, f) = fixture();
    for args in [
        json!({"path":"missing/a"}),
        json!({"path":"missing/a","content":false}),
        json!({"path":"missing/a","content":"ok","unexpected":1}),
        json!({"path":"missing/a\u{0}","content":"ok"}),
        json!({"path":"missing/../../a","content":"ok"}),
    ] {
        assert!(f.execute("write", args, || false).is_err());
        assert!(!d.path().join("missing").exists());
    }
}

fn cancel_bulk_read(tool: &str, name: &str, args: Value) {
    let (d, f) = fixture();
    let data = format!("GIF89a{}", "x".repeat(768 * 1024));
    fs::write(d.path().join(name), &data).unwrap();
    // Wait until the reader has actually grown a multi-chunk buffer.
    // A single full allocation or reading to completion before the next
    // cancellation point would exceed the upper bound.
    start_probe();
    let result = f.execute(tool, args, || LARGEST.get() >= 32 * 1024);
    let peak = PEAK.get();
    assert!(peak < 256 * 1024, "allocated {peak} before cancellation");
    assert_eq!(result, Err("Operation aborted".into()));
    assert_eq!(fs::read(d.path().join(name)).unwrap(), data.as_bytes());
}

#[test]
fn cancel_edit_read() {
    cancel_bulk_read(
        "edit",
        "large",
        json!({"path":"large","edits":[{"oldText":"absent","newText":"y"}]}),
    );
}
#[test]
fn cancel_ignore_read() {
    cancel_bulk_read("find", ".gitignore", json!({"pattern":"*"}));
}
#[test]
fn cancel_grep_read() {
    let (d, f) = fixture();
    fs::write(d.path().join("large"), "x".repeat(768 * 1024)).unwrap();
    let polls = Cell::new(0);
    start_probe();
    let result = f.execute("grep", json!({"path":"large","pattern":"absent"}), || {
        polls.set(polls.get() + 1);
        polls.get() == 12
    });
    assert!(PEAK.get() < 256 * 1024);
    assert_eq!(result, Err("Operation aborted".into()));
}
#[test]
fn cancel_image_read() {
    cancel_bulk_read("read", "large", json!({"path":"large"}));
}

#[test]
fn cancel_during_snapshot_validation() {
    let (d, f) = fixture();
    let raw = format!("one{}", "x".repeat(256 * 1024));
    fs::write(d.path().join("a.txt"), &raw).unwrap();
    let polls = Cell::new(0);
    let result = f.execute(
        "edit",
        json!({"path":"a.txt","edits":[{"oldText":"one","newText":"ONE"}]}),
        || {
            if fs::read_dir(d.path()).unwrap().flatten().any(|e| {
                e.file_name().to_string_lossy().ends_with(".tmp")
                    && e.metadata().unwrap().len() == raw.len() as u64
            }) {
                polls.set(polls.get() + 1);
            }
            polls.get() >= 10
        },
    );
    assert_eq!(result, Err("Operation aborted".into()));
    assert_eq!(fs::read_to_string(d.path().join("a.txt")).unwrap(), raw);
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 4);
}

#[test]
fn last_write_poll_precedes_publication() {
    let (d, f) = fixture();
    fs::write(d.path().join("a.txt"), "old").unwrap();
    let complete_polls = Cell::new(0);
    let result = f.execute("write", json!({"path":"a.txt","content":"new"}), || {
        // One check follows sync, another follows path verification
        // immediately before rename. Never calibrate against a successful run.
        if fs::read_dir(d.path()).unwrap().flatten().any(|e| {
            e.file_name().to_string_lossy().ends_with(".tmp")
                && fs::read(e.path()).unwrap() == b"new"
        }) {
            complete_polls.set(complete_polls.get() + 1);
        }
        complete_polls.get() == 2
    });
    assert_eq!(complete_polls.get(), 2);
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 4);
    assert_eq!(result, Err("Operation aborted".into()));
    assert_eq!(fs::read(d.path().join("a.txt")).unwrap(), b"old");
}

#[test]
fn edit_rejects_compatibility_duplicates_without_writing() {
    let (d, f) = fixture();
    for (before, old) in [
        ("A Ａ", "A"),
        ("A\u{30a} A", "A"),
        ("ﬁ fi", "fi"),
        ("é e\u{301}", "é"),
        ("가 가", "가"),
    ] {
        fs::write(d.path().join("x"), before).unwrap();
        let result = f.execute(
            "edit",
            json!({"path":"x","edits":[{"oldText":old,"newText":"B"}]}),
            || false,
        );
        assert_eq!(fs::read_to_string(d.path().join("x")).unwrap(), before);
        assert_eq!(
            result.unwrap_err(),
            "Found 2 occurrences of the text in x. The text must be unique. Please provide more context to make it unique."
        );
    }
}

#[test]
fn edit_uses_nfkc_only_for_fuzzy_spans() {
    let (d, f) = fixture();
    for (before, old, after) in [
        ("ﬃ x", "x", "ﬃ B"),
        ("ﬃ ｘ", "x", "ffi B"),
        ("A\u{30a}\u{301}", "Ǻ", "B"),
        ("각", "각", "B"),
    ] {
        fs::write(d.path().join("x"), before).unwrap();
        f.execute(
            "edit",
            json!({"path":"x","edits":[{"oldText":old,"newText":"B"}]}),
            || false,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(d.path().join("x")).unwrap(), after);
    }
}

#[test]
fn edit_never_applies_a_fuzzy_key_to_original_bytes() {
    let (d, f) = fixture();
    let before = "A\u{30a}";
    fs::write(d.path().join("x"), before).unwrap();
    let result = f.execute(
        "edit",
        json!({"path":"x","edits":[{"oldText":"Ａ","newText":"B"}]}),
        || false,
    );
    assert!(
        result
            .unwrap_err()
            .contains("Could not find the exact text")
    );
    assert_eq!(fs::read_to_string(d.path().join("x")).unwrap(), before);
}

#[test]
fn read_tries_screenshot_and_decomposed_variants_without_leaving_root() {
    let (d, f) = fixture();
    for (actual, query) in [
        ("shot 1\u{202f}PM.png", "shot 1 PM.png"),
        ("shot 2\u{202f}am.png", "@shot 2 am.png"),
        ("cafe\u{301}.txt", "café.txt"),
        ("cafe\u{301}’s.txt", "café's.txt"),
    ] {
        fs::write(d.path().join(actual), actual).unwrap();
        assert_eq!(
            f.execute("read", json!({"path":query}), || false)
                .unwrap()
                .text,
            actual
        );
    }
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("hidden"), "outside").unwrap();
    symlink(
        outside.path().join("hidden"),
        d.path().join("escape\u{202f}AM.png"),
    )
    .unwrap();
    assert!(
        f.execute("read", json!({"path":"escape AM.png"}), || false)
            .is_err()
    );
}

#[test]
fn ls_and_find_classify_links_without_traversing_directories() {
    let (d, f) = fixture();
    symlink("dir", d.path().join("alias-dir")).unwrap();
    symlink("a.txt", d.path().join("alias.txt")).unwrap();
    symlink("../a.txt", d.path().join("dir/nested.txt")).unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), "outside").unwrap();
    symlink(outside.path(), d.path().join("outside")).unwrap();
    symlink(
        outside.path().join("secret.txt"),
        d.path().join("private.txt"),
    )
    .unwrap();
    assert_eq!(
        f.execute("ls", json!({}), || false).unwrap().text,
        ".gitignore\na.txt\nalias-dir/\nalias.txt\ndir/\noutside\nprivate.txt\nskip.txt"
    );
    assert_eq!(
        f.execute("find", json!({"pattern":"*.txt"}), || false)
            .unwrap()
            .text,
        "a.txt\nalias.txt\ndir/b.txt\ndir/nested.txt"
    );
    assert_eq!(
        f.execute("find", json!({"path":"dir","pattern":"*.txt"}), || false)
            .unwrap()
            .text,
        "b.txt\nnested.txt"
    );
}

#[test]
fn grep_edit_and_ignore_process_complete_files_past_one_mib() {
    let (d, f) = fixture();
    let raw = format!("{}\none", "x".repeat(1024 * 1024));
    fs::write(d.path().join("large"), &raw).unwrap();
    let grep = f
        .execute("grep", json!({"path":"large","pattern":"one"}), || false)
        .unwrap();
    assert_eq!(grep.text, "large:2: one");
    assert_eq!(grep.details, Value::Null);
    f.execute(
        "edit",
        json!({"path":"large","edits":[{"oldText":"one","newText":"two"}]}),
        || false,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(d.path().join("large")).unwrap(),
        raw.replacen("one", "two", 1)
    );
    fs::write(
        d.path().join(".gitignore"),
        format!("#{}\nlarge\nskip*\n", "x".repeat(1024 * 1024)),
    )
    .unwrap();
    assert_eq!(
        f.execute("find", json!({"pattern":"*"}), || false)
            .unwrap()
            .text,
        ".gitignore\na.txt\ndir/b.txt"
    );
}

#[test]
fn exact_working_limit_and_oversized_replacement() {
    let (d, f) = fixture();
    let limit = 4 * 1024 * 1024;
    let path = d.path().join("large");
    fs::write(&path, format!("{}\nend", "x".repeat(limit - 4))).unwrap();
    assert_eq!(
        f.execute("grep", json!({"pattern":"end","path":"large"}), || false)
            .unwrap()
            .text,
        "large:2: end"
    );
    fs::write(&path, "x").unwrap();
    let result = f.execute(
        "edit",
        json!({"path":"large","edits":[{"oldText":"x","newText":"x".repeat(limit+1)}]}),
        || false,
    );
    assert_eq!(result, Err("Edit exceeds 4 MiB working limit".into()));
    assert_eq!(fs::read(path).unwrap(), b"x");
}

#[test]
fn grep_plain_ignore_case_does_not_pay_regex_cost() {
    let (d, f) = fixture();
    fs::write(d.path().join("x"), "a".repeat(1024 * 1024)).unwrap();
    for n in [80, 4097] {
        let pattern = format!("{}z", "A".repeat(n));
        assert_eq!(
            f.execute(
                "grep",
                json!({"path":"x","pattern":pattern,"ignoreCase":true}),
                || false
            )
            .unwrap()
            .text,
            "No matches found"
        );
    }
}

#[test]
fn oversized_working_files_fail_explicitly() {
    for (tool, name, args) in [
        (
            "edit",
            "large",
            json!({"path":"large","edits":[{"oldText":"one","newText":"two"}]}),
        ),
        ("find", ".gitignore", json!({"pattern":"*"})),
    ] {
        let (d, f) = fixture();
        let raw = format!("one{}", "x".repeat(4 * 1024 * 1024));
        fs::write(d.path().join(name), &raw).unwrap();
        let result = f.execute(tool, args, || false);
        let source = if tool == "edit" {
            "Edit input"
        } else {
            ".gitignore"
        };
        assert_eq!(result, Err(format!("{source} exceeds 4 MiB working limit")));
        assert_eq!(fs::read_to_string(d.path().join(name)).unwrap(), raw);
    }
}

// 26.07: one named test per built-in file and search tool. Each runs that tool's
// cases from reference/files.json (written by reference/files.py from the Python
// reference) in a fresh copy of the recorded fixture tree, and compares text,
// details, image, error and the resulting file bytes. Paths read as <root>.
mod reference {
    use serde_json::{Value, json};
    use waing_host::files::Files;

    fn decode(text: &str) -> Vec<u8> {
        let mut out = vec![];
        let (mut acc, mut bits) = (0u32, 0);
        for c in text.bytes().filter(|c| *c != b'=') {
            let v = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => panic!("invalid base64"),
            };
            acc = (acc << 6) | v as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1 << bits) - 1;
            }
        }
        out
    }
    fn encode(bytes: &[u8]) -> String {
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |a, (i, b)| a | (*b as u32) << (16 - 8 * i));
            for i in 0..4 {
                out.push(if i <= chunk.len() {
                    T[(n >> (18 - 6 * i) & 63) as usize] as char
                } else {
                    '='
                });
            }
        }
        out
    }
    fn clean(v: Value, roots: &[String]) -> Value {
        match v {
            Value::String(s) => {
                Value::String(roots.iter().fold(s, |s, r| s.replace(r.as_str(), "<root>")))
            }
            Value::Array(a) => Value::Array(a.into_iter().map(|x| clean(x, roots)).collect()),
            Value::Object(o) => {
                Value::Object(o.into_iter().map(|(k, x)| (k, clean(x, roots))).collect())
            }
            other => other,
        }
    }
    fn run(tool: &str) {
        let record: Value = serde_json::from_str(include_str!("reference/files.json")).unwrap();
        let cases: Vec<&Value> = record["cases"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c[0] == tool)
            .collect();
        assert!(!cases.is_empty(), "no reference cases for {tool}");
        let mut diffs = vec![];
        for case in &cases {
            let dir = tempfile::tempdir().unwrap();
            for (name, data) in record["fixture"].as_object().unwrap() {
                let path = dir.path().join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, decode(data.as_str().unwrap())).unwrap();
            }
            let canonical = dir.path().canonicalize().unwrap();
            let roots = [
                canonical.display().to_string(),
                dir.path().display().to_string(),
            ];
            let files = Files::new(dir.path()).unwrap();
            let mut got =
                json!({"text":null,"details":null,"image":null,"error":null,"after":null});
            match files.execute(tool, case[1].clone(), || false) {
                Ok(o) => {
                    got["text"] = json!(o.text);
                    got["details"] = o.details;
                    got["image"] = o.image.unwrap_or(Value::Null);
                }
                Err(e) => got["error"] = json!(e),
            }
            if let Some(target) = case[2].as_str() {
                let path = dir.path().join(target);
                if case[3]["after"].is_null() {
                    assert!(!path.exists(), "failed {tool} created {target}");
                } else {
                    got["after"] = json!(encode(&std::fs::read(path).unwrap()));
                }
            }
            let got = clean(got, &roots);
            if got != case[3] {
                diffs.push(format!(
                    "{tool} {}:\n  native    {got}\n  reference {}",
                    case[1], case[3]
                ));
            }
        }
        assert!(
            diffs.is_empty(),
            "reference diff: {} of {} {tool} cases differ from the Python reference:\n{}",
            diffs.len(),
            cases.len(),
            diffs.join("\n")
        );
    }
    #[test]
    fn read_tool_matches_reference() {
        run("read")
    }
    #[test]
    fn ls_tool_matches_reference() {
        run("ls")
    }
    #[test]
    fn find_tool_matches_reference() {
        run("find")
    }
    #[test]
    fn grep_tool_matches_reference() {
        run("grep")
    }
    #[test]
    fn write_tool_matches_reference() {
        run("write")
    }
    #[test]
    fn edit_tool_matches_reference() {
        run("edit")
    }
}

#[test]
fn read_sources_visit_the_same_spelling_as_execute() {
    use std::io::Read;
    let (d, f) = fixture();
    for (actual, requested) in [
        ("shot 1\u{202f}PM.png", "shot 1 PM.png"),
        ("Cafe\u{301}’s.txt", "Café's.txt"),
    ] {
        fs::write(d.path().join(actual), "marker").unwrap();
        let args = json!({"path":requested});
        let mut seen = String::new();
        assert!(
            f.sources("read", &args, &|| false, &mut |file| {
                file.read_to_string(&mut seen).unwrap();
                Ok(true)
            })
            .unwrap()
        );
        assert_eq!(seen, "marker");
        assert_eq!(f.execute("read", args, || false).unwrap().text, seen);
    }
}

#[test]
fn grep_streams_past_four_mib_and_keeps_only_a_display_prefix() {
    let (d, f) = fixture();
    let path = d.path().join("case.txt");
    let big = "x".repeat(4 * 1024 * 1024);
    fs::write(&path, format!("one\n{big}")).unwrap();
    let grep = |pattern: &str| {
        f.execute("grep", json!({"path":"case.txt","pattern":pattern}), || {
            false
        })
        .unwrap()
    };
    assert_eq!(grep("one").text, "case.txt:1: one");
    fs::write(&path, format!("{big}needle\nafter\n")).unwrap();
    let expected = format!(
        "case.txt:1: {}... [truncated]\n\n[Some lines truncated to 500 chars. Use read tool to see full lines]",
        "x".repeat(500)
    );
    for pattern in ["needle", "needle$"] {
        start_probe();
        let out = grep(pattern);
        let peak = PEAK.get();
        assert_eq!(out.text, expected);
        assert!(peak < 256 * 1024, "{pattern} used {peak} bytes");
    }
    assert_eq!(grep("after").text, "case.txt:2: after");
}

#[test]
fn grep_stream_keeps_overlapping_context_newlines_and_split_utf8() {
    let (d, f) = fixture();
    let path = d.path().join("case.txt");
    let grep = |pattern: &str, context| {
        f.execute(
            "grep",
            json!({"path":"case.txt","pattern":pattern,"context":context}),
            || false,
        )
        .unwrap()
        .text
    };
    fs::write(&path, b"one\r\ntwo\rtwo\nend\n").unwrap();
    assert_eq!(
        grep("two", 1),
        "case.txt-1- one\ncase.txt:2: two\ncase.txt-3- two\ncase.txt-2- two\ncase.txt:3: two\ncase.txt-4- end"
    );
    assert_eq!(grep("^$", 0), "case.txt:5: ");
    for n in [8190, 8191, 8192] {
        fs::write(&path, format!("{}雪\r\nnext\n", "x".repeat(n))).unwrap();
        assert!(grep("x雪$", 0).starts_with("case.txt:1: "));
        assert!(grep("x雪", 0).starts_with("case.txt:1: "));
    }
    let mut content = vec![b'x'; 8191];
    content.extend_from_slice(b"\r\nab\xffcd\rfinal");
    fs::write(&path, content).unwrap();
    assert_eq!(grep("abcd", 0), "case.txt:2: abcd");
    assert_eq!(grep("final", 1), "case.txt-2- abcd\ncase.txt:3: final");
}

#[test]
fn grep_large_context_is_bounded_by_output() {
    let (d, f) = fixture();
    fs::write(
        d.path().join("many"),
        format!("{}hit", "skip\n".repeat(100_000)),
    )
    .unwrap();
    let args = json!({"path":"many","pattern":"hit","context":1_000_000_000});
    start_probe();
    let out = f.execute("grep", args, || false).unwrap();
    let peak = PEAK.get();
    assert!(out.text.starts_with("many-1- skip\nmany-2- skip\n"));
    assert!(out.text.ends_with("[50.0KB limit reached]"));
    assert!(peak < 2 * 1024 * 1024, "peak {peak}");
}

#[test]
fn grep_unicode_regex_equivalents_and_literal_control() {
    let (d, f) = fixture();
    let path = d.path().join("x");
    for (text, pattern, expected) in [
        ("ſ", "s", true),
        ("s", "ſ", true),
        ("ſ", "^s$", true),
        ("ſ", "[S-Z]", true),
        ("ς", "σ", true),
        ("Σ", "ς", true),
        ("µ", "μ", true),
        ("ı", "i", true),
        ("İ", "i", true),
        ("K", "k", true),
        ("ﬅ", "ﬆ", true),
        ("ß", "ss", false),
        ("ß", "s", false),
    ] {
        fs::write(&path, text).unwrap();
        let out = f
            .execute(
                "grep",
                json!({"path":"x","ignoreCase":true,"pattern":pattern}),
                || false,
            )
            .unwrap();
        let want = if expected {
            format!("x:1: {text}")
        } else {
            "No matches found".into()
        };
        assert_eq!(out.text, want, "{pattern} against {text}");
    }
    fs::write(path, "ſ").unwrap();
    assert_eq!(
        f.execute(
            "grep",
            json!({"path":"x","pattern":"s","ignoreCase":true,"literal":true}),
            || false
        )
        .unwrap()
        .text,
        "No matches found"
    );
}

#[test]
fn grep_regex_boundaries_are_inclusive_and_budget_spans_lines() {
    let (d, f) = fixture();
    let path = d.path().join("x");
    fs::write(&path, "a").unwrap();
    let run = |pattern: String| f.execute("grep", json!({"path":"x","pattern":pattern}), || false);
    let limit = "Regular expression exceeds complexity limit";
    for (ok, over) in [
        (
            format!("[{}]", "a".repeat(4094)),
            format!("[{}]", "a".repeat(4095)),
        ),
        (
            "(".repeat(48) + "a" + &")".repeat(48),
            "(".repeat(49) + "a" + &")".repeat(49),
        ),
        ("a{4093}".into(), "a{4094}".into()),
    ] {
        assert!(run(ok).is_ok());
        assert_eq!(run(over).unwrap_err(), limit);
    }
    // 2,048 visits per 'a', then a visit for the end of each logical line.
    let pattern = format!("[^{}]", "a".repeat(2047));
    let exact = "a".repeat(32767) + &"\n".repeat(2047);
    fs::write(&path, &exact).unwrap();
    assert_eq!(run(pattern.clone()).unwrap().text, "No matches found");
    fs::write(&path, exact + "\n").unwrap();
    assert_eq!(run(pattern).unwrap_err(), limit);
}

#[test]
fn oversized_normalized_edit_reports_its_distinct_limit_without_writing() {
    let (d, f) = fixture();
    // U+FDFA expands into 18 scalars in Unicode 15.1 NFKC.
    let raw = format!("one\n{}", "\u{fdfa}".repeat(233017));
    let path = d.path().join("case.txt");
    fs::write(&path, &raw).unwrap();
    assert!(raw.len() < 1024 * 1024);
    let result = f.execute(
        "edit",
        json!({"path":"case.txt","edits":[{"oldText":"one","newText":"two"}]}),
        || false,
    );
    assert_eq!(
        result,
        Err("Unicode normalization exceeds 4194304 scalar working limit".into())
    );
    assert_eq!(fs::read_to_string(path).unwrap(), raw);
}

#[test]
fn grep_assertions_and_overlapping_needles_span_buffers() {
    let (d, f) = fixture();
    let path = d.path().join("x");
    let search = |pattern: &str| {
        f.execute("grep", json!({"path":"x","pattern":pattern}), || false)
            .unwrap()
            .text
    };
    fs::write(&path, format!("{}ab", "a".repeat(8192))).unwrap();
    for pattern in ["aaab", "a+b$", "a\\Bb"] {
        assert!(search(pattern).starts_with("x:1: "), "{pattern}");
    }
    for pattern in ["^ab", "a$", "a\\bab"] {
        assert_eq!(search(pattern), "No matches found", "{pattern}");
    }
    fs::write(&path, format!("{}\r\n\r\nlast\n", "a".repeat(8191))).unwrap();
    assert_eq!(search("^$"), "x:2: \nx:4: ");
}

#[test]
fn grep_literal_sigma_uses_the_entire_line_across_reads() {
    let (d, f) = fixture();
    let marks = "\u{301}".repeat(10_000);
    for (n, tail, final_form) in [
        (8189, "AΣB".to_owned(), false),
        (8191, "AΣ".to_owned(), true),
        (8189, format!("AΣ{marks}B"), false),
        (8189, format!("AΣ{marks}."), true),
    ] {
        fs::write(d.path().join("x"), format!("{}{tail}", "x".repeat(n))).unwrap();
        for (pattern, expected) in [("aσ", !final_form), ("aς", final_form)] {
            let out = f
                .execute(
                    "grep",
                    json!({"path":"x","pattern":pattern,"ignoreCase":true,"literal":true}),
                    || false,
                )
                .unwrap();
            assert_eq!(
                out.text.starts_with("x:1: "),
                expected,
                "{n} {} {pattern}",
                tail.len()
            );
        }
    }
}

mod grep_truncation {
    use super::*;

    // Python grep.py + truncate_head at the same 50 KiB ceiling. The first
    // 33 formatted lines fit. Row 34 and all later rows are metadata only.
    fn snow(n: usize, longer_last: bool, context: usize, limit: usize) -> Output {
        let (d, f) = fixture();
        let mut data = format!("{}\n", "雪".repeat(500)).repeat(n);
        if longer_last {
            data.insert(data.len() - 1, '雪');
        }
        fs::write(d.path().join("case.txt"), data).unwrap();
        let mut args = json!({"path":"case.txt","pattern":"雪"});
        if context > 0 {
            args["context"] = json!(context);
        }
        if limit != 100 {
            args["limit"] = json!(limit);
        }
        f.execute("grep", args, || false).unwrap()
    }

    fn check_output(
        out: Output,
        visible: &str,
        total: usize,
        bytes: usize,
        limit: Option<usize>,
        shortened: bool,
    ) {
        let mut details = json!({"truncation":{
            "content":visible, "truncated":true,"truncatedBy":"bytes",
            "totalLines":total,"totalBytes":bytes,"outputLines":33,"outputBytes":visible.len(),
            "lastLinePartial":false,"firstLineExceedsLimit":false,
            "maxLines":9223372036854775807_u64,"maxBytes":51200
        }});
        let mut notices = String::new();
        if let Some(n) = limit {
            details["matchLimitReached"] = json!(n);
            notices.push_str(&format!(
                "{n} matches limit reached. Use limit={} for more, or refine pattern. ",
                n * 2
            ));
        }
        notices.push_str("50.0KB limit reached");
        if shortened {
            details["linesTruncated"] = json!(true);
            notices
                .push_str(". Some lines truncated to 500 chars. Use read tool to see full lines");
        }
        // Diagnose a count mismatch without printing the full 50 KiB body.
        assert_eq!(out.details["truncation"]["totalLines"], total);
        assert_eq!(out.details["truncation"]["totalBytes"], bytes);
        assert_eq!(out.details, details);
        assert_eq!(out.text, format!("{visible}\n\n[{notices}]"));
    }

    fn prefix() -> String {
        let line = "雪".repeat(500);
        (1..=33)
            .map(|i| format!("case.txt:{i}: {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn first_clipped_row_34_matches_python() {
        let visible = prefix();
        assert_eq!(visible.len(), 49952);
        check_output(snow(34, false, 0, 100), &visible, 34, 51466, None, false);
    }

    #[test]
    fn hidden_row_35_counts_bytes_and_shortening() {
        let visible = prefix();
        check_output(snow(35, false, 0, 100), &visible, 35, 52980, None, false);
        check_output(snow(35, true, 0, 100), &visible, 35, 52995, None, true);
    }

    #[test]
    fn default_100_matches_keep_both_notices_and_ignore_row_101() {
        let visible = prefix();
        check_output(
            snow(100, false, 0, 100),
            &visible,
            100,
            151391,
            Some(100),
            false,
        );
        check_output(
            snow(100, true, 0, 100),
            &visible,
            100,
            151406,
            Some(100),
            true,
        );
        check_output(
            snow(101, true, 0, 100),
            &visible,
            100,
            151391,
            Some(100),
            false,
        );
    }

    #[test]
    fn hidden_context_counts_repeated_rows_including_the_empty_last_row() {
        let line = "雪".repeat(500);
        let mut rows = Vec::new();
        for hit in 1usize..=6 {
            for i in hit.saturating_sub(3).max(1)..=hit + 3 {
                let sep = if i == hit { ':' } else { '-' };
                rows.push(format!("case.txt{sep}{i}{sep} {line}"));
            }
        }
        let visible = rows[..33].join("\n");
        assert_eq!(visible.len(), 49928);
        check_output(
            snow(100, true, 3, 100),
            &visible,
            691,
            1041683,
            Some(100),
            true,
        );
        let visible = (1..=33)
            .map(|i| {
                if i == 1 {
                    format!("case.txt:1: {line}")
                } else {
                    format!("case.txt-{i}- {line}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        check_output(
            snow(100, true, 1_000_000, 3),
            &visible,
            303,
            454265,
            Some(3),
            true,
        );
    }

    #[test]
    fn huge_overlapping_windows_count_without_retaining_the_file() {
        let (d, f) = fixture();
        fs::write(d.path().join("x"), "a\n".repeat(100_000)).unwrap();
        let args = json!({"path":"x","pattern":"a","context":1_000_000_000});
        start_probe();
        let out = f.execute("grep", args, || false).unwrap();
        let peak = PEAK.get();
        assert_eq!(out.details["truncation"]["totalLines"], 10_000_100);
        // 100,000 nonempty rows plus one final empty row in each window.
        let single: usize = (1..=100_000)
            .map(|i| format!("x-{i}- a\n").len())
            .sum::<usize>()
            + "x-100001- \n".len();
        assert_eq!(out.details["truncation"]["totalBytes"], 100 * single - 1);
        assert!(peak < 2 * 1024 * 1024, "peak {peak}");
    }
    #[test]
    fn embedded_newlines_in_paths_count_as_physical_output_lines() {
        let (d, f) = fixture();
        let line = "雪".repeat(500);
        fs::write(d.path().join("case\n.txt"), format!("{line}\n").repeat(100)).unwrap();
        let out = f
            .execute("grep", json!({"path":"case\n.txt","pattern":"雪"}), || {
                false
            })
            .unwrap();
        let visible = (1..=33)
            .map(|i| format!("case\n.txt:{i}: {line}\n"))
            .collect::<String>()
            + "case";
        assert_eq!(out.details["truncation"]["totalLines"], 200);
        assert_eq!(out.details["truncation"]["totalBytes"], 151491);
        assert_eq!(out.details["truncation"]["outputLines"], 67);
        assert_eq!(out.details["truncation"]["outputBytes"], 49990);
        assert_eq!(out.details["truncation"]["content"], visible);
        assert_eq!(
            out.text,
            format!(
                "{visible}\n\n[100 matches limit reached. Use limit=200 for more, or refine pattern. 50.0KB limit reached]"
            )
        );
    }

    #[test]
    fn can_cancel_while_counting_after_clipping() {
        let (d, f) = fixture();
        fs::write(
            d.path().join("case.txt"),
            format!("{}\n", "雪".repeat(500)).repeat(100),
        )
        .unwrap();
        let probes = std::cell::Cell::new(0usize);
        let args = json!({"path":"case.txt","pattern":"雪","limit":34});
        let clipped = f
            .execute("grep", args, || {
                probes.set(probes.get() + 1);
                false
            })
            .unwrap();
        assert_eq!(clipped.details["truncation"]["totalLines"], 34);
        let after = probes.get() + 3;
        probes.set(0);
        let result = f.execute("grep", json!({"path":"case.txt","pattern":"雪"}), || {
            probes.set(probes.get() + 1);
            probes.get() > after
        });
        assert!(matches!(result,Err(e) if e=="Operation aborted"));
    }

    #[test]
    fn later_file_supplies_hidden_shortened_match_and_last_separator() {
        let (d, f) = fixture();
        fs::write(
            d.path().join("case.txt"),
            format!("{}\n", "雪".repeat(500)).repeat(34),
        )
        .unwrap();
        fs::write(d.path().join("next.txt"), "雪".repeat(501)).unwrap();
        let out = f
            .execute("grep", json!({"pattern":"雪","limit":35}), || false)
            .unwrap();
        check_output(out, &prefix(), 35, 52994, Some(35), true);
    }
}
