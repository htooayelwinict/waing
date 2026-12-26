use super::*;
use std::{
    io::{BufRead, BufReader},
    net::TcpListener,
    process::Command,
    time::Duration,
};
use crate::runtime::Model;

// Run in a clean child so parallel tests never race to mutate the environment.
pub(crate) fn isolated(run: impl FnOnce(bool)) {
    let current = std::thread::current();
    let test = current.name().unwrap();
    const CHILD: &str = "WPSUB_TEST_CHILD";
    if let Ok(mode) = std::env::var(CHILD) {
        run(mode == "enabled");
        return;
    }
    for (mode, opt) in [
        ("disabled", ""),
        ("wrong", "true"),
        ("offline", "1"),
        ("enabled", "1"),
    ] {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.arg(test).arg("--exact").env_clear().env(CHILD, mode);
        if !opt.is_empty() {
            cmd.env("WAING_SUBSCRIPTION_OAUTH", opt);
        }
        if mode == "offline" {
            cmd.env("WAING_OFFLINE", "1");
        }
        assert!(cmd.status().unwrap().success(), "{mode}");
    }
}

pub(crate) fn user() -> Message {
    serde_json::from_value(json!({"role":"user","content":"hello"})).unwrap()
}
pub(crate) fn tools() -> Vec<Value> {
    vec![json!({"name":"read","parameters":{"type":"object"}})]
}

fn assert_instruction_overflow(
    provider: &str,
    protocol: Protocol,
    model: &str,
    make: impl FnOnce(u16, &str) -> Box<dyn Model>,
) {
    isolated(|enabled| {
        if !enabled {
            return;
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let window = Target::new(protocol, provider, model).context_window();
        assert!(window > 0);
        let instructions = "s".repeat(window as usize * 4);
        let client = make(listener.local_addr().unwrap().port(), &instructions);
        let response = std::thread::scope(|scope| {
            let request = scope.spawn(|| {
                client.respond(&[user()], &AtomicBool::new(false), &mut |_| {
                    panic!("overflow produced a preview")
                })
            });
            while !request.is_finished() {
                match listener.accept() {
                    Ok((socket, _)) => {
                        drop(socket);
                        panic!("oversized request reached transport");
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1))
                    }
                    Err(e) => panic!("{e}"),
                }
            }
            request.join().unwrap()
        });
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let fields = &response.message.fields;
        assert_eq!(fields["stop_reason"], "error");
        assert_eq!(fields["retryable"], false);
        assert!(crate::context::is_overflow(
            fields["error_message"].as_str().unwrap()
        ));
    });
}

#[test]
fn codex_instruction_overflow() {
    let model = "fixture";
    assert_instruction_overflow("openai-codex", Protocol::Codex, model, |port, text| {
        Box::new(
            Codex::loopback(model, port)
                .unwrap()
                .with_instructions(text),
        )
    });
}

#[test]
fn copilot_responses_instruction_overflow() {
    let model = "gpt-5.4-nano";
    assert_instruction_overflow(
        "github-copilot",
        Protocol::Responses,
        model,
        |port, text| {
            Box::new(
                Copilot::loopback(model, port)
                    .unwrap()
                    .with_instructions(text),
            )
        },
    );
}

#[test]
fn copilot_chat_instruction_overflow() {
    let model = "gemini-3.8-flash";
    assert_instruction_overflow("github-copilot", Protocol::Chat, model, |port, text| {
        Box::new(
            Copilot::loopback(model, port)
                .unwrap()
                .with_instructions(text),
        )
    });
}

pub(crate) fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    let mut entries = head
        .lines()
        .filter_map(|line| line.split_once(": "))
        .filter(|(key, _)| key.eq_ignore_ascii_case(name));
    let value = entries.next()?.1;
    assert!(entries.next().is_none(), "duplicate {name}");
    Some(value)
}
pub(crate) fn sse(frames: Vec<Value>) -> String {
    frames.iter().map(|v| format!("data: {v}\n\n")).collect()
}
pub(crate) fn messages(text: &str) -> String {
    sse(vec![
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"message_stop"}),
    ])
}

pub(crate) fn exchange(
    make: impl FnOnce(u16) -> Box<dyn Model>,
    history: &[Message],
    reply: impl FnOnce(&str, &Value) -> (u16, String) + Send + 'static,
) -> Response {
    run_exchange(make, history, reply, false)
}
fn serve(
    reply: impl FnOnce(&str, &Value) -> (u16, String) + Send + 'static,
) -> (u16, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let start = std::time::Instant::now();
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        && start.elapsed() < Duration::from_secs(5) =>
                {
                    std::thread::sleep(Duration::from_millis(5))
                }
                _ => panic!("expected one loopback request"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(reader.read_line(&mut head).unwrap() > 0);
        }
        let mut data = vec![0; header(&head, "content-length").unwrap().parse().unwrap()];
        reader.read_exact(&mut data).unwrap();
        assert!(
            header(&head, "authorization").is_some_and(|s| s.starts_with("Bearer ") && s.len() > 7)
        );
        assert!(header(&head, "x-api-key").is_none());
        let (status, body) = reply(&head, &serde_json::from_slice(&data).unwrap());
        let echo = ["authorization", "chatgpt-account-id"]
            .into_iter()
            .filter_map(|name| header(&head, name))
            .map(|v| v.trim_start_matches("Bearer ").to_owned())
            .collect::<Vec<_>>();
        let location = if status == 307 {
            format!("Location: {body}\r\n")
        } else {
            String::new()
        };
        let _ = write!(
            socket,
            "HTTP/1.1 {status} Answer\r\n{location}Content-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        echo
    });
    (port, server)
}

fn run_exchange(
    make: impl FnOnce(u16) -> Box<dyn Model>,
    history: &[Message],
    reply: impl FnOnce(&str, &Value) -> (u16, String) + Send + 'static,
    summary: bool,
) -> Response {
    let (port, server) = serve(reply);
    let model = make(port);
    let mut shown = String::new();
    let response = if summary {
        model.summarize(&crate::compaction::Call {
            model: &crate::models::Model::new("anthropic", "claude-haiku-4-5"),
            prompt: "summarize",
            system: None,
            max_tokens: 73,
            cancel: &AtomicBool::new(false),
        })
    } else {
        model.respond(history, &AtomicBool::new(false), &mut |s| shown.push_str(s))
    };
    let settled = json!(response.message).to_string();
    for sensitive in server.join().unwrap() {
        assert!(
            !settled.contains(&sensitive) && !shown.contains(&sensitive),
            "provider echoed private data"
        );
    }
    assert!(summary || shown == response.message.text());
    response
}

fn measured_exchange(protocol: Protocol) {
    isolated(|enabled| {
        if !enabled {
            return;
        }
        let (input, output) = if protocol == Protocol::Chat {
            ("prompt_tokens", "completion_tokens")
        } else {
            ("input_tokens", "output_tokens")
        };
        for (text, usages, prompt, generated) in [
            ("ok", vec![], None, None),
            ("ok", vec![json!({(input):0})], Some(0), None),
            ("ok", vec![json!({(output):5})], None, Some(5)),
            (
                "ok",
                vec![json!({(input):17}), json!({(input):0})],
                Some(17),
                None,
            ),
            (LOCAL, vec![json!({(input):23, (output):7})], None, None),
        ] {
            let mut frames = vec![];
            if protocol == Protocol::Chat {
                frames.push(json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]}));
                for usage in usages {
                    frames.push(json!({"choices":[],"usage":usage}));
                }
            } else {
                let mut response = json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}]});
                if let Some((last, early)) = usages.split_last() {
                    for usage in early {
                        frames.push(
                            json!({"type":"response.in_progress","response":{"usage":usage}}),
                        );
                    }
                    response["usage"] = last.clone();
                }
                frames.push(json!({"type":"response.completed","response":response}));
            }
            let (port, server) = serve(move |_, _| (200, sse(frames)));
            let client: Box<dyn Model> = match protocol {
                Protocol::Codex => Box::new(Codex::loopback("fixture", port).unwrap()),
                Protocol::Responses => Box::new(Copilot::loopback("gpt-5.4-nano", port).unwrap()),
                Protocol::Chat => Box::new(Copilot::loopback("gemini-3.8-flash", port).unwrap()),
                _ => unreachable!(),
            };
            let mut shown = String::new();
            let (response, usage) = client.stream_measured(
                runtime::Call {
                    history: &[user()],
                    abort: &AtomicBool::new(false),
                    text: &mut |s| shown.push_str(s),
                    thinking: None,
                    event: &mut |_| {},
                },
                None,
            );
            server.join().unwrap();
            assert!(!response.message.fields.contains_key("measured"));
            if text == LOCAL {
                assert_eq!(response.message.fields["stop_reason"], "error");
                assert!(shown.is_empty() && response.message.text().is_empty());
            } else {
                assert_eq!(response.message.text(), "ok");
                assert_eq!(shown, "ok");
            }
            let usage = usage.expect("native subscription measurement missing");
            assert_eq!((usage.prompt, usage.output), (prompt, generated));
        }
    });
}

#[test]
fn codex_measured_exchange() {
    measured_exchange(Protocol::Codex);
}

#[test]
fn copilot_responses_measured_exchange() {
    measured_exchange(Protocol::Responses);
}

#[test]
fn copilot_chat_measured_exchange() {
    measured_exchange(Protocol::Chat);
}

#[test]
fn subscription_gate_and_validation() {
    isolated(|enabled| {
        let client = |p| AnthropicOAuth::loopback("claude-haiku-4-5", p);
        assert_eq!(client(1).is_ok(), enabled);
        if !enabled {
            return;
        }
        assert!(client(0).is_err());
        assert!(AnthropicOAuth::loopback("bad\nname", 1).is_err());
        assert!(client(1).unwrap().with_tools(vec![json!({})]).is_err());
        let runtime = crate::credentials::Store::new(std::path::Path::new("/"))
            .openai(Some("runtime"), None)
            .unwrap();
        assert!(AnthropicOAuth::new("claude-haiku-4-5", &runtime).is_err());
    });
}

fn client(port: u16) -> Result<AnthropicOAuth, Error> {
    AnthropicOAuth::loopback("claude-haiku-4-5", port)
}

#[test]
fn oauth_headers_system_and_shared_output_limit() {
    isolated(|enabled| {
        if !enabled {
            return;
        }
        let response = exchange(
            |p| {
                let c = client(p)
                    .unwrap()
                    .with_tools(tools())
                    .unwrap()
                    .with_instructions("local");
                assert!(c.clone().limit_output(42));
                assert!(!c.limit_output(43));
                Box::new(c)
            },
            &[user()],
            |head, b| {
                assert!(head.starts_with("POST /v1/messages "));
                for (name, want) in [
                    ("anthropic-version", "2023-06-01"),
                    ("anthropic-beta", "claude-code-20250219,oauth-2025-04-20"),
                    ("anthropic-dangerous-direct-browser-access", "true"),
                    ("x-app", "cli"),
                    ("user-agent", "claude-cli/2.1.75"),
                    ("accept", "application/json"),
                ] {
                    assert_eq!(header(head, name), Some(want));
                }
                assert_eq!(
                    b["system"][0]["text"],
                    "You are Claude Code, Anthropic's official CLI for Claude."
                );
                assert_eq!(b["system"][0]["cache_control"]["type"], "ephemeral");
                assert_eq!(b["system"][1]["text"], "local");
                assert_eq!(b["tools"][0]["name"], "Read");
                assert_eq!(b["max_tokens"], 42);
                assert_eq!(b["stream"], true);
                (200, messages("ok"))
            },
        );
        assert!(response.message.text() == "ok");
    });
}

#[test]
fn oauth_tool_names_round_trip() {
    isolated(|enabled| {
        if !enabled {
            return;
        }
        let call = exchange(
            |p| Box::new(client(p).unwrap().with_tools(tools()).unwrap()),
            &[user()],
            |_, b| {
                assert_eq!(b["system"].as_array().unwrap().len(), 1);
                assert_eq!(b["max_tokens"], 64000);
                (
                    200,
                    sse(vec![
                        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"Read","id":"r","input":{}}}),
                        json!({"type":"content_block_stop","index":0}),
                        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
                        json!({"type":"message_stop"}),
                    ]),
                )
            },
        );
        assert!(call.message.fields["content"][0]["name"] == "read");
        let result=serde_json::from_value(json!({"role":"toolResult","tool_call_id":"r","tool_name":"read","content":[{"type":"text","text":"done"}]})).unwrap();
        let refused = exchange(
            |p| Box::new(client(p).unwrap()),
            &[user(), call.message, result],
            |head, b| {
                assert_eq!(b["messages"][1]["content"][0]["name"], "Read");
                (429, header(head, "authorization").unwrap().to_owned())
            },
        );
        assert!(refused.message.fields["retryable"] == true);
    });
}

#[test]
fn echoed_credentials_never_reach_the_session() {
    isolated(|enabled| {
        if !enabled {
            return;
        }
        for status in [200, 500] {
            let err = exchange(
                |p| Box::new(client(p).unwrap()),
                &[user()],
                move |head, _| (status, messages(header(head, "authorization").unwrap())),
            );
            assert!(err.message.fields["retryable"] == false);
            assert!(err.message.text().is_empty());
        }
    });
}

#[test]
fn refusals_discard_private_provider_text_and_incomplete_streams() {
    isolated(|enabled| {
        if !enabled {
            return;
        }
        for (status, payload) in [
            (400, "private phrase"),
            (529, r#"{"error":{"message":"private phrase"}}"#),
            (200, "data: {"),
        ] {
            let response = exchange(
                |p| Box::new(client(p).unwrap()),
                &[user()],
                move |_, _| (status, payload.into()),
            );
            assert!(response.message.fields["retryable"] == (status == 529));
            assert!(response.message.text().is_empty());
            assert!(
                !json!(response.message)
                    .to_string()
                    .contains("private phrase")
            );
        }
    });
}

// Resolved has no public field constructor. Exercise the production gate
// with the same borrowed fields, without opening a credential store.
#[test]
fn official_endpoint_requires_an_online_anthropic_grant() {
    isolated(|enabled| {
        let build = |source, provider, offline| {
            AnthropicOAuth::from_grant(
                "claude-haiku-4-5",
                Grant {
                    source,
                    provider,
                    offline,
                    ..online("anthropic")
                },
            )
        };
        let ok = build(Source::OAuth, Some("anthropic"), false);
        assert_eq!(ok.is_ok(), enabled);
        if let Ok(c) = ok {
            assert!(destination(&c.0) == "https://api.anthropic.com/v1/messages");
        }
        assert!(build(Source::OAuth, Some("anthropic"), true).is_err());
        assert!(build(Source::OAuth, Some("github-copilot"), false).is_err());
        assert!(build(Source::Environment, Some("anthropic"), false).is_err());
    });
}

pub(in crate::openai) fn online(provider: &str) -> Grant<'_> {
    Grant {
        source: Source::OAuth,
        provider: Some(provider),
        offline: false,
        value: Some("synthetic"),
    }
}

pub(in crate::openai) fn destination(client: &Subscription) -> &str {
    &client.url
}

#[test]
fn oauth_summary_without_chat_settings() {
    isolated(|enabled| {
        if enabled {
            let response = run_exchange(
                |p| {
                    Box::new(
                        client(p)
                            .unwrap()
                            .with_tools(tools())
                            .unwrap()
                            .with_instructions("chat settings"),
                    )
                },
                &[],
                |_, body| {
                    assert!(body.get("tools").is_none());
                    assert!(!body.to_string().contains("chat settings"));
                    (200, messages("done"))
                },
                true,
            );
            assert_eq!(response.message.text(), "done");
        }
    });
}

#[test]
fn copilot_summary_without_chat_settings() {
    isolated(|enabled| {
        if enabled {
            let response = run_exchange(
                |p| {
                    Box::new(
                        crate::openai::Copilot::loopback("claude-haiku-4.5", p)
                            .unwrap()
                            .with_tools(tools())
                            .unwrap()
                            .with_instructions("chat settings"),
                    )
                },
                &[],
                |_, body| {
                    assert!(body.get("tools").is_none());
                    assert!(!body.to_string().contains("chat settings"));
                    (200, messages("done"))
                },
                true,
            );
            assert_eq!(response.message.text(), "done");
        }
    });
}
