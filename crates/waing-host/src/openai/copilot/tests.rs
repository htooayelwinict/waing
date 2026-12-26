use super::*;
use crate::openai::anthropic_oauth::tests::{
    exchange, header, isolated, messages, sse, tools, user,
};

#[test]
fn credential_origins_are_https_and_scoped() {
    assert!(base("", None).unwrap() == "https://api.individual.githubcopilot.com");
    assert!(base("", Some("team.ghe.com")).unwrap() == "https://copilot-api.team.ghe.com");
    assert!(
        base(
            ";proxy-ep=proxy.business.githubcopilot.com;",
            Some("team.ghe.com")
        )
        .unwrap()
            == "https://api.business.githubcopilot.com"
    );
    assert!(
        base("proxy-ep=proxy.team.ghe.com", Some("team.ghe.com")).unwrap()
            == "https://api.team.ghe.com"
    );
    for host in [
        "",
        "user@example.org",
        "proxy.team.ghe.com/other",
        "127.0.0.1",
        "proxy.evil.example",
        "proxy.individual.githubcopilot.com.invalid",
        "proxy..githubcopilot.com",
        "team.ghe.com:8443",
        "evil\r\nx",
    ] {
        assert!(base(&format!("proxy-ep={host}"), Some("team.ghe.com")).is_err());
    }
    assert!(base("", Some("user@team.ghe.com")).is_err());
    // Rewriting proxy. to api. must not leave the credential's domain.
    assert!(base("proxy-ep=proxy.team.ghe.com", Some("proxy.team.ghe.com")).is_err());
    assert!(
        base(
            "proxy-ep=proxy.team.ghe.com;proxy-ep=proxy.other.ghe.com",
            Some("team.ghe.com")
        )
        .is_err()
    );
}

#[test]
fn ambiguous_enterprise_and_proxy_names_are_refused() {
    for host in [
        "user@team.ghe.com",
        "team.ghe.com:443",
        "team.ghe.com/path",
        "team.ghe.com.",
        "team.ghe.com?other",
        "team.ghe.com#other",
        "teаm.ghe.com",
        "xn--team-3ve.ghe.com",
    ] {
        assert!(base("", Some(host)).is_err());
        assert!(base(&format!("proxy-ep={host}"), Some("ghe.com")).is_err());
    }
}

#[test]
fn copilot_does_not_redirect_credentials() {
    isolated(|enabled| {
        if !enabled {
            return;
        }
        let trap = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        trap.set_nonblocking(true).unwrap();
        let url = format!("http://{}/other", trap.local_addr().unwrap());
        let answer = exchange(
            |p| Box::new(Copilot::loopback("gpt-5.4-nano", p).unwrap()),
            &[user()],
            move |_, _| (307, url),
        );
        assert!(answer.message.fields["retryable"] == false);
        assert!(matches!(trap.accept(),Err(e) if e.kind()==std::io::ErrorKind::WouldBlock));
    });
}

#[test]
fn copilot_catalog_routes() {
    isolated(|enabled| {
        let chat = "claude-fable-5";
        assert_eq!(Copilot::loopback(chat, 1).is_ok(), enabled);
        if !enabled {
            return;
        }
        assert!(Copilot::loopback(chat, 0).is_err());
        assert!(Copilot::loopback("unlisted", 1).is_err());
        assert!(
            Copilot::loopback(chat, 1)
                .unwrap()
                .with_tools(vec![json!({})])
                .is_err()
        );
        for (id, path, api) in [
            (chat, "/chat/completions", "openai-completions"),
            ("gpt-5.4-nano", "/responses", "openai-responses"),
            ("claude-haiku-4.5", "/v1/messages", "anthropic-messages"),
        ] {
            let answer = exchange(
                |p| {
                    Box::new(
                        Copilot::loopback(id, p)
                            .unwrap()
                            .with_instructions("context")
                            .with_tools(tools())
                            .unwrap(),
                    )
                },
                &[user()],
                move |head, b| {
                    assert!(head.starts_with(&format!("POST {path} ")));
                    for (name, want) in [
                        ("user-agent", "GitHubCopilotChat/0.35.0"),
                        ("editor-version", "vscode/1.107.0"),
                        ("editor-plugin-version", "copilot-chat/0.35.0"),
                        ("copilot-integration-id", "vscode-chat"),
                        ("x-initiator", "user"),
                        ("openai-intent", "conversation-edits"),
                    ] {
                        assert_eq!(header(head, name), Some(want));
                    }
                    assert!(header(head, "copilot-vision-request").is_none());
                    assert!(header(head, "chatgpt-account-id").is_none());
                    assert_eq!(b["model"], id);
                    assert_eq!(b["stream"], true);
                    let stream = match path {
                        "/chat/completions" => {
                            assert_eq!(b["messages"][0]["content"], "context");
                            sse(vec![
                                json!({"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]}),
                            ])
                        }
                        "/responses" => {
                            assert_eq!(b["input"][0]["content"], "context");
                            assert!(b.get("instructions").is_none());
                            sse(vec![
                                json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"done"}]}]}}),
                            ])
                        }
                        _ => {
                            assert_eq!(
                                header(head, "anthropic-beta"),
                                Some("fine-grained-tool-streaming-2025-05-14")
                            );
                            assert_eq!(header(head, "accept"), Some("application/json"));
                            assert_eq!(b["system"][0]["text"], "context");
                            assert_eq!(b["tools"][0]["name"], "read");
                            messages("done")
                        }
                    };
                    (200, stream)
                },
            );
            assert!(answer.message.text() == "done");
            assert!(answer.message.fields["provider"] == "github-copilot");
            assert!(answer.message.fields["api"] == api);
        }
        let history:Vec<Message>=serde_json::from_value(json!([
            {"role":"user","content":"hello"},
            {"role":"assistant","content":[{"type":"toolCall","id":"t","name":"read","arguments":{}}]},
            {"role":"toolResult","tool_call_id":"t","content":[{"type":"image","mime_type":"image/png","data":"YWJj"}]}
        ])).unwrap();
        let err = exchange(
            |p| Box::new(Copilot::loopback(chat, p).unwrap()),
            &history,
            |head, _| {
                assert_eq!(header(head, "copilot-vision-request"), Some("true"));
                assert_eq!(header(head, "x-initiator"), Some("agent"));
                (529, header(head, "authorization").unwrap().to_owned())
            },
        );
        assert!(err.message.fields["retryable"] == true);
    });
}

#[test]
fn copilot_requires_online_opt_in_and_its_own_grant() {
    use crate::openai::anthropic_oauth::tests::{destination, online};
    isolated(|enabled| {
        let build =
            |provider| Copilot::from_grant("gpt-5.4-nano", online(provider), Some("team.ghe.com"));
        let client = build("github-copilot");
        assert_eq!(client.is_ok(), enabled);
        if let Ok(c) = client {
            assert!(destination(&c.0) == "https://copilot-api.team.ghe.com/responses");
        }
        assert!(build("openai-codex").is_err());
        let runtime = crate::credentials::Store::new(std::path::Path::new("/"))
            .openai(Some("runtime"), None)
            .unwrap();
        assert!(Copilot::new("gpt-5.4-nano", &runtime).is_err());
    });
}
