#![cfg(unix)]
use serde_json::{Value, json};
use std::{fs, path::Path};
use waing_core::{
    Message,
    sessions::{Cut, Session},
};

fn transcript() -> Vec<Message> {
    serde_json::from_value(json!([
        {"role":"user","content":"run check"},
        {"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"check","arguments":{}}],"stop_reason":"toolUse"},
        {"role":"toolResult","tool_call_id":"c1","tool_name":"check","content":"line 17 ✓"},
        {"role":"assistant","content":"done ✓","stop_reason":"stop"}
    ])).unwrap()
}
fn write(path: &Path) -> Session {
    let mut journal = Session::create(path, "/workspace", "chat").unwrap();
    journal
        .append(&serde_json::from_value(json!({"role":"user","content":"old"})).unwrap())
        .unwrap();
    journal.append_transcript("op-17", &transcript()).unwrap();
    let summary = serde_json::from_value(json!({
        "role":"compactionSummary", "summary":"earlier", "tokensBefore":2048,
        "details":{"source":"ordinary"}
    }))
    .unwrap();
    let cut = Cut {
        at: 0,
        context: 5,
        first_kept: 1,
        summary,
    };
    journal.append_turn("cut", &[], &[cut]).unwrap();
    journal
}

#[test]
fn native_strings_use_released_blocks_and_replay_without_a_second_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.jsonl");
    let journal = write(&path);
    let history = journal.history_entries().unwrap();
    assert_eq!(history.len(), 5);
    assert_eq!(history[3].1.fields["content"], "line 17 ✓");
    assert_eq!(history[4].1.fields["content"], "done ✓");
    let export = dir.path().join("export.jsonl");
    let fork = dir.path().join("fork.jsonl");
    journal.export(&export).unwrap();
    journal.fork(&fork, "fork").unwrap();
    drop(journal);
    for file in [&path, &export, &fork] {
        let before = fs::read_to_string(file).unwrap();
        let rows: Vec<Value> = before
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[2]["message"]["content"], "run check");
        assert_eq!(
            rows[4]["message"]["content"],
            json!([{"type":"text","text":"line 17 ✓"}])
        );
        assert_eq!(
            rows[5]["message"]["content"],
            json!([{"type":"text","text":"done ✓"}])
        );
        let mut reopened = Session::open(file).unwrap();
        assert_eq!(reopened.history_entries().unwrap(), history);
        reopened.append_transcript("op-17", &transcript()).unwrap();
        let mut changed = transcript();
        changed[3]
            .fields
            .insert("content".into(), json!("different"));
        assert!(reopened.append_transcript("op-17", &changed).is_err());
        assert_eq!(fs::read_to_string(file).unwrap(), before);
    }
}


#[test]
fn existing_strings_and_signed_blocks_keep_their_exact_native_shape() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.jsonl");
    let old = concat!(
        r#"{"type":"session","version":3,"id":"chat","cwd":"/workspace"}"#,
        "\n",
        r#"{"type":"message","id":"a","parentId":null,"nativeOperation":"old","message":{"role":"assistant","content":"prior","timestamp":1}}"#,
        "\n"
    );
    fs::write(&path, old).unwrap();
    let mut journal = Session::open(&path).unwrap();
    journal
        .append_transcript(
            "old",
            &[serde_json::from_value(json!({"role":"assistant","content":"prior"})).unwrap()],
        )
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), old);
    let blocks = json!([{"type":"text","text":"signed","textSignature":"proof"}]);
    journal
        .append_entry(json!({"type":"message","nativeStringContent":true,
        "message":{"role":"assistant","content":blocks}}))
        .unwrap();
    let reopened = Session::read(&path).unwrap();
    assert_eq!(reopened.entries, journal.entries);
    assert_eq!(
        reopened.history().unwrap()[1].fields["content"][0]["text_signature"],
        "proof"
    );
}

#[test]
fn raw_entry_cannot_change_its_shape_on_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("raw.jsonl");
    let mut journal = Session::create(&path, "/workspace", "chat").unwrap();
    let original = fs::read(&path).unwrap();
    for content in [json!("text"), json!([{"type":"text","text":"text"}])] {
        let row = json!({"type":"message","nativeStringContent":true,
            "message":{"role":"assistant","content":content}});
        assert!(journal.append_entry(row).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(journal.entries.is_empty());
    }
}
