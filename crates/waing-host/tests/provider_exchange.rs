use serde_json::json;
use std::sync::atomic::AtomicBool;
use waing_host::credentials::{Request, Source, Store};
use waing_host::openai::providers::{Exchange, Protocol, Reply};
fn response(s: &str) -> Reply {
    Reply {
        status: 200,
        bytes: s.as_bytes().to_vec(),
    }
}
#[test]
fn resolves_selected_profile_and_bounds_recovery() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    let auth = Request {
        provider: "step",
        env: &[("STEPFUN_API_KEY", "fixture")],
        ..Request::default()
    };
    let client = Exchange::bind(&s, auth, "model", || 0, |_| panic!()).unwrap();
    let mut sends = 0;
    let r=client.run(json!({"stream":true,"max_tokens":4000}),&AtomicBool::new(false),&mut |_|{},|p,body,credential|{
 sends+=1;assert_eq!(p,Protocol::Chat);assert_eq!(credential.source(),Source::Environment);
 if sends==1{return Reply{status:400,bytes:b"context_length_exceeded".to_vec()}}
 assert_eq!(body["max_tokens"],2000);
 response("data: {\"choices\":[{\"delta\":{\"content\":\"yes\"},\"finish_reason\":\"stop\"}]}\n\n")
 });
    assert_eq!(sends, 2);
    assert_eq!(r.message.text(), "yes");
}
#[test]
fn empty_chat_replays_complete_response_once() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    let auth = Request {
        provider: "stepfun",
        runtime: Some("fixture"),
        ..Request::default()
    };
    let client = Exchange::bind(&s, auth, "model", || 0, |_| panic!()).unwrap();
    let mut sends = 0;
    let r=client.run(json!({"stream":true,"stream_options":{}}),&AtomicBool::new(false),&mut |_|{},|_,body,_|{
 sends+=1;
 if sends==1{return response("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n")}
 assert_eq!(body["stream"],false);assert!(body.get("stream_options").is_none());
 response(r#"{"choices":[{"message":{"tool_calls":[{"id":"k","function":{"name":"handoff","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#)
 });
    assert_eq!(sends, 2);
    assert_eq!(r.message.fields["stop_reason"], "toolUse");
    assert_eq!(r.events.iter().filter(|&&e| e == "start").count(), 1);
}
#[test]
fn unknown_or_cancelled_or_partial_never_replays() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    let auth = Request {
        provider: "stepfun",
        runtime: Some("fixture"),
        ..Request::default()
    };
    assert!(
        Exchange::bind(
            &s,
            Request {
                provider: "missing",
                ..auth
            },
            "model",
            || 0,
            |_| panic!()
        )
        .is_err()
    );
    let client = Exchange::bind(&s, auth, "model", || 0, |_| panic!()).unwrap();
    let r = client.run(
        json!({}),
        &AtomicBool::new(true),
        &mut |_| panic!(),
        |_, _, _| panic!(),
    );
    assert_eq!(r.message.fields["stop_reason"], "aborted");
    let mut sends = 0;
    for bytes in [
        "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"fixture\"},\"finish_reason\":\"stop\"}]}\n\n",
    ] {
        let r = client.run(
            json!({"stream":true}),
            &AtomicBool::new(false),
            &mut |t| assert!(!t.contains("fixture")),
            |_, _, _| {
                sends += 1;
                response(bytes)
            },
        );
        assert_eq!(r.message.fields["stop_reason"], "error");
        assert!(!json!(r.message.fields).to_string().contains("fixture"));
    }
    assert_eq!(sends, 2);
}
#[test]
fn anthropic_empty_to_complete() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    let auth = Request {
        provider: "anthropic",
        runtime: Some("fixture"),
        ..Request::default()
    };
    let client = Exchange::bind(&s, auth, "model", || 0, |_| panic!()).unwrap();
    let mut sends = 0;
    let r=client.run(json!({"stream":true}),&AtomicBool::new(false),&mut |_|{},|_,_,_|{
 sends+=1;
 if sends==1{return response("data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n")}
 response(r#"{"content":[{"type":"tool_use","id":"t","name":"handoff","input":{"q":"雪"}}],"stop_reason":"tool_use","usage":{"output_tokens":4}}"#)
 });
    assert_eq!(sends, 2);
    assert_eq!(r.message.fields["content"][0]["arguments"]["q"], "雪");
}
/// Captured from a live gateway: billed output, but only an orphan block end.
#[test]
fn a_lost_anthropic_turn_is_fetched_again_once() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    let auth = Request {
        provider: "anthropic",
        runtime: Some("fixture"),
        ..Request::default()
    };
    let client = Exchange::bind(&s, auth, "model", || 0, |_| panic!()).unwrap();
    let mut sends = 0;
    let lost = [
        json!({"type":"message_start","message":{"usage":{"input_tokens":212}}}),
        json!({"type":"ping"}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1205}}),
        json!({"type":"message_stop"}),
    ]
    .map(|v| format!("data: {v}\n\n"))
    .concat();
    let r = client.run(
        json!({"stream":true}),
        &AtomicBool::new(false),
        &mut |_| {},
        |_, body, _| {
            sends += 1;
            if sends == 1 {
                return response(&lost);
            }
            assert_eq!(body["stream"], false);
            response(r#"{"content":[{"type":"text","text":"back"}],"stop_reason":"end_turn"}"#)
        },
    );
    assert_eq!(sends, 2);
    assert_eq!(r.message.text(), "back");
}
#[test]
fn error_text_leaves_an_exchange_masked() {
    // Nothing about this key matches a pattern. Only the client knows it.
    let key = "hunter2plain";
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    let auth = Request {
        provider: "step",
        env: &[("STEPFUN_API_KEY", key)],
        ..Request::default()
    };
    let client = Exchange::bind(&s, auth, "model", || 0, |_| panic!()).unwrap();
    for body in [
        "{\"error\":\"bad header Authorization: Bearer abc123echo\"}".to_string(),
        format!("no such credential {key}"),
    ] {
        let r = client.run(
            json!({"stream":true}),
            &AtomicBool::new(false),
            &mut |_| {},
            |_, _, _| Reply {
                status: 401,
                bytes: body.clone().into_bytes(),
            },
        );
        let all = serde_json::to_string(&r.message.fields).unwrap();
        assert_eq!(r.message.fields["stop_reason"], "error", "{all}");
        assert!(r.message.fields["error_message"].is_string(), "{all}");
        assert!(!all.contains("abc123echo"), "a bearer credential left: {all}");
        assert!(!all.contains(key), "the configured key left: {all}");
    }
}
#[test]
fn an_exchange_masks_where_the_message_leaves() {
    // A key that is a word of the fixed text shows the mask at the exit itself:
    // without it this text would read "401 status code (no body)".
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    let auth = Request {
        provider: "step",
        env: &[("STEPFUN_API_KEY", "status")],
        ..Request::default()
    };
    let client = Exchange::bind(&s, auth, "model", || 0, |_| panic!()).unwrap();
    let r = client.run(
        json!({"stream":true}),
        &AtomicBool::new(false),
        &mut |_| {},
        |_, _, _| Reply {
            status: 401,
            bytes: vec![],
        },
    );
    assert_eq!(r.message.fields["error_message"], "401 [REDACTED] code (no body)");
}
/// One refused turn through an exchange whose adapter answers `status` and `body`.
fn refused(provider: &str, key_name: &str, key: &str, status: u16, body: &[u8]) -> String {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    let auth = Request {
        provider,
        env: &[(key_name, key)],
        ..Request::default()
    };
    let client = Exchange::bind(&s, auth, "model", || 0, |_| panic!()).unwrap();
    let mut sends = 0;
    let r = client.run(
        json!({"stream":true}),
        &AtomicBool::new(false),
        &mut |_| {},
        |_, _, _| {
            sends += 1;
            Reply {
                status,
                bytes: body.to_vec(),
            }
        },
    );
    assert_eq!(sends, 1);
    assert_eq!(r.message.fields["stop_reason"], "error");
    r.message.fields["error_message"].as_str().unwrap().to_owned()
}
fn step(status: u16, body: &[u8]) -> String {
    refused("step", "STEPFUN_API_KEY", "hunter2plain", status, body)
}
#[test]
fn a_refused_exchange_says_what_the_provider_said() {
    assert_eq!(
        step(404, b"{\n \"error\": {\"type\": \"not_found\", \"message\": \"no such model\"}\n}"),
        r#"404: {"error":{"type":"not_found","message":"no such model"}}"#
    );
    assert_eq!(step(503, b" upstream connect error\n"), "503: upstream connect error");
    // The reference names the API for OpenAI's own service and for Azure.
    assert_eq!(
        refused("openai", "OPENAI_API_KEY", "hunter2plain", 401, b"denied"),
        "OpenAI API error (401): denied"
    );
}
#[test]
fn an_empty_refused_exchange_reads_as_the_reference_writes_it() {
    for (status, overflow) in [(400, true), (413, true), (401, false)] {
        for body in [&b""[..], b" \r\n"] {
            let text = step(status, body);
            assert_eq!(text, format!("{status} status code (no body)"));
            assert_eq!(waing_host::context::is_overflow(&text), overflow);
        }
    }
}
#[test]
fn a_refused_exchange_masks_the_key_in_what_the_provider_said() {
    assert_eq!(
        step(401, b"{\"error\":\"no such credential hunter2plain\"}"),
        r#"401: {"error":"no such credential [REDACTED]"}"#
    );
    assert_eq!(
        step(401, b"no such credential hunter2plain"),
        "401: no such credential [REDACTED]"
    );
    // A key of any length, in the provider's part only.
    assert_eq!(
        refused("step", "STEPFUN_API_KEY", "40", 401, b"code 40 or 401"),
        "401: code [REDACTED] or [REDACTED]1"
    );
}
/// A refusal that cannot change is never sent again, whatever words the
/// provider chose (review finding S6); every other refusal leaves the choice
/// to the engine's word list (`retry_words.rs`).
#[test]
fn a_refused_exchange_says_itself_whether_it_may_be_sent_again() {
    // Only a refusal that cannot change says so itself (400, 401, 403); for
    // the rest the engine reads the words, as the reference does.
    for (status, body, settled) in [
        (429, &b"slow down"[..], None),
        (529, b"overloaded", None),
        (400, b"prompt is too long: 250000 tokens, request 503 timeout", Some(false)),
        (403, b"overloaded, rate limit", Some(false)),
        (500, b"rate limit 429", None),
        (401, b"", Some(false)),
    ] {
        let d = tempfile::tempdir().unwrap();
        let s = Store::new(d.path());
        let auth = Request {
            provider: "step",
            env: &[("STEPFUN_API_KEY", "hunter2plain")],
            ..Request::default()
        };
        let client = Exchange::bind(&s, auth, "model", || 0, |_| panic!()).unwrap();
        let r = client.run(
            json!({"stream":true}),
            &AtomicBool::new(false),
            &mut |_| {},
            |_, _, _| Reply {
                status,
                bytes: body.to_vec(),
            },
        );
        let said = r.message.fields.get("retryable").and_then(serde_json::Value::as_bool);
        assert_eq!(said, settled, "{status}");
    }
}
#[test]
fn a_refused_exchange_bounds_what_the_provider_said() {
    assert_eq!(
        step(500, "a".repeat(5_000).as_bytes()),
        format!("500: {}... [truncated 1000 chars]", "a".repeat(4_000))
    );
}

#[test]
fn injected_chat_uses_the_same_success_statuses_as_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let auth = Request {
        provider: "groq",
        runtime: Some("fixture"),
        ..Request::default()
    };
    let client = Exchange::bind(&store, auth, "model", || 0, |_| panic!()).unwrap();
    for status in [201, 206, 299, 300] {
        let mut text = String::new();
        let result = client.run(
            json!({"stream":true}),
            &AtomicBool::new(false),
            &mut |delta| text.push_str(delta),
            |_, _, _| Reply {
                status,
                ..response("data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n")
            },
        );
        if status < 300 {
            assert_eq!(text, "ok", "{status}");
            assert_eq!(result.message.text(), "ok");
        } else {
            assert!(text.is_empty());
            assert_eq!(result.message.fields["stop_reason"], "error");
        }
    }
}
