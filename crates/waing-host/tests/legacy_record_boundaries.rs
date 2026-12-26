#![cfg(unix)]
use std::fs;
use waing_host::contracts::sessions::Session;

// Python SessionStore._load_records uses bytes.splitlines(keepends=True).
fn prefix(end: &str) -> Vec<u8> {
    [
        r#"{"type":"session","id":"history","version":3,"cwd":"/work"}"#,
        r#"{"type":"message","id":"old","parentId":null,"message":{"role":"user","content":"old","timestamp":1}}"#,
        "",
    ].join(end).into_bytes()
}

#[test]
fn python_record_boundaries_preserve_the_prefix_and_recover_only_the_torn_tail() {
    for end in ["\n", "\r\n", "\r"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let prefix = prefix(end);
        let tail = br#"{"id":"bad"#;
        let original = [prefix.as_slice(), tail].concat();
        fs::write(&path, &original).unwrap();
        assert!(Session::read(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        let recovered = Session::open(&path).unwrap();
        assert_eq!(recovered.leaf.as_deref(), Some("old"));
        assert_eq!(fs::read(recovered.recovered_tail.unwrap()).unwrap(), tail);
        assert_eq!(fs::read(&path).unwrap(), prefix);
        let mut reopened = Session::open(&path).unwrap();
        let message = reopened.history().unwrap().remove(0);
        let id = reopened.append(&message).unwrap();
        assert_eq!(fs::read(&path).unwrap()[prefix.len()], b'{');
        let saved = Session::read(&path).unwrap();
        assert_eq!(saved.leaf, Some(id));
        assert_eq!(saved.entries[1]["parentId"], "old");
    }
}

#[test]
fn terminated_corruption_is_line_three_and_never_repaired() {
    for end in ["\n", "\r\n", "\r"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let original = [
            prefix(end),
            br#"{"id":"bad"#.to_vec(),
            end.as_bytes().to_vec(),
        ]
        .concat();
        fs::write(&path, &original).unwrap();
        let error = Session::open(&path).err().unwrap();
        assert_eq!(error.to_string(), "corrupt session at line 3");
        assert_eq!(fs::read(&path).unwrap(), original);
    }
}
