//! Synthetic counterpart of model_registry/route_reference.py.
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

fn exercise(api: &str, saved: bool, reject: &str) {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join(".waing/agent");
    fs::create_dir_all(&agent).unwrap();
    for dir in [agent.parent().unwrap(), agent.as_path()] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let provider = if reject == "replacement" {
        "openai"
    } else {
        "custom-demo"
    };
    let mut config = json!({
        "api":api,"baseUrl":format!("http://{addr}/custom/v1"),"apiKey":"$DEMO_KEY",
        "headers":{"X-Tenant":"provider"},
        "models":[{"id":"demo","headers":{"X-Tenant":"${DEMO_TENANT}"}}]
    });
    match reject {
        "echo-key" => config["apiKey"] = json!("prefix-${DEMO_KEY}"),
        "flag" => config["headers"]["X-Flag"] = json!("t"),
        "duplicate" => config["models"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"demo"})),
        "slash" => config["models"][0]["id"] = json!("custom-demo/literal"),
        "foreign" => config["apiKey"] = json!("$OPENAI_API_KEY"),
        "echo" => config["models"][0]["headers"]["X-Tenant"] = json!("Token ${DEMO_TENANT}"),
        "authorization" => config["headers"]["Authorization"] = json!("forbidden"),
        "host" => config["headers"]["Host"] = json!("elsewhere.invalid"),
        "command" => config["apiKey"] = json!("!false"),
        "unknown" => config["api"] = json!("unknown"),
        "injection" => config["headers"]["X-Test"] = json!("bad\r\nX-Test: again"),
        _ => {}
    }
    fs::write(
        agent.join("models.json"),
        json!({"providers":{(provider):config}}).to_string(),
    )
    .unwrap();
    let mut auth = json!({"other":{"type":"api_key","key":"fixture-other-only"}});
    if saved || reject == "replacement" {
        let key = match reject {
            "template" => "$SAVED_DEMO",
            "saved-command" => "!false",
            "saved-foreign" => "$OPENAI_API_KEY",
            _ => "fixture-saved-only",
        };
        auth[provider] = json!({"type":"api_key","key":key});
    }
    let file = agent.join("auth.json");
    fs::write(&file, auth.to_string()).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_waing"));
    cmd.env_clear()
        .env("HOME", home.path())
        .env("OPENAI_API_KEY", "unrelated-fixture")
        .env("SAVED_DEMO", "fixture-saved-only")
        .env("DEMO_TENANT", "fixture-tenant")
        .current_dir(home.path())
        .stdin(Stdio::null());
    if !matches!(reject, "bare" | "qualified" | "mixed" | "slash") {
        cmd.args(["--provider", provider]);
    }
    cmd.args([
        "--model",
        match reject {
            "model" => "absent",
            "mixed" => " CuStOm-DeMo/DeMo ",
            "slash" => "custom-demo/literal",
            "qualified" => "custom-demo/demo",
            _ => "demo",
        },
        "--no-tools",
        "--no-session",
    ]);
    if reject != "consent" {
        cmd.arg("--approve");
    }
    if reject != "missing" {
        cmd.env("DEMO_KEY", "fixture-env-only");
    }
    if reject == "offline" {
        cmd.arg("--offline");
    }
    if reject == "veto" {
        cmd.env("WAING_OFFLINE", "1");
    }
    if reject == "override" {
        cmd.env("WAING_TEST_LOOPBACK_PORT", addr.port().to_string());
    }
    let responses = api == "openai-responses";
    let reply = if reject == "echo-key" {
        "fixture-env-only"
    } else if reject == "echo" {
        "fixture-tenant"
    } else {
        "matched"
    };
    let job = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut head = vec![];
        while !head.ends_with(b"\r\n\r\n") {
            let mut one = [0];
            if socket.read_exact(&mut one).is_err() {
                return None;
            }
            head.push(one[0]);
        }
        let head = String::from_utf8(head).unwrap();
        let len = head
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length: ")?
                    .parse()
                    .ok()
            })
            .unwrap();
        let mut body = vec![0; len];
        socket.read_exact(&mut body).unwrap();
        let event = if responses {
            json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"matched"}]}]}})
        } else {
            json!({"choices":[{"delta":{"content":reply},"finish_reason":"stop"}]})
        };
        write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {event}\n\n").unwrap();
        Some((head, serde_json::from_slice::<Value>(&body).unwrap()))
    });
    let out = cmd.arg("hello").output().unwrap();
    let _ = std::net::TcpStream::connect(addr);
    let request = job.join().unwrap();
    for data in [&out.stdout, &out.stderr] {
        let text = String::from_utf8_lossy(data);
        assert!(!text.contains("fixture-") && !text.contains("unrelated-fixture"));
    }
    if matches!(reject, "echo" | "echo-key") {
        assert!(request.is_some() && !out.status.success());
        return;
    }
    if !matches!(
        reject,
        "" | "mixed" | "slash" | "template" | "flag" | "qualified" | "bare" | "replacement"
    ) {
        assert!(request.is_none() && !out.status.success(), "{reject}");
        return;
    }
    assert!(out.status.success(), "configured provider was rejected");
    assert!(String::from_utf8_lossy(&out.stdout).contains("matched"));
    let (head, body) = request.unwrap();
    let suffix = if responses {
        "responses"
    } else {
        "chat/completions"
    };
    assert!(head.starts_with(&format!("POST /custom/v1/{suffix} HTTP/")));
    let key = if saved {
        "fixture-saved-only"
    } else {
        "fixture-env-only"
    };
    assert!(
        head.lines()
            .any(|l| l.eq_ignore_ascii_case(&format!("Authorization: Bearer {key}")))
    );
    assert!(
        head.lines()
            .any(|l| l.eq_ignore_ascii_case("X-Tenant: fixture-tenant"))
    );
    assert!(!head.contains("unrelated-fixture") && !head.contains("fixture-other-only"));
    assert_eq!(
        body["model"],
        if reject == "slash" {
            "custom-demo/literal"
        } else {
            "demo"
        }
    );
    assert!(body[if responses { "input" } else { "messages" }].is_array());
}

#[test]
fn configured_chat_routes_only_the_selected_providers_key() {
    exercise("openai-completions", false, "");
    exercise("openai-completions", true, "");
}

#[test]
fn configured_responses_uses_the_selected_api() {
    exercise("openai-responses", false, "");
}

#[test]
fn invalid_or_unapproved_routes_send_nothing() {
    for reason in [
        "missing",
        "duplicate",
        "host",
        "foreign",
        "authorization",
        "injection",
        "command",
        "offline",
        "veto",
        "consent",
        "model",
        "override",
        "unknown",
    ] {
        exercise("openai-completions", false, reason);
    }
}

#[test]
fn qualified_model_selects_provider() {
    exercise("openai-completions", false, "qualified");
}
#[test]
fn bare_unique_model_selects_provider() {
    exercise("openai-completions", false, "bare");
}
#[test]
fn replacement_endpoint_cannot_inherit_builtin_credentials() {
    exercise("openai-completions", false, "replacement");
}
#[test]
fn echoed_header_component_is_withheld() {
    exercise("openai-completions", false, "echo");
}

#[test]
fn echoed_key_component_is_withheld() {
    exercise("openai-completions", false, "echo-key");
}
#[test]
fn short_static_metadata_does_not_suppress_ordinary_replies() {
    exercise("openai-completions", false, "flag");
}

#[test]
fn qualified_names_are_trimmed_and_case_insensitive() {
    exercise("openai-completions", false, "mixed");
}
#[test]
fn literal_slash_id_survives_missing_qualified_match() {
    exercise("openai-completions", false, "slash");
}
#[test]
fn saved_template_resolves_before_configured_fallback() {
    exercise("openai-completions", true, "template");
}
#[test]
fn unsafe_saved_templates_fail_closed() {
    for reason in ["saved-command", "saved-foreign"] {
        exercise("openai-completions", true, reason);
    }
}
