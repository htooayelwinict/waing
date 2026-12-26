//! A turn that compacted is saved as Python saves it: the compaction row sits
//! between the messages before and after it, and names the first kept row
//! (`waing/coding_agent/compaction_adapter.py:155-192`, `session_store.py:870-890`).
#![cfg(unix)]
use serde_json::{Value, json};
use std::{fs, path::Path};
use waing_host::contracts::{
    Message,
    sessions::{self, Cut, Session},
};

fn user(text: &str) -> Message {
    serde_json::from_value(json!({"role":"user","content":text,"timestamp":1})).unwrap()
}
fn said(text: &str) -> Message {
    serde_json::from_value(json!({"role":"assistant","content":[{"type":"text","text":text}],
        "stop_reason":"stop","timestamp":1}))
    .unwrap()
}
/// An answer the provider refused or that failed, with its reason.
fn failed(reason: &str) -> Message {
    serde_json::from_value(json!({"role":"assistant","content":[],
        "stop_reason":"error","error_message":reason,"timestamp":1}))
    .unwrap()
}
/// The chat as it reopens: each message's role and text.
fn reopened(p: &Path) -> Vec<(String, String)> {
    let session = Session::read(p).unwrap();
    let texts = texts(&session);
    let roles = session.history().unwrap().into_iter().map(|m| m.role);
    roles.zip(texts).collect()
}
fn pair(role: &str, text: &str) -> (String, String) {
    (role.to_owned(), text.to_owned())
}
fn summary(text: &str) -> Message {
    serde_json::from_value(
        json!({"role":"compactionSummary","summary":text,"tokensBefore":900,
        "details":{"summaryFallback":false}}),
    )
    .unwrap()
}
/// A chat with the rows e0..e{n-1}.
fn fixture(p: &Path, n: usize) {
    let mut text = String::from(
        r#"{"type":"session","id":"history","version":3,"cwd":"/work","timestamp":"2024-01-01T00:00:00Z"}"#,
    );
    for i in 0..n {
        let parent = if i == 0 {
            Value::Null
        } else {
            json!(format!("e{}", i - 1))
        };
        let row = json!({"type":"message","id":format!("e{i}"),"parentId":parent,
            "message":{"role":"user","content":format!("old {i}"),"timestamp":1}});
        text.push('\n');
        text.push_str(&row.to_string());
    }
    fs::write(p, text).unwrap();
}
fn rows(p: &Path) -> Vec<Value> {
    fs::read_to_string(p)
        .unwrap()
        .lines()
        .skip(1)
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
fn texts(session: &Session) -> Vec<String> {
    session
        .history()
        .unwrap()
        .iter()
        .map(|m| match m.role.as_str() {
            "compactionSummary" => format!("[{}]", m.fields["summary"].as_str().unwrap()),
            _ => m.text(),
        })
        .collect()
}

/// Preflight compacted after the prompt: the row follows the prompt, names a
/// row from before the turn, and the next start sees summary, tail and answer.
#[test]
fn a_compaction_inside_a_turn_is_saved_where_it_ran() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let mut session = Session::open(&p).unwrap();
    // The context was e0..e5 and the prompt; the kept tail began at e4.
    let cut = Cut {
        at: 1,
        first_kept: 4,
        context: 7,
        summary: summary("checkpoint"),
    };
    session
        .append_turn("op", &[user("prompt"), user("answer")], &[cut])
        .unwrap();

    let saved = rows(&p);
    let kinds: Vec<_> = saved[6..].iter().map(|r| r["type"].clone()).collect();
    assert_eq!(kinds, ["message", "compaction", "message"]);
    let row = &saved[7];
    assert_eq!(row["summary"], "checkpoint");
    assert_eq!(row["firstKeptEntryId"], "e4");
    assert_eq!(row["tokensBefore"], 900);
    assert_eq!(row["details"]["summaryFallback"], false);
    assert_eq!(row["parentId"], saved[6]["id"]);
    assert_eq!(saved[8]["parentId"], row["id"]);
    assert_eq!(row["nativeOperation"], "op");
    let reopened = Session::read(&p).unwrap();
    assert_eq!(
        texts(&reopened),
        ["[checkpoint]", "old 4", "old 5", "prompt", "answer"]
    );
}

/// Post-response compacted after the answer and kept only this turn's rows.
#[test]
fn a_compaction_after_the_answer_can_keep_rows_of_its_own_turn() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 3);
    let mut session = Session::open(&p).unwrap();
    let cut = Cut {
        at: 2,
        first_kept: 4,
        context: 5,
        summary: summary("later"),
    };
    session
        .append_turn("op", &[user("prompt"), user("answer")], &[cut])
        .unwrap();

    let saved = rows(&p);
    assert_eq!(saved[5]["type"], "compaction");
    assert_eq!(saved[5]["firstKeptEntryId"], saved[4]["id"]);
    assert_eq!(texts(&Session::read(&p).unwrap()), ["[later]", "answer"]);
}

/// The second compaction of a turn counts from the first one's summary.
#[test]
fn two_compactions_in_one_turn_each_count_from_their_own_context() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 4);
    let mut session = Session::open(&p).unwrap();
    let cuts = [
        // e0..e3 and the prompt; kept from e3.
        Cut {
            at: 1,
            first_kept: 3,
            context: 5,
            summary: summary("first"),
        },
        // [first], e3, prompt, answer; kept from the answer.
        Cut {
            at: 2,
            first_kept: 3,
            context: 4,
            summary: summary("second"),
        },
    ];
    session
        .append_turn("op", &[user("prompt"), user("answer")], &cuts)
        .unwrap();

    let saved = rows(&p);
    let kinds: Vec<_> = saved[4..].iter().map(|r| r["type"].clone()).collect();
    assert_eq!(kinds, ["message", "compaction", "message", "compaction"]);
    assert_eq!(saved[5]["firstKeptEntryId"], "e3");
    assert_eq!(saved[7]["firstKeptEntryId"], saved[6]["id"]);
    assert_eq!(texts(&Session::read(&p).unwrap()), ["[second]", "answer"]);
}

/// With no kept tail the row says so in Python's way: an empty ID, which
/// matches no row. A missing ID would keep everything.
#[test]
fn a_compaction_that_kept_nothing_names_no_row() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 2);
    let mut session = Session::open(&p).unwrap();
    let cut = Cut {
        at: 1,
        first_kept: 3,
        context: 3,
        summary: summary("all"),
    };
    session
        .append_turn("op", &[user("prompt")], &[cut])
        .unwrap();

    assert_eq!(rows(&p)[3]["firstKeptEntryId"], "");
    assert_eq!(texts(&Session::read(&p).unwrap()), ["[all]"]);
}

/// The run took a failed answer out of its context and then summarised all
/// that was left (an overflow recovery). The file still holds the failed
/// answer, one row more than that context; it is not kept.
#[test]
fn a_compaction_that_kept_nothing_does_not_keep_rows_the_context_never_had() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 2);
    let mut session = Session::open(&p).unwrap();
    let refusal: Message = serde_json::from_value(json!({"role":"assistant","content":[],
        "stop_reason":"error","error_message":"prompt is too long"}))
    .unwrap();
    // The context was e0, e1 and the prompt: three messages, none kept.
    let cut = Cut {
        at: 2,
        first_kept: 3,
        context: 3,
        summary: summary("all"),
    };
    session
        .append_turn("op", &[user("prompt"), refusal, user("answer")], &[cut])
        .unwrap();

    let rows = rows(&p);
    assert_eq!(rows[4]["type"], "compaction");
    assert_eq!(rows[4]["firstKeptEntryId"], "");
    assert_eq!(texts(&Session::read(&p).unwrap()), ["[all]", "answer"]);
}

/// An overflow recovery: the provider refused the request, the run took that
/// failed answer out of its context, compacted and asked again. Python hangs
/// the compaction row on the last row of the context it compacted, here the
/// question, so the failed answer is left on a side branch
/// (`compaction_adapter.py:281-290`, `_compaction_parent_entry_id`). Under
/// the failed answer the chat would reopen as question, failed answer,
/// answer, and a request leaves a failed answer out together with the
/// question before it: the model would see the answer without its question.
#[test]
fn a_compaction_after_a_failed_answer_was_taken_out_follows_the_question() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let mut session = Session::open(&p).unwrap();
    let refusal: Message = serde_json::from_value(json!({"role":"assistant","content":[],
        "stop_reason":"error","error_message":"prompt is too long"}))
    .unwrap();
    // The context was e0..e5 and the prompt, seven messages, kept from e4.
    let cut = Cut {
        at: 2,
        first_kept: 4,
        context: 7,
        summary: summary("checkpoint"),
    };
    session
        .append_turn("op", &[user("prompt"), refusal, user("answer")], &[cut])
        .unwrap();

    let saved = rows(&p);
    let kinds: Vec<_> = saved[6..].iter().map(|r| r["type"].clone()).collect();
    assert_eq!(kinds, ["message", "message", "compaction", "message"]);
    let (prompt, failed, row, answer) = (&saved[6], &saved[7], &saved[8], &saved[9]);
    assert_eq!(failed["parentId"], prompt["id"]);
    assert_eq!(row["firstKeptEntryId"], "e4");
    assert_eq!(row["parentId"], prompt["id"], "not the failed answer");
    assert_eq!(answer["parentId"], row["id"]);
    let reopened = Session::read(&p).unwrap();
    assert_eq!(
        texts(&reopened),
        ["[checkpoint]", "old 4", "old 5", "prompt", "answer"]
    );
    // The failed answer is not part of the chat that reopens.
    let history = reopened.history().unwrap();
    assert!(history.iter().all(|m| m.fields.get("stop_reason").is_none_or(|s| s != "error")));

    // A second compaction of the same turn counts in the context without it.
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let mut session = Session::open(&p).unwrap();
    let refusal: Message = serde_json::from_value(json!({"role":"assistant","content":[],
        "stop_reason":"error","error_message":"prompt is too long"}))
    .unwrap();
    let first = Cut {
        at: 2,
        first_kept: 4,
        context: 7,
        summary: summary("one"),
    };
    // After the answer the context is summary, e4, e5, prompt, answer: five.
    let second = Cut {
        at: 3,
        first_kept: 3,
        context: 5,
        summary: summary("two"),
    };
    session
        .append_turn("op", &[user("prompt"), refusal, user("answer")], &[first, second])
        .unwrap();
    let saved = rows(&p);
    assert_eq!(saved[10]["type"], "compaction");
    assert_eq!(saved[10]["firstKeptEntryId"], saved[6]["id"], "the prompt");
    assert_eq!(saved[10]["parentId"], saved[9]["id"]);
    // The first compaction's row sits between the kept rows and reopens as
    // its summary, as in Python (`session_store.py:887-897`).
    assert_eq!(
        texts(&Session::read(&p).unwrap()),
        ["[two]", "prompt", "[one]", "answer"]
    );
}

/// The chat already ends in a refused answer when the run starts, and the
/// run recovers before anything else (`app.py:731-734`): the compaction
/// follows the question of the earlier turn.
#[test]
fn a_recovery_at_the_start_of_a_run_follows_the_question_too() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let refusal: Message = serde_json::from_value(json!({"role":"assistant","content":[],
        "stop_reason":"error","error_message":"prompt is too long"}))
    .unwrap();
    let mut session = Session::open(&p).unwrap();
    session
        .append_turn("one", &[user("prompt"), refusal], &[])
        .unwrap();
    let mut session = Session::open(&p).unwrap();
    let cut = Cut {
        at: 0,
        first_kept: 4,
        context: 7,
        summary: summary("checkpoint"),
    };
    session.append_turn("two", &[user("answer")], &[cut]).unwrap();

    let saved = rows(&p);
    assert_eq!(saved[8]["type"], "compaction");
    assert_eq!(saved[8]["parentId"], saved[6]["id"], "the question");
    assert_eq!(
        texts(&Session::read(&p).unwrap()),
        ["[checkpoint]", "old 4", "old 5", "prompt", "answer"]
    );
}

/// A refused or failed answer that the run took out of its context and
/// asked again (an output-limit recovery, `app.py:908-930`; a retry after a
/// passing failure; an overflow recovery of a chat that already holds a
/// summary). The file keeps the failed answer, on a side branch: the answer
/// that came follows the question. Python saves the answer under the failed
/// one, and after a restart it sends the answer without its question
/// (`message_translation.py:220-246` leaves a failed answer out together
/// with the question before it). Rust does not follow that (K1-OV-4).
#[test]
fn an_answer_that_replaced_a_failed_one_follows_the_question() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 2);
    let cap = "max_tokens: 128000 > context_window: 200000 - input_tokens: 198000 = available_tokens: 2000";
    let mut session = Session::open(&p).unwrap();
    session
        .append_turn("op", &[user("prompt"), failed(cap), said("answer")], &[])
        .unwrap();
    let saved = rows(&p);
    let (prompt, refusal, answer) = (&saved[2], &saved[3], &saved[4]);
    assert_eq!(refusal["message"]["stopReason"], "error");
    assert_eq!(refusal["parentId"], prompt["id"]);
    assert_eq!(answer["parentId"], prompt["id"], "not the failed answer");
    assert_eq!(
        reopened(&p),
        [
            pair("user", "old 0"),
            pair("user", "old 1"),
            pair("user", "prompt"),
            pair("assistant", "answer")
        ]
    );
}

/// Two failures before the answer: both are side branches of the question.
#[test]
fn every_failed_try_is_a_side_branch_of_the_question() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 1);
    let mut session = Session::open(&p).unwrap();
    let turn = [user("prompt"), failed("overloaded"), failed("overloaded"), said("answer")];
    session.append_turn("op", &turn, &[]).unwrap();
    let saved = rows(&p);
    for row in &saved[2..] {
        assert_eq!(row["parentId"], saved[1]["id"], "{row}");
    }
    assert_eq!(
        reopened(&p),
        [pair("user", "old 0"), pair("user", "prompt"), pair("assistant", "answer")]
    );
}

/// The failed answer came after a tool result: the answer follows the result.
#[test]
fn an_answer_that_replaced_a_failed_one_follows_the_tool_result() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 1);
    let call: Message = serde_json::from_value(json!({"role":"assistant","stop_reason":"toolUse",
        "content":[{"type":"toolCall","id":"c1","name":"read","arguments":{}}],"timestamp":1}))
    .unwrap();
    let result: Message = serde_json::from_value(json!({"role":"toolResult","tool_call_id":"c1",
        "tool_name":"read","content":[{"type":"text","text":"file"}],"is_error":false,"timestamp":1}))
    .unwrap();
    let mut session = Session::open(&p).unwrap();
    let turn = [user("prompt"), call, result, failed("overloaded"), said("answer")];
    session.append_turn("op", &turn, &[]).unwrap();
    let saved = rows(&p);
    assert_eq!(saved[4]["parentId"], saved[3]["id"]);
    assert_eq!(saved[5]["parentId"], saved[3]["id"], "the tool result");
    let roles: Vec<_> = reopened(&p).into_iter().map(|(role, _)| role).collect();
    assert_eq!(roles, ["user", "user", "assistant", "toolResult", "assistant"]);
}

/// The chat ends in a failed answer and the next run answers the same
/// question first (`app.py:731-734`): that answer follows the question.
#[test]
fn an_answer_at_the_start_of_the_next_run_follows_the_question() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 1);
    let mut session = Session::open(&p).unwrap();
    session
        .append_turn("one", &[user("prompt"), failed("overloaded")], &[])
        .unwrap();
    let mut session = Session::open(&p).unwrap();
    session.append_turn("two", &[said("answer")], &[]).unwrap();
    let saved = rows(&p);
    assert_eq!(saved[3]["parentId"], saved[1]["id"]);
    assert_eq!(
        reopened(&p),
        [pair("user", "old 0"), pair("user", "prompt"), pair("assistant", "answer")]
    );
}

/// A new question after a failed or a stopped answer stays under it. Nothing
/// answered the old question, and a request leaves it out with the failed
/// answer, as Python means it to (`message_translation.py:236-244`).
#[test]
fn a_new_question_after_a_failed_or_stopped_answer_stays_under_it() {
    for reason in ["error", "aborted"] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("chat.jsonl");
        fixture(&p, 1);
        let ended: Message = serde_json::from_value(json!({"role":"assistant","content":[],
            "stop_reason":reason,"error_message":"stopped","timestamp":1}))
        .unwrap();
        let mut session = Session::open(&p).unwrap();
        session
            .append_turn("one", &[user("prompt"), ended], &[])
            .unwrap();
        let mut session = Session::open(&p).unwrap();
        session
            .append_turn("two", &[user("next"), said("answer")], &[])
            .unwrap();
        let saved = rows(&p);
        assert_eq!(saved[3]["parentId"], saved[2]["id"], "{reason}");
        assert_eq!(saved[4]["parentId"], saved[3]["id"], "{reason}");
        let roles: Vec<_> = reopened(&p).into_iter().map(|(role, _)| role).collect();
        assert_eq!(roles, ["user", "user", "assistant", "user", "assistant"], "{reason}");
    }
}

/// A manual compaction of a chat that ends in a failed answer is one row
/// under that answer, as in Python (the whole chat is its context,
/// `compaction_adapter.py:281-290`), and the next turn follows it.
#[test]
fn a_manual_compaction_after_a_failed_answer_follows_it() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 4);
    let mut session = Session::open(&p).unwrap();
    session
        .append_turn("one", &[user("prompt"), failed("overloaded")], &[])
        .unwrap();
    let mut session = Session::open(&p).unwrap();
    let row = json!({"type":"compaction","summary":"manual","firstKeptEntryId":"e3","tokensBefore":900});
    let id = session.append_entry(row).unwrap();
    let saved = rows(&p);
    assert_eq!(saved[6]["id"], id.as_str());
    assert_eq!(saved[6]["parentId"], saved[5]["id"], "the failed answer");
    let mut session = Session::open(&p).unwrap();
    session
        .append_turn("two", &[user("next"), said("answer")], &[])
        .unwrap();
    let saved = rows(&p);
    assert_eq!(saved[7]["parentId"], id.as_str());
    let chat = reopened(&p);
    assert_eq!(chat[0], pair("compactionSummary", "[manual]"));
    assert_eq!(chat[1], pair("user", "old 3"));
    assert_eq!(chat[chat.len() - 2..], [pair("user", "next"), pair("assistant", "answer")]);
}

/// A refusal that was answered without a compaction, and a compaction after
/// that answer: the answer follows the question, the compaction follows the
/// answer, and its kept tail is counted without the refusal.
#[test]
fn a_compaction_after_an_answered_refusal_stays_under_the_answer() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let cap = "max_tokens: 128000 > context_window: 200000 - input_tokens: 198000 = available_tokens: 2000";
    let mut session = Session::open(&p).unwrap();
    // The context was e0..e5, the prompt and the answer: eight messages.
    let cut = Cut {
        at: 3,
        first_kept: 7,
        context: 8,
        summary: summary("checkpoint"),
    };
    session
        .append_turn("op", &[user("prompt"), failed(cap), said("answer")], &[cut])
        .unwrap();

    let saved = rows(&p);
    assert_eq!(saved[8]["parentId"], saved[6]["id"], "the answer follows the question");
    assert_eq!(saved[9]["type"], "compaction");
    assert_eq!(saved[9]["parentId"], saved[8]["id"], "the answer");
    assert_eq!(saved[9]["firstKeptEntryId"], saved[8]["id"], "the eighth message");
    assert_eq!(
        reopened(&p),
        [pair("compactionSummary", "[checkpoint]"), pair("assistant", "answer")]
    );
}

/// Saving the same turn again after a lost acknowledgement changes nothing,
/// and a turn with a different compaction under the same name is refused.
#[test]
fn a_compacted_turn_is_saved_once() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let messages = [user("prompt"), user("answer")];
    let cut = |text: &str| Cut {
        at: 1,
        first_kept: 4,
        context: 7,
        summary: summary(text),
    };
    Session::open(&p)
        .unwrap()
        .append_turn("op", &messages, &[cut("checkpoint")])
        .unwrap();
    let before = fs::read(&p).unwrap();

    let mut session = Session::open(&p).unwrap();
    session
        .append_turn("op", &messages, &[cut("checkpoint")])
        .unwrap();
    assert_eq!(fs::read(&p).unwrap(), before);
    assert!(
        session
            .append_turn("op", &messages, &[cut("another")])
            .is_err()
    );
    // Without its compaction it is still the same turn (the caller's fall
    // back when a compaction could not be placed): nothing is written.
    session.append_turn("op", &messages, &[]).unwrap();
    assert_eq!(fs::read(&p).unwrap(), before);
}

/// A cut beyond the turn's messages, or out of order, is refused whole.
#[test]
fn a_cut_outside_the_turn_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 2);
    let before = fs::read(&p).unwrap();
    let mut session = Session::open(&p).unwrap();
    let cut = |at| Cut {
        at,
        first_kept: 1,
        context: 3,
        summary: summary("x"),
    };
    assert!(session.append_turn("op", &[user("p")], &[cut(2)]).is_err());
    let unordered = [cut(1), cut(0)];
    assert!(session.append_turn("op", &[user("p")], &unordered).is_err());
    assert_eq!(fs::read(&p).unwrap(), before);
}

/// One compaction can be saved on its own, when it runs, under its own name.
#[test]
fn a_compaction_alone_is_one_row_at_the_end() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 5);
    let mut session = Session::open(&p).unwrap();
    let cut = Cut {
        at: 0,
        first_kept: 3,
        context: 5,
        summary: summary("alone"),
    };
    session.append_turn("cut-1", &[], &[cut]).unwrap();

    let saved = rows(&p);
    assert_eq!(saved.len(), 6);
    assert_eq!(saved[5]["type"], "compaction");
    assert_eq!(saved[5]["parentId"], "e4");
    assert_eq!(saved[5]["firstKeptEntryId"], "e3");
    assert_eq!(
        texts(&Session::read(&p).unwrap()),
        ["[alone]", "old 3", "old 4"]
    );
}

/// A turn saved in steps: the rows already in the file are the start of the
/// turn, and each later call adds only what is missing.
#[test]
fn a_saved_start_of_the_same_turn_is_extended() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let turn = [user("prompt"), user("answer"), user("more")];
    let cut = || Cut {
        at: 1,
        first_kept: 4,
        context: 7,
        summary: summary("checkpoint"),
    };
    let mut session = Session::open(&p).unwrap();
    session.append_turn("op", &turn[..1], &[]).unwrap();
    session.append_turn("op", &turn[..1], &[cut()]).unwrap();
    session.append_turn("op", &turn[..2], &[cut()]).unwrap();
    let step = fs::read(&p).unwrap();
    session.append_turn("op", &turn[..2], &[cut()]).unwrap();
    assert_eq!(fs::read(&p).unwrap(), step, "a repeat changes nothing");
    // A new owner finishes the turn from its full record.
    let mut session = Session::open(&p).unwrap();
    session.append_turn("op", &turn, &[cut()]).unwrap();

    let saved = rows(&p);
    let kinds: Vec<_> = saved[6..].iter().map(|r| r["type"].clone()).collect();
    assert_eq!(kinds, ["message", "compaction", "message", "message"]);
    assert_eq!(saved[7]["firstKeptEntryId"], "e4");
    for i in 6..10 {
        assert_eq!(saved[i]["parentId"], saved[i - 1]["id"], "row {i}");
        assert_eq!(saved[i]["nativeOperation"], "op");
    }
    assert_eq!(
        texts(&Session::read(&p).unwrap()),
        ["[checkpoint]", "old 4", "old 5", "prompt", "answer", "more"]
    );

    // Fewer rows than saved, or a different row at a saved place, is another turn.
    let before = fs::read(&p).unwrap();
    assert!(session.append_turn("op", &turn[..2], &[cut()]).is_err());
    let other = [user("prompt"), user("different")];
    assert!(session.append_turn("op", &other, &[cut()]).is_err());
    // The same turn without its compaction is accepted and writes nothing.
    session.append_turn("op", &turn, &[]).unwrap();
    assert_eq!(fs::read(&p).unwrap(), before);
}

/// Two programs save their turns to one chat at the same time, row by row.
/// Each row follows the last row in the file, whoever wrote it, as the
/// released app does (`session_store.py:647-653` reads the file before it
/// chooses the parent, `:226-238` and `:214-216` take the last row). The
/// chat is one chain, and it opens with both turns.
#[test]
fn rows_of_two_writers_form_one_chain() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 2);
    let slow = [user("slow question"), user("slow answer")];
    let quick = [user("quick question"), user("quick answer")];
    let mut first = Session::open(&p).unwrap();
    let mut second = Session::open(&p).unwrap();
    first.append_turn("slow", &slow[..1], &[]).unwrap();
    second.append_turn("quick", &quick[..1], &[]).unwrap();
    second.append_turn("quick", &quick, &[]).unwrap();
    first.append_turn("slow", &slow, &[]).unwrap();

    let saved = rows(&p);
    for i in 1..saved.len() {
        assert_eq!(saved[i]["parentId"], saved[i - 1]["id"], "row {i}");
    }
    assert_eq!(
        texts(&Session::read(&p).unwrap()),
        ["old 0", "old 1", "slow question", "quick question", "quick answer", "slow answer"]
    );
    // A repeat of either turn still changes nothing.
    let before = fs::read(&p).unwrap();
    first.append_turn("slow", &slow, &[]).unwrap();
    second.append_turn("quick", &quick, &[]).unwrap();
    assert_eq!(fs::read(&p).unwrap(), before);
}

/// Ruling 2f0891f9 (K1-S2-3, R1B-K6), the reviewer's schedule. This run
/// keeps index 4 of e0..e5. Another program compacts the chat to its
/// summary, e4, e5 and adds b1, b2, b3. The lengths agree again, and index 4
/// now names b2: placed by position, the chat would reopen as this run's
/// summary, b2, b3 and lose e4, e5 and b1. A position counts in the rows the
/// run knew. Rows it never knew are on the chain, so the compaction is left
/// out; the turn's rows are saved and the chat reopens with everything.
#[test]
fn a_compaction_is_left_out_when_another_program_changed_the_chat() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let mut session = Session::open(&p).unwrap();
    let mut other = Session::open(&p).unwrap();
    other
        .append_entry(json!({"type":"compaction","summary":"theirs","firstKeptEntryId":"e4","tokensBefore":1}))
        .unwrap();
    other
        .append_turn("b", &[user("b1"), user("b2"), user("b3")], &[])
        .unwrap();
    // This run saw e0..e5 and its prompt, and kept from e4.
    let cut = || Cut {
        at: 1,
        first_kept: 4,
        context: 7,
        summary: summary("ours"),
    };
    let turn = [user("prompt"), user("answer"), user("more")];
    session.append_turn("op", &turn[..2], &[cut()]).unwrap();

    let everything = ["[theirs]", "old 4", "old 5", "b1", "b2", "b3", "prompt", "answer"];
    let saved = rows(&p);
    assert!(saved.iter().all(|r| r["summary"] != "ours"), "{saved:?}");
    assert_eq!(saved.len(), 12, "six old rows, their four, the two of this turn");
    assert_eq!(chain(&saved).len(), saved.len());
    assert_eq!(texts(&Session::read(&p).unwrap()), everything);

    // The same save again changes nothing, and the turn goes on without it.
    let before = fs::read(&p).unwrap();
    session.append_turn("op", &turn[..2], &[cut()]).unwrap();
    assert_eq!(fs::read(&p).unwrap(), before);
    session.append_turn("op", &turn, &[cut()]).unwrap();
    let saved = rows(&p);
    assert!(saved.iter().all(|r| r["summary"] != "ours"), "{saved:?}");
    let mut all = everything.to_vec();
    all.push("more");
    assert_eq!(texts(&Session::read(&p).unwrap()), all);
}

/// Another program compacted the chat while this run was going, and nothing
/// else: the file holds less than the run compacted. The same rule: the
/// other program's row is one this run never knew, so its compaction is
/// left out and the chat reopens as the other program left it, with this
/// turn after it.
#[test]
fn a_chat_that_shrank_under_the_run_keeps_all_it_opens_with() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let mut session = Session::open(&p).unwrap();
    // The other program's compaction: the chat now opens as its summary, e4, e5.
    let mut other = Session::open(&p).unwrap();
    other
        .append_entry(json!({"type":"compaction","summary":"theirs","firstKeptEntryId":"e4","tokensBefore":1}))
        .unwrap();
    // This run saw e0..e5 and its prompt, and kept from e4.
    let cut = Cut {
        at: 1,
        first_kept: 4,
        context: 7,
        summary: summary("ours"),
    };
    session
        .append_turn("op", &[user("prompt"), user("answer")], &[cut])
        .unwrap();

    let saved = rows(&p);
    assert!(saved.iter().all(|r| r["summary"] != "ours"), "{saved:?}");
    assert_eq!(
        texts(&Session::read(&p).unwrap()),
        ["[theirs]", "old 4", "old 5", "prompt", "answer"]
    );
}

/// The same with an index past the end of what the file holds.
#[test]
fn an_index_past_the_file_keeps_all_it_opens_with() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 3);
    let mut session = Session::open(&p).unwrap();
    let cut = Cut {
        at: 1,
        first_kept: 9,
        context: 12,
        summary: summary("ours"),
    };
    session
        .append_turn("op", &[user("prompt")], &[cut])
        .unwrap();

    assert_eq!(rows(&p)[4]["firstKeptEntryId"], "e0");
    assert_eq!(
        texts(&Session::read(&p).unwrap()),
        ["[ours]", "old 0", "old 1", "old 2", "prompt"]
    );
}

/// A turn's first compaction was placed, then another program added a row,
/// then the turn compacted again. The second is left out, the first stays,
/// and every row of the turn is saved: the turn is not refused because the
/// file holds one compaction of it and not the other.
#[test]
fn a_second_compaction_is_left_out_after_another_program_wrote() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let mut session = Session::open(&p).unwrap();
    let mut other = Session::open(&p).unwrap();
    let first = || Cut {
        at: 1,
        first_kept: 4,
        context: 7,
        summary: summary("first"),
    };
    // The run's context is then first, e4, e5, prompt, answer: keep the answer.
    let second = || Cut {
        at: 2,
        first_kept: 4,
        context: 5,
        summary: summary("second"),
    };
    let turn = [user("prompt"), user("answer"), user("more")];
    session.append_turn("op", &turn[..1], &[first()]).unwrap();
    other.append_turn("b", &[user("theirs")], &[]).unwrap();
    session
        .append_turn("op", &turn[..2], &[first(), second()])
        .unwrap();
    session.append_turn("op", &turn, &[first(), second()]).unwrap();

    let saved = rows(&p);
    assert_eq!(saved.iter().filter(|r| r["summary"] == "first").count(), 1);
    assert!(saved.iter().all(|r| r["summary"] != "second"), "{saved:?}");
    assert_eq!(chain(&saved).len(), saved.len());
    assert_eq!(
        texts(&Session::read(&p).unwrap()),
        ["[first]", "old 4", "old 5", "prompt", "theirs", "answer", "more"]
    );
}

/// Both programs read both shapes. `tests/reference/side_branches.py` gave
/// Python's own store files in the shapes Rust writes after a failed answer
/// was asked again (K1-OV-2, K1-OV-4) and recorded the chat Python builds
/// from each, where Python puts the next message, and a file Python wrote
/// itself for an overflow recovery. Here: Rust writes exactly those shapes,
/// reopens them as Python does, and opens and continues Python's file.
#[test]
fn reference_side_branches() {
    let recorded: Value =
        serde_json::from_str(include_str!("reference/side_branches.json")).unwrap();
    // A chat of questions and answers in turn, e0..e{n-1}.
    let chat = |p: &Path, n: usize| {
        let mut text = String::from(
            r#"{"type":"session","id":"side","version":3,"cwd":"/work","timestamp":"2026-12-18T00:00:00.000Z"}"#,
        );
        for i in 0..n {
            let parent = i.checked_sub(1).map(|p| format!("e{p}"));
            let message = if i % 2 == 0 {
                json!({"role":"user","content":format!("old {i}"),"timestamp":1})
            } else {
                json!({"role":"assistant","content":[{"type":"text","text":format!("old {i}")}],
                    "stopReason":"stop","timestamp":1})
            };
            let row = json!({"type":"message","id":format!("e{i}"),"parentId":parent,"message":message});
            text.push('\n');
            text.push_str(&row.to_string());
        }
        fs::write(p, text).unwrap();
    };
    // The rows without their IDs: what each is, and the position of its
    // parent and of its first kept row.
    let shape = |rows: &[Value]| -> Value {
        let place = |id: &Value| rows.iter().position(|r| r["id"] == *id);
        rows.iter()
            .map(|r| {
                json!({"type":r["type"],"role":r["message"]["role"],
                    "stopReason":r["message"]["stopReason"],"parent":place(&r["parentId"]),
                    "firstKept":r.get("firstKeptEntryId").and_then(place)})
            })
            .collect()
    };
    let context = |case: &Value, key: &str| -> Vec<(String, String)> {
        let rows = case[key].as_array().unwrap().iter();
        rows.map(|m| pair(m[0].as_str().unwrap(), m[1].as_str().unwrap()))
            .collect()
    };
    let cap = "max_tokens: 128000 > context_window: 200000 - input_tokens: 198000 = available_tokens: 2000";
    let turns: [(&str, usize, Vec<Message>, Vec<Cut>); 3] = [
        ("answered", 2, vec![user("prompt"), failed(cap), said("answer")], vec![]),
        (
            "retried",
            2,
            vec![user("prompt"), failed("overloaded"), failed("overloaded"), said("answer")],
            vec![],
        ),
        (
            "overflow",
            4,
            vec![user("prompt"), failed("prompt is too long"), said("answer")],
            // The context was e0..e3 and the prompt, kept from e2.
            vec![Cut {
                at: 2,
                first_kept: 2,
                context: 5,
                summary: summary("checkpoint"),
            }],
        ),
    ];
    for (name, old, messages, cuts) in turns {
        let case = &recorded["rust"][name];
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("chat.jsonl");
        chat(&p, old);
        let mut session = Session::open(&p).unwrap();
        session.append_turn("op", &messages, &cuts).unwrap();
        // Rust wrote the shape Python was given, and reads it as Python does.
        assert_eq!(shape(&rows(&p)), case["shape"], "{name}");
        assert_eq!(reopened(&p), context(case, "context"), "{name}");
        // Python continued it under the answer.
        assert_eq!(case["appended_under"], "a", "{name}");
        assert_eq!(case["appended_id_is_last"], true, "{name}");
        let mut after = context(case, "context");
        after.push(pair("user", "more"));
        assert_eq!(context(case, "context_after"), after, "{name}");
    }

    // The file Python's store wrote for an overflow recovery has the shape
    // Rust writes for one, opens the same here, and is continued here.
    let python = &recorded["python"];
    assert_eq!(python["shape"], recorded["rust"]["overflow"]["shape"]);
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fs::write(&p, python["file"].as_str().unwrap()).unwrap();
    assert_eq!(reopened(&p), context(python, "context"));
    let before = rows(&p);
    let mut session = Session::open(&p).unwrap();
    session
        .append_turn("next", &[user("more"), said("yes")], &[])
        .unwrap();
    let saved = rows(&p);
    assert_eq!(saved[before.len()]["parentId"], before.last().unwrap()["id"]);
    assert_eq!(saved[before.len() + 1]["parentId"], saved[before.len()]["id"]);
    let mut after = context(python, "context");
    after.extend([pair("user", "more"), pair("assistant", "yes")]);
    assert_eq!(reopened(&p), after);
}

/// The parent chain from the last row of the file back to the first.
fn chain(saved: &[Value]) -> Vec<Value> {
    let mut ids = vec![];
    let mut next = saved.last().map(|r| r["id"].clone());
    while let Some(id) = next.filter(|id| !id.is_null()) {
        let row = saved.iter().find(|r| r["id"] == id).unwrap();
        next = Some(row["parentId"].clone());
        ids.push(id);
    }
    ids.reverse();
    ids
}

/// K1-OV-6, the reviewer's schedule. Two programs on one chat: A saves its
/// question and a failed answer and waits to ask again, B saves its question
/// and a failed answer, then A's answer arrives. The failed answer A replaces
/// is its own, and that is no longer the last row of the file, so nothing is
/// stepped over: the answer follows the last row and every row stays on the
/// one chain (WP-R1 slice B). By position it would have stepped over B's
/// failed answer and landed under B's question.
#[test]
fn a_retry_does_not_step_over_another_writers_failed_answer() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 1);
    let ours = [user("question a"), failed("overloaded"), said("answer a")];
    let theirs = [user("question b"), failed("overloaded"), said("answer b")];
    let mut a = Session::open(&p).unwrap();
    let mut b = Session::open(&p).unwrap();
    a.append_turn("a", &ours[..2], &[]).unwrap();
    b.append_turn("b", &theirs[..2], &[]).unwrap();
    a.append_turn("a", &ours, &[]).unwrap();

    let saved = rows(&p);
    let ids: Vec<_> = saved.iter().map(|r| r["id"].clone()).collect();
    assert_eq!(saved[5]["parentId"], ids[4], "the last row, B's failed answer");
    assert_eq!(chain(&saved), ids, "one chain, nothing left beside it");
    // A's failed answer was replaced by A's answer, which is read in its
    // place, with its question (K1-OV-7); B's is still its last word.
    assert_eq!(
        reopened(&p),
        [
            pair("user", "old 0"),
            pair("user", "question a"),
            pair("assistant", "answer a"),
            pair("user", "question b"),
            pair("assistant", "")
        ]
    );

    // B's answer arrives: the same rule, and the chat holds both exchanges.
    b.append_turn("b", &theirs, &[]).unwrap();
    let saved = rows(&p);
    assert_eq!(saved[6]["parentId"], saved[5]["id"]);
    assert_eq!(chain(&saved).len(), saved.len());
    assert_eq!(
        reopened(&p),
        [
            pair("user", "old 0"),
            pair("user", "question a"),
            pair("assistant", "answer a"),
            pair("user", "question b"),
            pair("assistant", "answer b")
        ]
    );
}

/// K1-OV-6, WP-R1's schedule. A's run ended on a failed answer; B saved a
/// question and a failed answer; A starts again and first saves its finished
/// turn once more, which reads the file again and writes nothing. The failed
/// answer A's new run replaces is the one A itself wrote, not the last row of
/// the file it has just read, so B's failed answer is not stepped over.
#[test]
fn a_new_run_does_not_step_over_a_failed_answer_it_never_saw() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 1);
    let ended = [user("question a"), failed("overloaded")];
    let mut a = Session::open(&p).unwrap();
    let mut b = Session::open(&p).unwrap();
    a.append_turn("a1", &ended, &[]).unwrap();
    b.append_turn("b", &[user("question b"), failed("overloaded")], &[])
        .unwrap();
    // The flush at the start of A's next run: nothing to write.
    a.append_turn("a1", &ended, &[]).unwrap();
    a.append_turn("a2", &[said("answer a")], &[]).unwrap();

    let saved = rows(&p);
    assert_eq!(saved[5]["parentId"], saved[4]["id"], "the last row, not B's question");
    assert_eq!(chain(&saved).len(), saved.len());

    // With no other writer the same calls do step over A's own failed answer.
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 1);
    let mut a = Session::open(&p).unwrap();
    a.append_turn("a1", &ended, &[]).unwrap();
    a.append_turn("a1", &ended, &[]).unwrap();
    a.append_turn("a2", &[said("answer a")], &[]).unwrap();
    let saved = rows(&p);
    assert_eq!(saved[3]["parentId"], saved[1]["id"], "the question");
    assert_eq!(
        reopened(&p),
        [pair("user", "old 0"), pair("user", "question a"), pair("assistant", "answer a")]
    );
}

/// A turn saved again from the start by a new handle (a replay after the
/// program died) needs no handle to know its own failed answer: it is the
/// message before the answer, and it is still the last row. When another
/// writer's failed answer is the last row instead, it is not stepped over.
#[test]
fn a_replayed_turn_knows_its_own_failed_answer() {
    let turn = [user("question a"), failed("overloaded"), said("answer a")];
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 1);
    Session::open(&p).unwrap().append_turn("a", &turn[..2], &[]).unwrap();
    Session::open(&p).unwrap().append_turn("a", &turn, &[]).unwrap();
    let saved = rows(&p);
    assert_eq!(saved[3]["parentId"], saved[1]["id"], "the question");

    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 1);
    let plain = [user("question a"), said("answer a")];
    Session::open(&p).unwrap().append_turn("a", &plain[..1], &[]).unwrap();
    Session::open(&p)
        .unwrap()
        .append_turn("b", &[user("question b"), failed("overloaded")], &[])
        .unwrap();
    Session::open(&p).unwrap().append_turn("a", &plain, &[]).unwrap();
    let saved = rows(&p);
    assert_eq!(saved[4]["parentId"], saved[3]["id"], "the last row, B's failed answer");
    assert_eq!(chain(&saved).len(), saved.len());
}

/// A settings row written between a failed answer and the answer that
/// replaced it stays on the chain: the answer follows it. The failed answer
/// is then on the chain too, and is left out when the chat is read, so the
/// question is still sent with its answer.
#[test]
fn a_settings_row_between_a_failed_answer_and_its_answer_stays_on_the_chain() {
    let turn = [user("question a"), failed("overloaded"), said("answer a")];
    for other_writer in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("chat.jsonl");
        fixture(&p, 1);
        let mut a = Session::open(&p).unwrap();
        let mut b = Session::open(&p).unwrap();
        a.append_turn("a", &turn[..2], &[]).unwrap();
        let setting = json!({"type":"thinking_level_change","thinkingLevel":"high"});
        let id = if other_writer { &mut b } else { &mut a }
            .append_entry(setting)
            .unwrap();
        a.append_turn("a", &turn, &[]).unwrap();

        let saved = rows(&p);
        assert_eq!(saved[4]["parentId"], id.as_str(), "{other_writer}");
        assert_eq!(chain(&saved).len(), saved.len(), "{other_writer}");
        assert_eq!(
            reopened(&p),
            [pair("user", "old 0"), pair("user", "question a"), pair("assistant", "answer a")],
            "{other_writer}"
        );
    }
}

/// Reading: a failed answer is left out only when a later row of its own
/// turn is an answer with no question of that turn between. A chat saved as
/// one chain before the side-branch rule reopens with its question and
/// answer. Rows that name no turn (Python's files) are read as they are, and
/// so is a failed answer that a new question followed.
#[test]
fn a_failed_answer_its_turn_replaced_is_not_read() {
    let write = |p: &Path, rows: &[Value]| {
        let mut text = String::from(
            r#"{"type":"session","id":"history","version":3,"cwd":"/work","timestamp":"2024-01-01T00:00:00Z"}"#,
        );
        let mut parent = Value::Null;
        for (i, row) in rows.iter().enumerate() {
            let mut row = row.clone();
            row["id"] = json!(format!("r{i}"));
            row["parentId"] = parent;
            parent = row["id"].clone();
            text.push('\n');
            text.push_str(&row.to_string());
        }
        fs::write(p, text).unwrap();
    };
    let message = |role: &str, text: &str, stop: Value, turn: Value| {
        let content = if role == "user" { json!(text) } else { json!([{"type":"text","text":text}]) };
        let mut row = json!({"type":"message","message":{"role":role,"content":content,"timestamp":1}});
        if !stop.is_null() {
            row["message"]["stopReason"] = stop;
        }
        if !turn.is_null() {
            row["nativeOperation"] = turn;
        }
        row
    };
    let roles = |p: &Path| -> Vec<String> {
        reopened(p).into_iter().map(|(role, text)| format!("{role}:{text}")).collect()
    };
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");

    // One chain, written before the side-branch rule.
    write(&p, &[
        message("user", "q", Value::Null, json!("x")),
        message("assistant", "", json!("error"), json!("x")),
        message("assistant", "a", json!("stop"), json!("x")),
    ]);
    assert_eq!(roles(&p), ["user:q", "assistant:a"]);

    // The same rows without a turn name, as Python writes them.
    write(&p, &[
        message("user", "q", Value::Null, Value::Null),
        message("assistant", "", json!("error"), Value::Null),
        message("assistant", "a", json!("stop"), Value::Null),
    ]);
    assert_eq!(roles(&p), ["user:q", "assistant:", "assistant:a"]);

    // A new question of the same turn came after the failed answer: the
    // answer is to that question, and the failed answer stays.
    write(&p, &[
        message("user", "q", Value::Null, json!("x")),
        message("assistant", "", json!("error"), json!("x")),
        message("user", "q2", Value::Null, json!("x")),
        message("assistant", "a", json!("stop"), json!("x")),
    ]);
    assert_eq!(roles(&p), ["user:q", "assistant:", "user:q2", "assistant:a"]);

    // An answer of another turn does not replace it.
    write(&p, &[
        message("user", "q", Value::Null, json!("x")),
        message("assistant", "", json!("error"), json!("x")),
        message("user", "q2", Value::Null, json!("y")),
        message("assistant", "a", json!("stop"), json!("y")),
    ]);
    assert_eq!(roles(&p), ["user:q", "assistant:", "user:q2", "assistant:a"]);

    // A stopped answer is never left out.
    write(&p, &[
        message("user", "q", Value::Null, json!("x")),
        message("assistant", "", json!("aborted"), json!("x")),
        message("assistant", "a", json!("stop"), json!("x")),
    ]);
    assert_eq!(roles(&p), ["user:q", "assistant:", "assistant:a"]);
}

/// What a handle knows of the chat: the rows it opened it with, then each
/// row it wrote. A row another program adds is never among them, whatever
/// this handle reads again while it saves.
#[test]
fn a_handle_knows_the_rows_it_opened_with_and_wrote() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 3);
    let mut session = Session::open(&p).unwrap();
    assert_eq!(session.known(), ["e0", "e1", "e2"]);
    let mut other = Session::open(&p).unwrap();
    let theirs = other.append_entry(json!({"type":"message",
        "message":{"role":"user","content":"theirs","timestamp":1}}))
        .unwrap();
    session.append_turn("op", &[user("prompt")], &[]).unwrap();
    // A save that writes nothing reads the file again and learns nothing.
    session.append_turn("op", &[user("prompt")], &[]).unwrap();
    let setting = session
        .append_entry(json!({"type":"thinking_level_change","thinkingLevel":"high"}))
        .unwrap();
    let saved = rows(&p);
    let prompt = saved[4]["id"].as_str().unwrap();
    assert_eq!(session.known(), ["e0", "e1", "e2", prompt, setting.as_str()]);
    assert!(!session.known().contains(&theirs));
    assert_eq!(session.declined(), 0);
    // A handle that opens the chat now knows all of it.
    assert!(Session::open(&p).unwrap().known().contains(&theirs));
}

/// The reviewer's schedule after the program died: another handle saves the
/// turn again. It has just read the whole file, so it must be told what the
/// run knew (`known()` when the turn began). With that list the compaction
/// is left out as it would have been; with no list at all it is left out
/// too; and when only the run itself wrote, it is placed.
#[test]
fn a_replayed_compaction_counts_in_the_rows_its_run_knew() {
    let cut = || Cut {
        at: 1,
        first_kept: 4,
        context: 7,
        summary: summary("ours"),
    };
    let turn = [user("prompt"), user("answer")];
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let knew = Session::open(&p).unwrap().known();
    let mut other = Session::open(&p).unwrap();
    other
        .append_entry(json!({"type":"compaction","summary":"theirs","firstKeptEntryId":"e4","tokensBefore":1}))
        .unwrap();
    other
        .append_turn("b", &[user("b1"), user("b2"), user("b3")], &[])
        .unwrap();
    let mut replay = Session::open(&p).unwrap();
    replay.append_turn_from("op", &turn, &[cut()], &knew).unwrap();
    assert_eq!(replay.declined(), 1);
    let everything = ["[theirs]", "old 4", "old 5", "b1", "b2", "b3", "prompt", "answer"];
    assert!(rows(&p).iter().all(|r| r["summary"] != "ours"));
    assert_eq!(texts(&Session::read(&p).unwrap()), everything);
    // Again, by any handle, with the list, without it, or as its own run:
    // the compaction stays out and nothing is written.
    let before = fs::read(&p).unwrap();
    let mut again = Session::open(&p).unwrap();
    again.append_turn_from("op", &turn, &[cut()], &knew).unwrap();
    again.append_turn_from("op", &turn, &[cut()], &[]).unwrap();
    again.append_turn("op", &turn, &[cut()]).unwrap();
    assert_eq!(again.declined(), 1);
    assert_eq!(fs::read(&p).unwrap(), before);

    // Only the run wrote: the replay places the compaction where the run
    // counted it, once.
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let knew = Session::open(&p).unwrap().known();
    let mut replay = Session::open(&p).unwrap();
    replay.append_turn_from("op", &turn[..1], &[cut()], &knew).unwrap();
    assert_eq!(replay.declined(), 0);
    let saved = rows(&p);
    assert_eq!(saved[7]["type"], "compaction");
    assert_eq!(saved[7]["firstKeptEntryId"], "e4");
    // A compaction of this turn that is already in the file needs no list.
    let mut later = Session::open(&p).unwrap();
    later.append_turn_from("op", &turn, &[cut()], &[]).unwrap();
    assert_eq!(later.declined(), 0);
    let saved = rows(&p);
    assert_eq!(saved.iter().filter(|r| r["type"] == "compaction").count(), 1);
    assert_eq!(
        texts(&Session::read(&p).unwrap()),
        ["[ours]", "old 4", "old 5", "prompt", "answer"]
    );

    // No list and no compaction in the file yet: rows from before the turn
    // are not known, so it is left out and the message is saved.
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let mut replay = Session::open(&p).unwrap();
    replay.append_turn_from("op", &turn[..1], &[cut()], &[]).unwrap();
    assert_eq!(replay.declined(), 1);
    assert_eq!(rows(&p).len(), 7);
}

/// A turn that is saved again without its compactions (the caller's fall
/// back when a compaction could not be placed) is the same turn: the
/// compaction already in the file stays and the rest is written.
#[test]
fn a_turn_saved_again_without_its_compactions_is_accepted() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let cut = Cut {
        at: 1,
        first_kept: 4,
        context: 7,
        summary: summary("ours"),
    };
    let turn = [user("prompt"), user("answer")];
    let mut session = Session::open(&p).unwrap();
    session.append_turn("op", &turn[..1], &[cut]).unwrap();
    session.append_turn("op", &turn, &[]).unwrap();
    session.append_turn("op", &turn, &[]).unwrap();
    assert_eq!(
        texts(&Session::read(&p).unwrap()),
        ["[ours]", "old 4", "old 5", "prompt", "answer"]
    );
    // A different turn under the same name is still refused.
    assert!(session.append_turn("op", &[user("other")], &[]).is_err());
}

/// Review round 1, finding 1. A's run ended on a failed answer and its next
/// turn, an answer, was never saved; the turn is replayed by a handle opened
/// later. The failed answer it replaces is the last row the lost run had
/// (the end of its list), never the last row the later handle read: when
/// another writer's failed answer is the last row, it is not stepped over,
/// with the list and without it. With no list nothing is stepped over at all.
#[test]
fn a_replayed_first_answer_replaces_only_the_failed_answer_its_run_had() {
    for (other, remembered) in [(false, true), (true, true), (true, false), (false, false)] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("chat.jsonl");
        let mut a = Session::create(&p, "/work", "chat").unwrap();
        a.append_turn("a1", &[user("QA"), failed("busy")], &[]).unwrap();
        let known = if remembered { a.known() } else { vec![] };
        if other {
            Session::open(&p)
                .unwrap()
                .append_turn("b", &[user("QB"), failed("busy")], &[])
                .unwrap();
        }
        let before = rows(&p);
        let parent = if remembered && !other { &before[0] } else { before.last().unwrap() };
        let mut replay = Session::open(&p).unwrap();
        replay.append_turn_from("a2", &[said("AA")], &[], &known).unwrap();
        let saved = rows(&p);
        assert_eq!(saved.last().unwrap()["parentId"], parent["id"], "{other} {remembered}");
        assert_eq!(chain(&saved).len(), saved.len() - usize::from(remembered && !other));
        // The same save again writes nothing.
        let bytes = fs::read(&p).unwrap();
        replay.append_turn_from("a2", &[said("AA")], &[], &known).unwrap();
        Session::open(&p).unwrap().append_turn_from("a2", &[said("AA")], &[], &known).unwrap();
        assert_eq!(fs::read(&p).unwrap(), bytes);
        // With the list the answer names the failed answer it replaced, and
        // is read in its place: the question keeps its answer (K1-OV-7).
        if remembered {
            let mut expected = vec![pair("user", "QA"), pair("assistant", "AA")];
            if other {
                assert_eq!(saved.last().unwrap()["nativeReplaces"], before[1]["id"]);
                expected.extend([pair("user", "QB"), pair("assistant", "")]);
            }
            assert_eq!(reopened(&p), expected, "{other}");
        }
    }
}

/// Review round 1, finding 2. A turn saved again must be the same turn, each
/// row at its own place: a compaction with another summary, at another
/// place, or with another kept row or context is a different turn, and
/// nothing is written. That refusal is not the one after which a turn may be
/// saved without its compactions.
#[test]
fn a_replayed_cut_cannot_move_or_change_its_boundary() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let mut session = Session::open(&p).unwrap();
    let turn = [user("prompt"), said("answer")];
    let cut = |at, first_kept, text: &str| Cut {
        at,
        first_kept,
        context: 6 + at,
        summary: summary(text),
    };
    session.append_turn("op", &turn, &[cut(1, 4, "summary")]).unwrap();
    let before = fs::read(&p).unwrap();
    let changed = [
        vec![cut(2, 4, "summary")],
        vec![cut(0, 4, "summary")],
        vec![cut(1, 3, "summary")],
        vec![cut(1, 4, "other")],
    ];
    for (i, cuts) in changed.iter().enumerate() {
        for mut handle in [Session::open(&p).unwrap(), Session::open(&p).unwrap()] {
            let refused = handle.append_turn_from("op", &turn, cuts, &[]).unwrap_err();
            assert!(!sessions::unplaceable(&refused), "{i}: a conflict, not a placement");
            assert_eq!(fs::read(&p).unwrap(), before, "{i}");
        }
        assert!(session.append_turn("op", &turn, cuts).is_err(), "{i}");
        assert_eq!(fs::read(&p).unwrap(), before, "{i}");
    }
    // The same turn, and the turn without its compactions, are still accepted.
    session.append_turn("op", &turn, &[cut(1, 4, "summary")]).unwrap();
    session.append_turn("op", &turn, &[]).unwrap();
    assert_eq!(fs::read(&p).unwrap(), before);
    // A row saved before the indexes were kept is matched by its summary.
    let old = String::from_utf8(before.clone()).unwrap();
    let start = old.find(r#","nativeCut":{"#).unwrap();
    let end = start + old[start..].find('}').unwrap() + 1;
    fs::write(&p, format!("{}{}", &old[..start], &old[end..])).unwrap();
    let older = fs::read(&p).unwrap();
    let mut session = Session::open(&p).unwrap();
    session.append_turn("op", &turn, &[cut(1, 4, "summary")]).unwrap();
    assert!(session.append_turn("op", &turn, &[cut(1, 4, "other")]).is_err());
    assert_eq!(fs::read(&p).unwrap(), older);
}

/// A chat that cannot be read as a history cannot take a compaction: that
/// refusal, and only that one, lets the caller save the turn without it.
#[test]
fn only_an_unreadable_chat_is_unplaceable() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    let header = json!({"type":"session","id":"history","version":3,"cwd":"/work",
        "timestamp":"2024-01-01T00:00:00Z"});
    // A row another program wrote: its message has no role.
    let odd = json!({"type":"message","id":"e0","parentId":null,"message":{"content":"x"}});
    fs::write(&p, format!("{header}\n{odd}\n")).unwrap();
    let before = fs::read(&p).unwrap();
    let mut session = Session::open(&p).unwrap();
    assert!(session.history().is_err(), "the premise: unreadable");
    let cut = Cut {
        at: 1,
        first_kept: 0,
        context: 2,
        summary: summary("s"),
    };
    let refused = session.append_turn("op", &[user("hello")], &[cut]).unwrap_err();
    assert!(sessions::unplaceable(&refused), "{refused}");
    assert_eq!(fs::read(&p).unwrap(), before);
    session.append_turn("op", &[user("hello")], &[]).unwrap();
    assert_eq!(rows(&p).len(), 2);
}

/// Review round 1, finding 4. A person's `/compact` is made from the chat as
/// it was read; while the summary is written another program can change the
/// chat. The row is saved only if the chat still opens with the rows the
/// summary was made from.
#[test]
fn a_manual_compaction_is_refused_when_the_chat_no_longer_opens_with_its_rows() {
    let row = |kept: &str| json!({"type":"compaction","summary":"ours","firstKeptEntryId":kept});
    let ids = |s: &Session| -> Vec<String> {
        s.history_entries().unwrap().into_iter().map(|(id, _)| id).collect()
    };
    // The reviewer's schedule: B chooses the branch at e2 and writes b1.
    for boundary in ["e4", ""] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("chat.jsonl");
        fixture(&p, 6);
        let mut a = Session::open(&p).unwrap();
        let context = ids(&a);
        let mut b = Session::open(&p).unwrap();
        b.branch("e2").unwrap();
        b.append(&user("b1")).unwrap();
        let before = fs::read(&p).unwrap();
        assert!(a.append_compaction(row(boundary), &context).is_err());
        // Given again with the same rows, it is refused again.
        assert!(a.append_compaction(row(boundary), &context).is_err());
        assert_eq!(fs::read(&p).unwrap(), before);
        assert_eq!(texts(&Session::read(&p).unwrap()), ["old 0", "old 1", "old 2", "b1"]);
        // The handle holds the chat as it is now: made again from that, it is saved.
        let context = ids(&a);
        assert_eq!(context.len(), 4);
        a.append_compaction(row(""), &context).unwrap();
        assert_eq!(texts(&Session::read(&p).unwrap()), ["[ours]"]);
    }
    // Another program compacted meanwhile: refused.
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 6);
    let mut a = Session::open(&p).unwrap();
    let context = ids(&a);
    let mut b = Session::open(&p).unwrap();
    b.append_compaction(json!({"type":"compaction","summary":"theirs","firstKeptEntryId":"e5"}), &context)
        .unwrap();
    let before = fs::read(&p).unwrap();
    assert!(a.append_compaction(row("e4"), &context).is_err());
    assert_eq!(fs::read(&p).unwrap(), before);
    // Another program only added a row: a compaction that keeps a row keeps
    // the new row too; one that keeps none would lose it, and is refused.
    for (boundary, saved) in [("e4", true), ("", false), ("gone", false)] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("chat.jsonl");
        fixture(&p, 6);
        let mut a = Session::open(&p).unwrap();
        let context = ids(&a);
        Session::open(&p).unwrap().append(&user("b1")).unwrap();
        let before = fs::read(&p).unwrap();
        assert_eq!(a.append_compaction(row(boundary), &context).is_ok(), saved, "{boundary}");
        if saved {
            assert_eq!(texts(&Session::read(&p).unwrap()), ["[ours]", "old 4", "old 5", "b1"]);
        } else {
            assert_eq!(fs::read(&p).unwrap(), before);
        }
    }
    // No other writer: saved, with or without a kept row.
    for (boundary, texts_after) in [("e4", vec!["[ours]", "old 4", "old 5"]), ("", vec!["[ours]"])] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("chat.jsonl");
        fixture(&p, 6);
        let mut a = Session::open(&p).unwrap();
        let context = ids(&a);
        a.append_compaction(row(boundary), &context).unwrap();
        assert_eq!(texts(&Session::read(&p).unwrap()), texts_after);
    }
}

/// Review round 1, finding 3 (K1-OV-7). Two writers' turns interleaved on
/// the one chain are read turn by turn where a failed answer was replaced,
/// so the first kept row of a later compaction need not be the earliest in
/// the file. The compaction names the earliest kept row: every row the run
/// kept is read again.
#[test]
fn a_compaction_over_interleaved_turns_keeps_every_row_it_kept() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chat.jsonl");
    fixture(&p, 1);
    let ours = [user("question a"), failed("overloaded"), said("answer a")];
    let mut a = Session::open(&p).unwrap();
    let mut b = Session::open(&p).unwrap();
    a.append_turn("a", &ours[..2], &[]).unwrap();
    b.append_turn("b", &[user("question b"), failed("overloaded")], &[]).unwrap();
    a.append_turn("a", &ours, &[]).unwrap();
    // A later run reads: old 0, question a, answer a, question b, (failed).
    // It keeps from "answer a" on, which is the last row of the file.
    let mut c = Session::open(&p).unwrap();
    assert_eq!(texts(&c)[1..3], ["question a", "answer a"]);
    let cut = Cut {
        at: 1,
        first_kept: 2,
        context: 6,
        summary: summary("ours"),
    };
    c.append_turn("c", &[user("next")], &[cut]).unwrap();
    assert_eq!(c.declined(), 0);
    assert_eq!(
        reopened(&p),
        [
            pair("compactionSummary", "[ours]"),
            pair("user", "question b"),
            pair("assistant", ""),
            pair("assistant", "answer a"),
            pair("user", "next")
        ]
    );
    // B's answer, when it comes, still has its question.
    b.append_turn("b", &[user("question b"), failed("overloaded"), said("answer b")], &[])
        .unwrap();
    let after = reopened(&p);
    let at = |text: &str| after.iter().position(|(_, t)| t == text).unwrap();
    assert_eq!(at("answer b"), at("question b") + 1, "{after:?}");
}
