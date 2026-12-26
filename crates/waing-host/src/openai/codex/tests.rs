use super::*;
use crate::openai::anthropic_oauth::tests::{exchange, header, isolated, sse, tools, user};

fn completed(text: &str) -> String {
    sse(vec![
        json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}}),
    ])
}

#[test]
fn codex_subscription() {
    isolated(|enabled| {
        let client = |p| Codex::loopback("gpt-5.4", p);
        assert_eq!(client(1).is_ok(), enabled);
        if !enabled {
            return;
        }
        assert!(client(0).is_err());
        assert!(client(1).unwrap().with_session("bad\r\nheader").is_err());
        assert!(client(1).unwrap().with_session("").is_err());
        assert!(client(1).unwrap().with_tools(vec![json!({})]).is_err());
        let developer: Message =
            serde_json::from_value(json!({"role":"developer","content":"from history"})).unwrap();
        let parts: Message=serde_json::from_value(json!({"role":"system","content":[{"type":"text","text":"first"},"second",{"text":"third"}]})).unwrap();
        for (explicit, history, want) in [
            ("", vec![parts.clone(), user()], "first\nsecond\nthird"),
            ("override", vec![parts, user()], "override"),
            ("", vec![user()], "You are a helpful assistant."),
            ("   ", vec![developer.clone(), user()], "from history"),
            ("from context", vec![developer, user()], "from context"),
        ] {
            let answer = exchange(
                |p| {
                    Box::new(
                        client(p)
                            .unwrap()
                            .with_instructions(explicit)
                            .with_session(&"a".repeat(80))
                            .unwrap()
                            .with_tools(tools())
                            .unwrap(),
                    )
                },
                &history,
                move |head, b| {
                    assert!(head.starts_with("POST /backend-api/codex/responses "));
                    assert!(header(head, "chatgpt-account-id").is_some_and(|s| !s.is_empty()));
                    assert!(
                        header(head, "user-agent")
                            .unwrap()
                            .starts_with("waing (")
                    );
                    #[cfg(target_os = "macos")]
                    assert!(
                        header(head, "user-agent")
                            .unwrap()
                            .starts_with("waing (darwin ")
                    );
                    #[cfg(target_os = "linux")]
                    assert!(
                        header(head, "user-agent")
                            .unwrap()
                            .starts_with("waing (linux ")
                    );
                    assert_eq!(header(head, "originator"), Some("waing"));
                    assert_eq!(header(head, "openai-beta"), Some("responses=experimental"));
                    assert_eq!(header(head, "accept"), Some("text/event-stream"));
                    for name in ["session-id", "x-client-request-id"] {
                        assert!(header(head, name).unwrap() == "a".repeat(80));
                    }
                    assert!(b["prompt_cache_key"] == "a".repeat(64));
                    assert_eq!(b["instructions"], want);
                    assert_eq!(b["input"].as_array().unwrap().len(), 1);
                    assert_eq!(b["store"], false);
                    assert_eq!(b["stream"], true);
                    assert_eq!(b["tools"][0]["name"], "read");
                    assert!(b.get("max_output_tokens").is_none());
                    (200, completed("answer"))
                },
            );
            assert!(answer.message.text() == "answer");
            assert!(answer.message.fields["provider"] == "openai-codex");
        }
        for status in [200, 401] {
            let answer = exchange(
                |p| Box::new(client(p).unwrap()),
                &[user()],
                move |head, b| {
                    assert!(
                        header(head, "session-id").is_none()
                            && header(head, "x-client-request-id").is_none()
                    );
                    assert!(b.get("prompt_cache_key").is_none());
                    let echo = header(head, "chatgpt-account-id").unwrap();
                    (
                        status,
                        if status == 200 {
                            completed(echo)
                        } else {
                            json!({"error":{"message":echo}}).to_string()
                        },
                    )
                },
            );
            assert!(answer.message.text().is_empty());
            assert!(answer.message.fields["retryable"] == false);
        }
    });
}

#[test]
fn codex_requires_online_opt_in_and_verified_account() {
    use crate::openai::anthropic_oauth::tests::{destination, online};
    isolated(|enabled| {
        let synthetic = std::process::id().to_string();
        let build = |provider, account| Codex::from_grant("gpt-5.4", online(provider), account);
        let client = build("openai-codex", Some(&synthetic));
        assert_eq!(client.is_ok(), enabled);
        if let Ok(c) = client {
            assert!(destination(&c.client) == "https://chatgpt.com/backend-api/codex/responses");
        }
        assert!(build("anthropic", Some(&synthetic)).is_err());
        for invalid in [None, Some(""), Some("line\nbreak")] {
            assert!(build("openai-codex", invalid).is_err());
        }
        let runtime = crate::credentials::Store::new(std::path::Path::new("/"))
            .openai(Some("runtime"), None)
            .unwrap();
        assert!(Codex::new("gpt-5.4", &runtime).is_err());
    });
}
