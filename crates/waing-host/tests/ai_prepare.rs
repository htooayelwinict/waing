use serde_json::{Value, json};
use waing_ai::{
    Message, Protocol,
    prepare::{Error, Target, prepare_for},
};

fn history(v: Value) -> Vec<Message> {
    serde_json::from_value(v).unwrap()
}

#[test]
fn projection_keeps_links_and_skips_aborted_turns_without_writing_history() {
    let msgs = history(json!([
 {"role":"user","content":"begin"},
 {"role":"assistant","api":"openai-completions","provider":"source","model":"m","content":[
 {"type":"thinking","thinking":"hidden-marker","thinking_signature":"reasoning"},
 {"type":"text","text":"visible"},
 {"type":"toolCall","name":"read","id":"id|origin","arguments":{}}]},
 {"role":"user","content":"discard"},
 {"role":"assistant","stop_reason":"aborted","content":[]},
 {"role":"user","content":"next"}]));
    let before = serde_json::to_vec(&msgs).unwrap();
    for (provider, model) in [("openai", "m"), ("source", "other")] {
        let t = Target::new(Protocol::Chat, provider, model);
        let body = prepare_for(&t, &msgs, &[], None).unwrap();
        assert!(!body.to_string().contains("hidden-marker"));
        let rows = body["messages"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1]["content"], "visible");
        assert_eq!(rows[2]["role"], "tool");
        assert_eq!(rows[2]["tool_call_id"], rows[1]["tool_calls"][0]["id"]);
        assert_eq!(rows[3]["content"], "next");
    }
    let original = prepare_for(
        &Target::new(Protocol::Chat, "source", "m"),
        &msgs,
        &[],
        None,
    )
    .unwrap();
    assert_eq!(original["messages"][1]["reasoning"], "hidden-marker");
    assert_eq!(serde_json::to_vec(&msgs).unwrap(), before);
}

#[test]
fn explicit_budget_and_invalid_inputs() {
    let t = Target::new(Protocol::Responses, "openai", "m");
    let msgs = history(json!([{"role":"user","content":"input"}]));
    let b = prepare_for(&t, &msgs, &[], Some(128)).unwrap();
    assert_eq!(b["max_output_tokens"], 128);
    assert!(matches!(
        prepare_for(&t, &msgs, &[], Some(0)),
        Err(Error::Invalid)
    ));
    assert!(matches!(
        prepare_for(&t, &[], &[], None),
        Err(Error::Invalid)
    ));
    assert!(matches!(
        prepare_for(&t, &msgs, &[json!({"name":"X"})], None),
        Err(Error::Invalid)
    ));
}

#[test]
fn budget_is_applied_only_in_the_protocols_wire_field() {
    use Protocol::*;
    let msgs = history(json!([{"role":"user","content":"input"}]));
    for (p, field) in [
        (Chat, "/max_completion_tokens"),
        (Azure, "/max_output_tokens"),
        (Bedrock, "/inferenceConfig/maxTokens"),
        (Google, "/generationConfig/maxOutputTokens"),
        (Vertex, "/generationConfig/maxOutputTokens"),
        (Mistral, "/max_tokens"),
        (Anthropic, "/max_tokens"),
    ] {
        let t = Target::new(p, "vendor", "m");
        let body = prepare_for(&t, &msgs, &[], Some(128)).unwrap();
        assert_eq!(body.pointer(field), Some(&json!(128)), "{p:?}");
    }
    assert!(matches!(
        prepare_for(
            &Target::new(Codex, "openai-codex", "m"),
            &msgs,
            &[],
            Some(128)
        ),
        Err(Error::Unsupported)
    ));
}

#[test]
fn chat_budget_respects_dialect() {
    let msgs = history(json!([{"role":"user","content":"input"}]));
    let mut t = Target::new(Protocol::Chat, "together", "m");
    assert_eq!(
        prepare_for(&t, &msgs, &[], Some(64)).unwrap()["max_tokens"],
        64
    );
    t.compat = json!({"maxTokensField":"max_completion_tokens"});
    assert_eq!(
        prepare_for(&t, &msgs, &[], Some(64)).unwrap()["max_completion_tokens"],
        64
    );
    t.compat = json!({"maxTokensField":"messages"});
    assert!(matches!(
        prepare_for(&t, &msgs, &[], Some(64)),
        Err(Error::Invalid)
    ));
}

#[test]
fn omitted_reply_still_separates_an_aborted_prompt_from_a_completed_turn() {
    for stop in ["aborted", "error"] {
        let msgs = history(json!([
            {"role":"user","content":"first"},
            {"role":"assistant","provider":"other","model":"m","api":"openai-completions",
             "content":[{"type":"thinking","thinking":"hidden-marker"}]},
            {"role":"user","content":"discard"},
            {"role":"assistant","stop_reason":stop,"content":[]},
            {"role":"user","content":"next"}
        ]));
        let target = Target::new(Protocol::Chat, "openai", "m");
        let body = prepare_for(&target, &msgs, &[], None).unwrap();
        assert_eq!(
            body["messages"],
            json!([
                {"role":"user","content":"first"},
                {"role":"user","content":"next"}
            ])
        );
    }
}

#[test]
fn responses_never_exceeds_a_small_budget_to_meet_the_wire_minimum() {
    let msgs = history(json!([{"role":"user","content":"input"}]));
    for protocol in [Protocol::Responses, Protocol::Azure] {
        let target = Target::new(protocol, "vendor", "m");
        assert!(matches!(
            prepare_for(&target, &msgs, &[], Some(15)),
            Err(Error::Invalid)
        ));
        let body = prepare_for(&target, &msgs, &[], Some(16)).unwrap();
        assert_eq!(body["max_output_tokens"], 16);
    }
}
