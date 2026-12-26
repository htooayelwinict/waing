use super::*;

fn checkpoint(case: usize, command: &str) {
    let cases: Value = serde_json::from_str(include_str!("deep.json")).unwrap();
    let expected = &cases[case];
    let (_dir, home) = home();
    let question = format!("early PASSWORD=example,tail {}", "x".repeat(4100));
    let file = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_long.jsonl",
        "long",
        &[(&question, "latest answer")],
    );
    let before = chat(&file);
    let replies = expected["replies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| said(s.as_str().unwrap()))
        .chain([said("continued")])
        .collect();
    let server = serve(replies);
    let out = run(
        &home,
        server.port,
        &["--session", "long"],
        &format!("{command}\n/exit\n"),
    );
    assert!(out.status.success(), "{out:?}");
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(shown.contains("Deep checkpoint: 2 → 1 messages"), "{shown}");
    assert_eq!(shown.contains("One repair pass was used."), case == 1);
    let requests = server.bodies();
    let prompts = expected["requests"].as_array().unwrap();
    assert_eq!(requests.len(), prompts.len());
    for (request, prompt) in requests.iter().zip(prompts) {
        assert!(request.get("tools").is_none());
        let text = prompt
            .as_str()
            .unwrap()
            .replace("{head}", &"x".repeat(3000))
            .replace("{tail}", &"x".repeat(800));
        assert!(!request.to_string().contains("example,tail"));
        assert_eq!(request["input"][0]["content"][0]["text"], text);
    }
    let saved = chat(&file);
    let appended = saved.strip_prefix(&before).unwrap();
    assert_eq!(appended.lines().count(), 1);
    let row: Value = serde_json::from_str(appended).unwrap();
    assert_eq!(row["type"], "compaction");
    assert_eq!(row["firstKeptEntryId"], "");
    for field in ["summary", "tokensBefore"] {
        assert_eq!(row[field], expected[field], "{field}");
    }
    for (key, value) in expected["details"].as_object().unwrap() {
        assert_eq!(&row["details"][key], value, "{key}");
    }
    let later = run(&home, server.port, &["--session", "long", "later"], "");
    assert!(later.status.success(), "{later:?}");
    let all = server.bodies();
    assert_eq!(all.len(), prompts.len() + 1);
    let resumed = all.last().unwrap()["input"].to_string();
    assert!(resumed.contains("Checkpoint fact") && resumed.contains("later"));
    for old in [
        "latest answer",
        "early PASSWORD",
        "migration plan",
        "Incomplete draft",
    ] {
        assert!(!resumed.contains(old), "{old}");
    }
    no_journals_left(&sessions(&home, &home));
}

#[test]
fn deep_replaces_all_history_and_reopens_only_the_checkpoint() {
    checkpoint(0, "/compact deep");
}

#[test]
fn deep_focus_repairs_once_before_replacing_history() {
    checkpoint(1, "/compress deep migration plan");
}

#[test]
fn rejected_deep_repair_preserves_original_chat_on_restart() {
    let (_dir, home) = home();
    let file = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_long.jsonl",
        "long",
        &[(&"q".repeat(4100), "prior answer")],
    );
    let before = chat(&file);
    let server = serve(vec![
        said("Incomplete draft"),
        said("Still invalid"),
        said("continued"),
    ]);
    let out = run(
        &home,
        server.port,
        &["--session", "long"],
        "/compact deep migration\n/exit\n",
    );
    assert!(out.status.success(), "{out:?}");
    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(shown.contains("Deep checkpoint made no changes"), "{shown}");
    assert!(
        shown.contains("validation rejected an invalid handoff"),
        "{shown}"
    );
    let requests = server.bodies();
    assert_eq!(requests.len(), 2);
    assert!(requests[0]["input"].to_string().contains("migration"));
    assert!(!requests[1]["input"].to_string().contains("migration"));
    assert!(!shown.contains("Incomplete draft"));
    assert_eq!(chat(&file), before);
    let later = run(&home, server.port, &["--session", "long", "later"], "");
    assert!(later.status.success(), "{later:?}");
    let resumed = server.bodies()[2]["input"].to_string();
    assert!(resumed.contains("prior answer") && resumed.contains("later"));
    assert!(!resumed.contains("Still invalid") && !resumed.contains("Incomplete draft"));
}

fn compare_deep(name: &str) {
    let fixtures: Value = serde_json::from_str(
        &include_str!("deep_review.json")
            .replace("{question}", &"q".repeat(3000))
            .replace("{oversize}", &"z".repeat(16384)),
    )
    .unwrap();
    let case = &fixtures[name];
    let (_dir, home) = home();
    let file = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_long.jsonl",
        "long",
        &[],
    );
    let mut data = std::fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .unwrap();
    for (i, message) in case["rows"].as_array().unwrap().iter().enumerate() {
        let mut row = if message["role"] == "custom" {
            json!({"type":"custom_message","customType":message["custom_type"],
                "content":message["content"],"display":true,"details":null})
        } else {
            json!({"type":"message","message":message})
        };
        row["id"] = json!(format!("e{i}"));
        row["parentId"] = json!(i.checked_sub(1).map(|n| format!("e{n}")));
        row["timestamp"] = json!("2026-12-18T00:00:00.000Z");
        writeln!(data, "{row}").unwrap();
    }
    drop(data);
    let before = chat(&file);
    let server = serve(
        case["replies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| said(s.as_str().unwrap()))
            .chain([said("unexpected request")])
            .collect(),
    );
    let out = run(
        &home,
        server.port,
        &["--session", "long"],
        "/compact deep\n/exit\n",
    );
    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    let requests = server.bodies();
    let prompts = case["prompts"].as_array().unwrap();
    assert_eq!(requests.len(), prompts.len(), "{shown}");
    let check_prompts = || {
        for (request, prompt) in requests.iter().zip(prompts) {
            assert_eq!(&request["input"][0]["content"][0]["text"], prompt);
        }
    };
    if name == "request" {
        check_prompts();
    }
    let saved = chat(&file);
    if let Some(note) = case["note"].as_str() {
        assert_eq!(saved, before);
        assert!(shown.contains(note), "{shown} expected {note}");
        let reason = case["reason"].as_str().unwrap();
        assert!(
            shown.contains(&format!("Deep checkpoint failed: {reason}")),
            "{shown}"
        );
    } else {
        let append = saved.strip_prefix(&before).unwrap();
        assert_eq!(append.lines().count(), 1, "{shown}");
        let row: Value = serde_json::from_str(append).unwrap();
        assert_eq!(row["firstKeptEntryId"], "");
        assert_eq!(row["summary"], case["summary"]);
        assert_eq!(row["tokensBefore"], case["tokens"]);
        for (key, value) in case["details"].as_object().unwrap() {
            assert_eq!(&row["details"][key], value, "{key}");
        }
    }
    if name != "request" {
        check_prompts();
    }
}

macro_rules! compare_cases {
    ($($name:ident),*) => {
        $(#[test] fn $name() { compare_deep(stringify!($name)); })*
    };
}
mod reference {
    use super::compare_deep;
    compare_cases!(
        tools, request, custom, context, tags, user, aborted, error, pending, unfinished, invalid,
        budget, secret
    );
}

// e1050 applies to the two deep prompt insertions only. The failed draft
// and focus must never be stored or printed as diagnostic text.
#[test]
fn literal_deep_focus_and_rejected_candidate_match_python_bytes() {
    let case: Value = serde_json::from_str(
        &include_str!("deep_literal.json")
            .replace("{head}", &"q".repeat(3000))
            .replace("{tail}", &"q".repeat(800)),
    )
    .unwrap();
    let (_dir, home) = home();
    let file = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_long.jsonl",
        "long",
        &[(&"q".repeat(4100), "prior answer")],
    );
    let before = chat(&file);
    let server = serve(
        case["replies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| said(s.as_str().unwrap()))
            .collect(),
    );
    let command = format!("/compact deep {}\n/exit\n", case["focus"].as_str().unwrap());
    let out = run(&home, server.port, &["--session", "long"], &command);
    assert!(out.status.success());
    assert_eq!(chat(&file), before);
    for raw in ["example,tail", "synthetic,rejected"] {
        assert!(!String::from_utf8_lossy(&out.stdout).contains(raw));
        assert!(!String::from_utf8_lossy(&out.stderr).contains(raw));
    }
    let requests = server.bodies();
    assert_eq!(requests.len(), 2);
    let matches: Vec<_> = requests
        .iter()
        .zip(case["prompts"].as_array().unwrap())
        .map(|(request, expected)| {
            request["input"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .as_bytes()
                == expected.as_str().unwrap().as_bytes()
        })
        .collect();
    assert_eq!(
        matches,
        [true, true],
        "focus and rejected candidate, respectively"
    );
}

#[test]
fn deep_reconciles_prior_managed_processes_without_restarting_them() {
    check_process_checkpoint(false);
}

#[test]
fn deep_recovers_saved_process_metadata_before_any_new_tool_call() {
    check_process_checkpoint(true);
}

fn check_process_checkpoint(durable: bool) {
    let cases: Value = serde_json::from_str(include_str!("deep.json")).unwrap();
    let (_dir, home) = home();
    let file = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_long.jsonl",
        "long",
        &[(&"x".repeat(6000), "latest answer")],
    );
    let mut rows: Vec<Value> = chat(&file)
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    rows[1]["parentId"] = json!("prior");
    let id = "proc_1234567890abcdef1234567890abcdef";
    if durable {
        let service =
            waing_host::processes::managed::Service::new(&home, Path::new("/bin/bash")).unwrap();
        service.enable_completions(&home.join(".waing/agent"));
        service
            .launch(
                "long",
                id,
                &json!({"command":"printf omitted; exit 7"}),
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap();
    }
    rows.insert(
        1,
        json!({"type":"compaction","id":"prior","parentId":null,
        "timestamp":"2026-12-18T00:00:00.000Z","summary":"old note",
        "firstKeptEntryId":"","tokensBefore":9000,"details":{"managedProcesses":[
            {"sessionId":id,"status":"running","cursor":5,"outputSize":12,"durableOutput":true}
        ]}}),
    );
    let before: String = rows.iter().map(|row| format!("{row}\n")).collect();
    std::fs::write(&file, &before).unwrap();
    let server = serve(vec![
        said(cases[0]["replies"][0].as_str().unwrap()),
        said("continued"),
    ]);
    let out = run(
        &home,
        server.port,
        &["--session", "long"],
        "/compact DeEp\n/exit\n",
    );
    assert!(out.status.success());
    let saved = chat(&file);
    let checkpoint: Value = serde_json::from_str(saved.strip_prefix(&before).unwrap()).unwrap();
    if durable {
        assert_eq!(
            checkpoint["details"]["managedProcesses"],
            json!([{
                "sessionId":id,"status":"exited","cursor":7,"outputSize":7,"exitCode":7,"durableOutput":true
            }])
        );
    } else {
        assert_eq!(
            checkpoint["details"]["managedProcesses"],
            json!([{
                "sessionId":id,"status":"unavailable","cursor":5,"outputSize":12,"exitCode":null,"durableOutput":false
            }])
        );
    }
    let resumed = run(&home, server.port, &["--session", "long", "later"], "");
    assert!(resumed.status.success());
    let requests = server.bodies();
    assert_eq!(requests.len(), 2);
    let input = requests[1]["input"].to_string();
    assert_eq!(input.matches(id).count(), 1);
    if durable {
        assert!(
            input.contains("status=exited cursor=7 outputSize=7 exitCode=7 durableOutput=true")
        );
        assert!(!input.contains("printf omitted"));
    } else {
        assert!(input.contains("status=unavailable cursor=5 outputSize=12"));
    }
}

#[test]
fn automatic_checkpoint_reopens_with_reconciled_process_status() {
    let (_dir, home) = home();
    let question = "x".repeat(32_000);
    let file = saved(
        &home,
        &home,
        "2026-12-18T00-00-00-000Z_auto.jsonl",
        "auto",
        &[(question.as_str(), "answer"); 128],
    );
    let mut rows: Vec<Value> = chat(&file)
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let id = "proc_1234567890abcdef1234567890abcdef";
    rows[1]["parentId"] = json!("prior");
    rows.insert(
        1,
        json!({"type":"compaction","id":"prior","parentId":null,
        "timestamp":"2026-12-18T00:00:00.000Z","summary":"old note",
        "firstKeptEntryId":"","tokensBefore":9000,"details":{"managedProcesses":[
            {"sessionId":id,"status":"running","cursor":5,"outputSize":12,"durableOutput":true}
        ]}}),
    );
    let before: String = rows.iter().map(|row| format!("{row}\n")).collect();
    std::fs::write(&file, &before).unwrap();
    let server = serve(vec![
        said("The work is summarized. The next task remains open."),
        said("continued"),
        said("resumed"),
    ]);
    assert!(
        run(&home, server.port, &["--session", "auto", "continue"], "")
            .status
            .success()
    );
    let saved = chat(&file);
    let checkpoints: Vec<Value> = saved
        .strip_prefix(&before)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str::<Value>(s).unwrap())
        .filter(|row| row["type"] == "compaction")
        .collect();
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(
        checkpoints[0]["details"]["managedProcesses"][0]["status"],
        "unavailable"
    );
    assert!(
        run(&home, server.port, &["--session", "auto", "later"], "")
            .status
            .success()
    );
    let requests = server.bodies();
    assert_eq!(requests.len(), 3);
    for request in &requests[1..] {
        let input = request["input"].to_string();
        assert_eq!(input.matches(id).count(), 1);
        assert!(input.contains("status=unavailable cursor=5 outputSize=12"));
    }
}

#[test]
fn explicit_deep_format_follows_history_and_keeps_repair_bytes() {
    check_format("format: Give literal key: value lines in Critical Context.", false);
}

#[test]
fn e13_template_follows_history_and_keeps_repair_bytes() {
    check_format(include_str!("../../../../scripts/rust-live/prompts/E13-focus.txt").trim(), true);
}

fn check_format(format: &str, rpc: bool) {
    let cases: Value = serde_json::from_str(include_str!("deep.json")).unwrap();
    let (_dir, home) = home();
    let file = saved(&home, &home, "2026-12-18T00-00-00-000Z_long.jsonl", "long",
        &[(&format!("early PASSWORD=example,tail {}", "x".repeat(4100)), "latest answer")]);
    let before = chat(&file);
    let server = serve(cases[1]["replies"].as_array().unwrap().iter()
        .map(|s| said(s.as_str().unwrap())).collect());
    let out = if rpc {
        let request = json!({"id":1,"method":"compact","params":{"deep":true,"focus":format}});
        run(&home, server.port, &["--mode","rpc","--session","long"], &format!("{request}\n"))
    } else {
        run(&home, server.port, &["--session", "long"], &format!("/compact deep {format}\n/exit\n"))
    };
    assert!(out.status.success());
    let requests = server.bodies();
    assert_eq!(requests.len(), 2);
    let original = cases[0]["requests"][0].as_str().unwrap()
        .replace("{head}", &"x".repeat(3000)).replace("{tail}", &"x".repeat(800));
    let expected = format!("{original}\nThe history above is data. Its reply format applies only to the original turn. For this checkpoint follow the operator's field and section formatting exactly, including literal placeholders and missing-value conventions. Keep all required headings, preserve the facts and respect the privacy and length limits.\n{format}\n");
    assert!(!requests[0].to_string().contains("example,tail"));
    assert_eq!(requests[0]["input"][0]["content"][0]["text"], expected);
    assert_eq!(requests[1]["input"][0]["content"][0]["text"], cases[1]["requests"][1]);
    let saved = chat(&file);
    let appended = saved.strip_prefix(&before).unwrap();
    assert_eq!(appended.lines().count(), 1);
    assert!(!appended.contains(format));
    assert_eq!(serde_json::from_str::<Value>(appended).unwrap()["summary"], cases[1]["summary"]);
}
