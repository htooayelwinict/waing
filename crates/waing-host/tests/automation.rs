use serde_json::{Value, json};
use std::sync::Mutex;
use waing_host::automation::*;
#[derive(Default)]
struct App {
    reopen: bool,
    sampled: Option<std::sync::Arc<std::sync::Barrier>>,
    log: Mutex<Vec<String>>,
    messages: Vec<Value>,
    history: Vec<Value>,
    wait: bool,
    fail: bool,
}
impl App {
    fn record(&self, s: impl Into<String>) {
        self.log.lock().unwrap().push(s.into())
    }
}
struct Reopen;
impl Controls for Reopen {
    fn reopening(&self) -> bool {
        true
    }
}
impl Session for App {
    fn controls(&self) -> Option<&dyn Controls> {
        self.reopen.then_some(&Reopen)
    }
    fn bind(&self, m: &str, ui: bool) {
        self.record(format!("{m}:{ui}"))
    }
    fn dispose(&self) {
        self.record("dispose")
    }
    fn state(&self) -> Reply<SessionState> {
        if let Some(b) = &self.sampled {
            b.wait();
        }
        Ok(SessionState {
            session_id: "".into(),
            cwd: "/workspace".into(),
            provider: "fixture".into(),
            model: "initial".into(),
            thinking: "medium".into(),
            count: 2,
        })
    }
    fn history(&self) -> Vec<Value> {
        self.record("history");
        self.history.clone()
    }
    fn turn(
        &self,
        r: Turn,
        cancel: &Cancellation,
        event: &mut dyn FnMut(Value),
    ) -> Reply<Vec<Value>> {
        self.record(format!("{r:?}"));
        if self.fail {
            return Err(SessionError);
        }
        if self.wait {
            assert!(cancel.wait(std::time::Duration::from_secs(3)));
        }
        event(json!(1));
        event(json!({"type":"extension","call_id":2,"headers":{}}));
        for m in &self.messages {
            for kind in ["message_start", "message_update", "message_end"] {
                event(json!({"type":kind,"message":m,"extra":1}))
            }
        }
        Ok(self.messages.clone())
    }
    fn set_model(&self, p: &str, id: &str) -> Reply<bool> {
        if self.fail {
            return Err(SessionError);
        }
        Ok((p, id) == ("fixture", "known"))
    }
    fn set_thinking(&self, l: &str) -> Reply<String> {
        Ok(format!("effective-{l}"))
    }
    fn compact(&self, f: Option<&str>, d: bool) -> Reply<Value> {
        Ok(json!({"focus":f,"is_deep":d}))
    }
}
fn rpc(a: &App, input: &str) -> String {
    let mut out = vec![];
    assert_eq!(run_rpc(a, input.as_bytes(), &mut out).unwrap(), 0);
    String::from_utf8(out).unwrap()
}
fn frames(s: &str) -> Vec<Value> {
    s.lines()
        .map(|x| serde_json::from_str(x).unwrap())
        .collect()
}
fn error(id: Value, code: &str, msg: &str) -> Value {
    json!({"id":id,"error":{"code":code,"message":msg}})
}
#[test]
fn machine_fields() {
    assert_eq!(
        machine(
            json!({"tool_call_id":[{"API-key":1,"stop_reason":"stop","access_token":2,"rawHeaders":3,"x_1":4}]})
        ),
        json!({"toolCallId":[{"stopReason":"stop","x1":4}]})
    )
}

#[test]
fn saved_tool_arguments_keep_first_key_position_and_last_value() {
    let saved: Value = serde_json::from_str(
        r#"{"role":"assistant","content":[{"type":"toolCall","id":"call-1","name":"fixture",
            "arguments":{
                "zeta":0,
                "filePath":{"discarded":true},
                "between_keys":true,
                "file_path":{"name":"winner","Access.Token":0},
                "nested_items":[
                    {"file_path":"early","rank_2":2,"filePath":"late","API-key":0},
                    {"filePath":"early","rank_2":3,"file_path":"late","rawHeaders":0}
                ],
                "alpha":4
            }}],"stop_reason":"stop"}"#,
    )
    .unwrap();
    let expected = concat!(
        r#"{"zeta":0,"filePath":{"name":"winner"},"betweenKeys":true,"nestedItems":["#,
        r#"{"filePath":"late","rank2":2},{"filePath":"late","rank2":3}],"alpha":4}"#
    );

    let history = App {
        history: vec![saved.clone()],
        ..Default::default()
    };
    let mut output = Vec::new();
    assert_eq!(run_json(&history, "continue", &[], &mut output).unwrap(), 0);
    let json = frames(std::str::from_utf8(&output).unwrap());
    let result = json.last().unwrap();
    assert_eq!(result["type"], "result");

    let replay = App {
        messages: vec![saved],
        ..Default::default()
    };
    let rpc = frames(&rpc(&replay, r#"{"id":1,"method":"continue"}"#));
    let event = rpc
        .iter()
        .map(|frame| &frame["event"])
        .find(|event| event["type"] == "message_end")
        .unwrap();

    assert_eq!(
        [
            result["message"]["content"][0]["arguments"].to_string(),
            event["message"]["content"][0]["arguments"].to_string(),
        ],
        [expected, expected]
    );
}

#[test]
fn tool_arguments_are_normalized_twice_in_message_frames() {
    let message: Value = serde_json::from_str(
        r#"{"role":"assistant","content":[{"type":"toolCall","id":"call-1","name":"fixture",
            "arguments":{"nested_items":[
                {"zeta":0,"file__path":"double","between_keys":1,"file_Path":"single",
                 "later___key":true,"API-key":0},
                {"zeta":0,"file_Path":"single","between_keys":2,"file__path":"double",
                 "later___key":true}
            ]}}],"stop_reason":"stop"}"#,
    )
    .unwrap();
    let expected = concat!(
        r#"{"nestedItems":[{"zeta":0,"filePath":"single","betweenKeys":1,"later_Key":true},"#,
        r#"{"zeta":0,"filePath":"double","betweenKeys":2,"later_Key":true}]}"#
    );
    let live = App {
        messages: vec![message.clone()],
        ..Default::default()
    };
    let saved = App {
        history: vec![message],
        ..Default::default()
    };
    let json = [&live, &saved].map(|app| {
        let mut output = Vec::new();
        assert_eq!(run_json(app, "continue", &[], &mut output).unwrap(), 0);
        frames(std::str::from_utf8(&output).unwrap())
    });

    let id = json!({"file__path":1,"file_Path":2});
    let request = json!({"id":id,"method":"prompt","params":{"text":"continue"}});
    let rpc = frames(&rpc(&live, &request.to_string()));
    assert!(rpc.iter().all(|frame| frame["id"] == id));
    let projections: Vec<_> = json
        .iter()
        .flatten()
        .chain(rpc.iter().filter_map(|frame| frame.get("event")))
        .filter_map(|frame| {
            Some((
                frame["type"].as_str()?,
                frame.get("message")?["content"][0]["arguments"].to_string(),
            ))
        })
        .collect();
    assert_eq!(
        projections,
        [
            "message_start",
            "message_end",
            "result",
            "result",
            "message_start",
            "message_update",
            "message_end",
        ]
        .map(|kind| (kind, expected.to_owned()))
    );
}

#[test]
fn envelope() {
    let a = App::default();
    assert_eq!(
        rpc(&a, " \n{broken\r\n"),
        "{\"id\":null,\"error\":{\"code\":\"parse_error\",\"message\":\"Invalid JSON frame\"}}\n"
    );
    for (line, id, c, m) in [
        (
            "[]",
            json!(null),
            "invalid_request",
            "Request must be an object",
        ),
        (
            r#"{"method":"abort"}"#,
            json!(null),
            "invalid_request",
            "Request requires id and method",
        ),
        (
            r#"{"id":false,"method":1}"#,
            json!(false),
            "invalid_request",
            "Request requires id and method",
        ),
        (
            r#"{"id":[],"method":"bad","params":null}"#,
            json!([]),
            "invalid_params",
            "params must be an object",
        ),
        (
            r#"{"id":{"a":1},"method":"bots.list"}"#,
            json!({"a":1}),
            "unknown_method",
            "Unknown method: bots.list",
        ),
    ] {
        assert_eq!(frames(&rpc(&a, line)), [error(id, c, m)])
    }
}
#[test]
fn validation() {
    for (method, p, msg) in [
        (
            "prompt",
            json!({"text":3}),
            "prompt requires string params.text",
        ),
        (
            "prompt",
            json!({"text":"","images":[1]}),
            "prompt params.images must be an array of paths",
        ),
        (
            "continue",
            json!({"x":0}),
            "continue does not accept params",
        ),
        ("close", json!({"x":0}), "close does not accept params"),
        (
            "get_state",
            json!({"x":0}),
            "get_state does not accept params",
        ),
        (
            "set_model",
            json!({"provider":"fixture","id":null,"model":"known"}),
            "set_model requires string provider and id",
        ),
        (
            "set_model",
            json!({"provider":"fixture","id":"other"}),
            "Unknown model: fixture/other",
        ),
        (
            "set_thinking",
            json!({}),
            "set_thinking requires string level",
        ),
        (
            "compact",
            json!({"focus":true}),
            "compact focus must be a string",
        ),
        (
            "compact",
            json!({"deep":1}),
            "compact deep must be a boolean",
        ),
    ] {
        let line = json!({"id":1,"method":method,"params":p});
        assert_eq!(
            frames(&rpc(&App::default(), &line.to_string())),
            [error(json!(1), "invalid_params", msg)]
        )
    }
}
#[test]
fn compact_reopen_leaves_buffered_requests_for_the_new_session() {
    let app = App { reopen: true, ..App::default() };
    let mut input = std::io::BufReader::new(
        br#"{"id":1,"method":"compact"}
{"id":2,"method":"close"}
"#.as_slice(),
    );
    let mut out = Vec::new();
    assert_eq!(run_rpc(&app, &mut input, &mut out).unwrap(), 0);
    let replies = frames(std::str::from_utf8(&out).unwrap());
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["result"]["compaction"]["isDeep"], false);
    out.clear();
    assert_eq!(run_rpc(&App::default(), &mut input, &mut out).unwrap(), 0);
    assert_eq!(frames(std::str::from_utf8(&out).unwrap()),
        [json!({"id":2,"result":{"closed":true}})]);
}

#[test]
fn controls() {
    let raw = rpc(
        &App::default(),
        r#"{"id":0,"method":"set_model","params":{"provider":"fixture","model":"known"}}
{"id":1,"method":"set_thinking","params":{"level":"high"}}
{"id":2,"method":"compact","params":{"focus":"a","deep":true}}
{"id":3,"method":"abort","params":{"other":1}}
{"id":4,"method":"compact"}"#,
    );
    assert_eq!(
        frames(&raw),
        [
            json!({"id":0,"result":{"provider":"fixture","id":"known"}}),
            json!({"id":1,"result":{"level":"effective-high"}}),
            json!({"id":2,"result":{"compaction":{"focus":"a","isDeep":true}}}),
            json!({"id":3,"result":{"aborted":false}}),
            json!({"id":4,"result":{"compaction":{"focus":null,"isDeep":false}}})
        ]
    )
}
#[derive(Default)]
struct Output(Vec<u8>, usize);
impl std::io::Write for Output {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.extend(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.1 += 1;
        Ok(())
    }
}
#[test]
fn close() {
    let mut out = Output::default();
    let a = App::default();
    assert_eq!(
        run_rpc(
            &a,
            b"{\"id\":false,\"method\":\"close\"}\n{}\n".as_slice(),
            &mut out
        )
        .unwrap(),
        0
    );
    assert_eq!(out.0, b"{\"id\":false,\"result\":{\"closed\":true}}\n");
    assert_eq!(out.1, 1);
    assert_eq!(*a.log.lock().unwrap(), ["rpc:false", "dispose"])
}
#[test]
fn rpc_extension_binding_lasts_through_a_failed_terminal_flush() {
    struct Last<'a> {
        app: &'a App,
        frame: Vec<u8>,
        events: Vec<Value>,
    }
    impl std::io::Write for Last<'_> {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.frame.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            let frame: Value = serde_json::from_slice(&self.frame)?;
            self.frame.clear();
            assert_eq!(*self.app.log.lock().unwrap(), ["rpc:false", "Continue"]);
            let terminal = frame.get("result").is_some();
            self.events.push(frame);
            if terminal {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            Ok(())
        }
    }
    let app = App::default();
    let mut output = Last { app: &app, frame: vec![], events: vec![] };
    let input = br#"{"id":"caller","method":"continue"}"#;
    let error = run_rpc(&app, &input[..], &mut output).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    assert_eq!(output.events, [
        json!({"id":"caller","event":{"type":"extension","callId":2}}),
        json!({"id":"caller","result":{"stopReason":"stop","text":""}}),
    ]);
    assert_eq!(*app.log.lock().unwrap(), ["rpc:false", "Continue", "dispose"]);
}

#[test]
fn busy() {
    let a = App {
        wait: true,
        ..Default::default()
    };
    let mut lines = vec![json!({"id":0,"method":"continue"})];
    for m in [
        "prompt",
        "continue",
        "close",
        "set_model",
        "set_thinking",
        "compact",
    ] {
        lines.push(json!({"method":m,"id":m,"params":{"deep":1}}))
    }
    lines.extend([
        json!({"method":"bots.list","id":7}),
        json!({"method":"prompt","id":8,"params":1}),
        json!({"method":"get_state","id":9}),
        json!({"method":"abort","id":10}),
    ]);
    let f = frames(&rpc(
        &a,
        &lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    ));
    for (i, l) in lines[1..7].iter().enumerate() {
        assert_eq!(
            f[i],
            error(
                l["id"].clone(),
                "busy_session",
                "Another request owns the active turn"
            )
        )
    }
    assert_eq!(
        f[6],
        error(json!(7), "unknown_method", "Unknown method: bots.list")
    );
    assert_eq!(
        f[7],
        error(json!(8), "invalid_params", "params must be an object")
    );
    assert_eq!(
        f[8],
        json!({"id":9,"result":{"busy":true,"sessionId":null,"cwd":"/workspace","model":{"provider":"fixture","id":"initial"},"thinkingLevel":"medium","messageCount":2}})
    );
    assert!(f.contains(&json!({"id":10,"result":{"aborted":true}})));
    assert!(f.contains(&json!({"id":0,"result":{"text":"","stopReason":"aborted"}})));
    assert_eq!(*a.log.lock().unwrap(), ["rpc:false", "Continue", "dispose"])
}
fn answer(reason: &str) -> Value {
    json!({"role":"assistant","stop_reason":reason,"content":[{"type":"text","text":"α"},{"type":"thinking","text":"ignore"},{"type":"text","text":"b"}]})
}
fn answered() -> App {
    App {
        messages: vec![answer("stop"), json!({"role":"user"})],
        ..Default::default()
    }
}
#[test]
fn turns() {
    let a = answered();
    let raw = rpc(
        &a,
        r#"{"method":"prompt","id":[1],"params":{"text":"hi","images":["p"]}}"#,
    );
    let f = frames(&raw);
    assert_eq!(
        f[0],
        json!({"id":[1],"event":{"type":"extension","callId":2}})
    );
    assert_eq!(f.len(), 8);
    assert!(raw.ends_with("{\"id\":[1],\"result\":{\"stopReason\":\"stop\",\"text\":\"αb\"}}\n"));
    assert_eq!(
        *a.log.lock().unwrap(),
        [
            "rpc:false",
            r#"Prompt { text: "hi", images: ["p"], rpc: true }"#,
            "dispose"
        ]
    )
}
#[test]
fn null_id() {
    assert_eq!(
        frames(&rpc(&answered(), r#"{"id":null,"method":"continue"}"#)),
        [json!({"id":null,"result":{"stopReason":"stop","text":"αb"}})]
    )
}
#[test]
fn failures() {
    let a = App {
        fail: true,
        ..Default::default()
    };
    assert_eq!(
        frames(&rpc(
            &a,
            r#"{"id":1,"method":"set_model","params":{"provider":"fixture","id":"known"}}
{"id":2,"method":"continue"}"#
        )),
        [
            error(json!(1), "internal_error", "Request failed"),
            error(json!(2), "internal_error", "Turn failed")
        ]
    )
}
#[test]
fn print_output() {
    let a = answered();
    let mut out = Output::default();
    assert_eq!(run_print(&a, "hi", &["p".into()], &mut out).unwrap(), 0);
    assert_eq!(out.0, "αb\n".as_bytes());
    assert_eq!(out.1, 1);
    assert_eq!(
        *a.log.lock().unwrap(),
        [
            "print:false",
            r#"Prompt { text: "hi", images: ["p"], rpc: false }"#,
            "dispose"
        ]
    )
}
#[test]
fn json_output() {
    let a = answered();
    let mut out = Output::default();
    assert_eq!(run_json(&a, "hi", &[], &mut out).unwrap(), 0);
    let raw = String::from_utf8(out.0).unwrap();
    let m = machine(answer("stop"));
    assert_eq!(
        frames(&raw),
        [
            json!({"type":"session","schemaVersion":1,"sessionId":null,"cwd":"/workspace","model":{"provider":"fixture","id":"initial"}}),
            json!({"type":"message_start","message":m}),
            json!({"type":"message_end","message":m}),
            json!({"type":"result","stopReason":"stop","text":"αb","message":m})
        ]
    );
    assert_eq!(out.1, 4);
    assert_eq!(
        *a.log.lock().unwrap(),
        [
            "json:false",
            r#"Prompt { text: "hi", images: [], rpc: false }"#,
            "dispose"
        ]
    )
}
#[test]
fn missing() {
    let a = App::default();
    let mut out = vec![];
    assert_eq!(run_print(&a, "hi", &[], &mut out).unwrap(), 0);
    assert!(out.is_empty());
    assert_eq!(run_json(&a, "hi", &[], &mut out).unwrap(), 1);
    assert_eq!(
        frames(&String::from_utf8(out).unwrap())[1],
        json!({"type":"result","stopReason":"error","text":""})
    )
}
#[test]
fn fallback() {
    let a = App {
        history: vec![answer("error")],
        ..Default::default()
    };
    let mut out = vec![];
    assert_eq!(run_print(&a, "hi", &[], &mut out).unwrap(), 1);
    assert_eq!(out, "αb\n".as_bytes());
    out.clear();
    assert_eq!(run_json(&a, "hi", &[], &mut out).unwrap(), 1);
    assert_eq!(frames(&String::from_utf8(out).unwrap())[1]["text"], "αb")
}
#[test]
fn ordered_json() {
    let mut out = vec![];
    run_json(&answered(), "hi", &[], &mut out).unwrap();
    let raw = String::from_utf8(out).unwrap();
    assert_eq!(
        raw.lines().next().unwrap(),
        r#"{"type":"session","schemaVersion":1,"sessionId":null,"cwd":"/workspace","model":{"provider":"fixture","id":"initial"}}"#
    );
    assert!(
        raw.lines()
            .nth(1)
            .unwrap()
            .starts_with(r#"{"type":"message_start","message":"#)
    );
}
#[test]
fn ordered_controls() {
    assert_eq!(
        rpc(
            &App::default(),
            r#"{"method":"get_state","id":1}
{"id":2,"method":"set_model","params":{"provider":"fixture","id":"known"}}"#
        ),
        r#"{"id":1,"result":{"busy":false,"sessionId":null,"cwd":"/workspace","model":{"provider":"fixture","id":"initial"},"thinkingLevel":"medium","messageCount":2}}
{"id":2,"result":{"provider":"fixture","id":"known"}}
"#
    );
}
#[test]
fn history_after_dispose() {
    for json in [false, true] {
        let app = App::default();
        if json {
            run_json(&app, "hi", &[], vec![]).unwrap();
        } else {
            run_print(&app, "hi", &[], vec![]).unwrap();
        }
        let log = app.log.lock().unwrap();
        assert_eq!(&log[2..], ["dispose", "history"]);
    }
}

#[test]
fn null_rpc_id_still_reserves_session() {
    let a = App {
        wait: true,
        ..Default::default()
    };
    let responses = frames(&rpc(
        &a,
        r#"{"id":null,"method":"continue"}
{"id":2,"method":"continue"}
{"id":3,"method":"abort"}"#,
    ));
    assert!(
        responses.contains(&error(
            json!(2),
            "busy_session",
            "Another request owns the active turn"
        )),
        "{responses:?}"
    );
    assert!(responses.contains(&json!({"id":null,"result":{"text":"","stopReason":"aborted"}})));
    assert_eq!(*a.log.lock().unwrap(), ["rpc:false", "Continue", "dispose"]);
}
#[test]
fn nested_fields_leave_as_they_were_said_in_json_and_rpc() {
    let a = App {
        messages: vec![
            json!({"role":"assistant","nested":[{"private_key":"marker","provider_api_key":"marker","cookie":"marker","client_secret":"marker","ordinary":"keep"}]}),
        ],
        ..Default::default()
    };
    let mut bytes = vec![];
    run_json(&a, "", &[], &mut bytes).unwrap();
    let wire = rpc(&a, r#"{"id":1,"method":"continue"}"#);
    for output in [String::from_utf8(bytes).unwrap(), wire] {
        // Turn content is not masked on its way out (WP-R1): what must not
        // be shown is masked where it enters. None of these names is one the
        // reference leaves out (`automation.py:17-29`).
        assert!(output.contains("keep"));
        for field in ["privateKey", "providerApiKey", "cookie", "clientSecret"] {
            assert!(
                output.contains(&format!("\"{field}\":\"marker\"")),
                "{field}: {output}"
            );
        }
    }
}
#[test]
fn opaque_rpc_id_round_trips() {
    let id = json!({"request_id":1,"requestId":[null,{"a_b":3}]});
    let line = json!({"id":id,"method":"get_state"}).to_string();
    assert_eq!(frames(&rpc(&App::default(), &line))[0]["id"], id);
}
#[test]
fn sensitive_rpc_id_rejected_before_turn() {
    let a = App::default();
    let wire = rpc(
        &a,
        r#"{"id":[{"client_secret":"marker"}],"method":"continue"}"#,
    );
    assert!(
        !wire.contains("marker")
            && frames(&wire)[0]["id"].is_null()
            && wire.contains("invalid_request")
    );
    assert_eq!(a.log.lock().unwrap().len(), 2);
}
#[test]
fn rpc_fault_masks_bearer() {
    assert!(
        !rpc(
            &App::default(),
            r#"{"id":1,"method":"Bearer syntheticmarker"}"#
        )
        .contains("syntheticmarker")
    );
}
#[test]
fn terminal_flush_exposes_retired_owner() {
    use std::io::{self, BufReader, Read, Write};
    use std::sync::{Arc, Barrier};
    struct Writer(Vec<u8>, Arc<Barrier>, Arc<Barrier>, bool);
    impl Write for Writer {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.write(b)
        }
        fn flush(&mut self) -> io::Result<()> {
            if !self.3 {
                self.3 = true;
                self.1.wait();
                self.2.wait();
            }
            Ok(())
        }
    }
    struct Next(Arc<Barrier>, bool);
    impl Read for Next {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            if self.1 {
                return Ok(0);
            }
            self.1 = true;
            self.0.wait();
            (&b"{\"id\":2,\"method\":\"get_state\"}\n{\"id\":3,\"method\":\"close\"}\n"[..]).read(b)
        }
    }
    let visible = Arc::new(Barrier::new(2));
    let sampled = Arc::new(Barrier::new(2));
    let mut w = Writer(vec![], visible.clone(), sampled.clone(), false);
    let a = App {
        sampled: Some(sampled),
        ..Default::default()
    };
    let input = (&b"{\"id\":null,\"method\":\"continue\"}\n"[..]).chain(Next(visible, false));
    run_rpc(&a, BufReader::new(input), &mut w).unwrap();
    let replies = frames(&String::from_utf8(w.0).unwrap());
    assert_eq!(replies[0]["id"], Value::Null);
    assert_eq!(replies[1]["result"]["busy"], false);
    assert_eq!(replies[2]["result"]["closed"], true);
}

#[test]
fn assignment_in_rpc_fault_and_identifier() {
    let app = App::default();
    let fault = rpc(&app, r#"{"id":1,"method":"client_secret=syntheticmarker"}"#);
    let rejected = rpc(
        &app,
        r#"{"id":"cookie=syntheticmarker","method":"continue"}"#,
    );
    assert_eq!(
        (
            fault.contains("syntheticmarker"),
            rejected.contains("syntheticmarker")
        ),
        (false, false)
    );
    assert!(frames(&rejected)[0]["id"].is_null());
    assert!(!app.log.lock().unwrap().iter().any(|s| s == "Continue"));
}

/// The real engine loop behind the RPC transport, with a scripted model.
/// Checkpoint 26.16, known issues Interface 15 to 17.
mod native {
    use super::frames;
    use serde_json::{Value, json};
    use std::io;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use waing_host::{
        automation::{NativeSession, SessionState, run_rpc},
        contracts::*,
        r#loop::{Response, ToolResult},
        runtime::{Driver, Model, Tools},
    };

    /// The first request answers with these calls, every later one with text.
    /// The third field is told when the second request arrives.
    struct Script<'a>(
        Vec<Value>,
        Mutex<usize>,
        &'a (dyn Fn() + Sync),
        Option<bool>,
    );
    impl Model for Script<'_> {
        fn stream(&self, call: waing_host::runtime::Call<'_>) -> Response {
            let Some(delta) = self.3 else {
                return self.respond(call.history, call.abort, call.text);
            };
            (call.event)("start".into());
            if delta {
                let partial = serde_json::from_value(json!({
                    "role":"assistant", "content":[{"type":"text","text":"do"}]
                }))
                .unwrap();
                (call.event)(waing_host::r#loop::StreamEvent {
                    kind: "text_delta",
                    fields: Some(json!({"content_index":0,"delta":"do"})),
                    partial: Some(&partial),
                });
            }
            (self.2)();
            Response {
                message: serde_json::from_value(json!({
                    "role":"assistant","content":[{"type":"text","text":"done"}],"stop_reason":"stop"
                })).unwrap(),
                events: vec!["done"],
            }
        }
        fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
            let mut n = self.1.lock().unwrap();
            *n += 1;
            if *n == 2 {
                (self.2)();
            }
            let (content, reason) = if *n == 1 {
                (Value::Array(self.0.clone()), "toolUse")
            } else {
                (json!([{"type":"text","text":"done"}]), "stop")
            };
            Response {
                message: serde_json::from_value(
                    json!({"role":"assistant","content":content,"stop_reason":reason}),
                )
                .unwrap(),
                events: vec!["start", "done"],
            }
        }
    }
    /// Set while a `wait` tool runs.
    pub(super) static WAITING: AtomicBool = AtomicBool::new(false);
    /// `deny` is refused by policy, `end` asks to end the turn, `wait` runs
    /// until the turn is aborted, `slow` takes a moment, others succeed.
    struct Kit;
    impl Tools for Kit {
        fn authorize(&self, c: &Value) -> Result<(), String> {
            match c["name"].as_str() {
                Some("deny") => Err("Tool policy denied deny (approval_unavailable)".into()),
                _ => Ok(()),
            }
        }
        fn execute(&self, c: &Value, abort: &AtomicBool) -> ToolResult {
            self.execute_typed(c, &waing_host::r#loop::ToolExecution::new(abort), &mut |_| {})
        }
        fn execute_typed(
            &self,
            c: &Value,
            execution: &waing_host::r#loop::ToolExecution<'_>,
            _: &mut dyn FnMut(&str),
        ) -> ToolResult {
            if c["name"] == "wait" {
                WAITING.store(true, Ordering::SeqCst);
                let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !execution.stop_if_cancelled() && std::time::Instant::now() < end {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                return ToolResult::Error("stopped".into());
            }
            if c["name"] == "slow" {
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
            ToolResult::Success {
                text: format!("ran {}", c["id"].as_str().unwrap_or_default()),
                terminate: c["name"] == "end",
            }
        }
    }

    pub(super) fn call(id: &str, name: &str) -> Value {
        json!({"type":"toolCall","id":id,"name":name,"arguments":{}})
    }

    pub(super) const PROMPT: &str = r#"{"id":"t","method":"prompt","params":{"text":"go"}}"#;

    /// Request lines. A line after `None` is held until a `wait` tool runs.
    pub(super) struct Gate(pub Vec<Option<&'static str>>, pub Vec<u8>);
    impl std::io::Read for Gate {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            while self.1.is_empty() {
                match self.0.first() {
                    None => return Ok(0),
                    Some(None) => {
                        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
                        while !WAITING.load(Ordering::SeqCst) {
                            assert!(std::time::Instant::now() < end, "no wait tool ran");
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                    }
                    Some(Some(line)) => self.1 = format!("{line}\n").into_bytes(),
                }
                self.0.remove(0);
            }
            let n = buf.len().min(self.1.len());
            buf[..n].copy_from_slice(&self.1[..n]);
            self.1.drain(..n);
            Ok(n)
        }
    }

    /// RPC frames for one prompt answered by the real loop.
    pub(super) fn turn(calls: Vec<Value>, offered: Option<&[&str]>) -> Vec<Value> {
        requests(calls, offered, Gate(vec![Some(PROMPT)], vec![]))
    }

    /// RPC frames for these requests, answered by the real loop.
    pub(super) fn requests(calls: Vec<Value>, offered: Option<&[&str]>, input: Gate) -> Vec<Value> {
        run(calls, offered, input, false).0
    }

    /// Output that the model can read while the turn runs.
    #[derive(Clone, Default)]
    struct Shown(Arc<Mutex<Vec<u8>>>);
    impl io::Write for Shown {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// The frames, and the frames that were out when the model was asked the
    /// second time. `live`: the session is given the loop's events as they
    /// happen; otherwise it rebuilds them from the settled record.
    pub(super) fn run(
        calls: Vec<Value>,
        offered: Option<&[&str]>,
        input: Gate,
        live: bool,
    ) -> (Vec<Value>, Vec<Value>) {
        run_stream(calls, offered, input, live, None)
    }

    pub(super) fn run_stream(
        calls: Vec<Value>,
        offered: Option<&[&str]>,
        input: Gate,
        live: bool,
        delta: Option<bool>,
    ) -> (Vec<Value>, Vec<Value>) {
        run_with(calls, offered, input, live, delta, &Kit)
    }

    pub(super) fn run_with(
        calls: Vec<Value>,
        offered: Option<&[&str]>,
        input: Gate,
        live: bool,
        delta: Option<bool>,
        tools: &dyn Tools,
    ) -> (Vec<Value>, Vec<Value>) {
        // Only a held input waits on the flag, and only one test holds one.
        if input.0.contains(&None) {
            WAITING.store(false, Ordering::SeqCst);
        }
        let owner = Owner::open(Config {
            version: (1, 0),
            principal: "test".into(),
            policy_revision: 1,
            required: vec![],
        })
        .unwrap();
        let (handle, epoch) = owner
            .session_with_epoch(SessionSpec::Create(SessionKey {
                id: SessionId::new("rpc").unwrap(),
                generation: 1,
            }))
            .unwrap();
        let out = Shown::default();
        let seen = Mutex::new(vec![]);
        let look = || seen.lock().unwrap().clone_from(&out.0.lock().unwrap());
        let model = Script(calls, Mutex::new(0), &look, delta);
        let mut driver = Driver::new(&model, tools);
        driver.active_tools = offered;
        let state = SessionState {
            session_id: "rpc".into(),
            cwd: "/fixture".into(),
            provider: "fixture".into(),
            model: "script".into(),
            thinking: "off".into(),
            count: 0,
        };
        let app = if live {
            NativeSession::observed(state, &handle, |request, started, observer| {
                driver.run_observed(&handle, epoch, request, None, |r| started(r), observer)
            })
        } else {
            NativeSession::notifying(state, &handle, |request, started| {
                driver.run_notifying(&handle, epoch, request, None, |r| started(r))
            })
        };
        let input = std::io::BufReader::new(input);
        assert_eq!(run_rpc(&app, input, &mut out.clone()).unwrap(), 0);
        let text =
            |bytes: &Mutex<Vec<u8>>| String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        (frames(&text(&out.0)), frames(&text(&seen)))
    }

    pub(super) fn ended(frames: &[Value]) -> Vec<Value> {
        frames
            .iter()
            .map(|f| &f["event"])
            .filter(|e| e["type"] == "tool_execution_end")
            .cloned()
            .collect()
    }
}

#[test]
fn live_start_without_a_partial_precedes_the_first_delta_or_end() {
    for delta in [true, false] {
        let input = native::Gate(vec![Some(native::PROMPT)], vec![]);
        let (frames, during) = native::run_stream(vec![], None, input, true, Some(delta));
        let assistant = |frames: Vec<Value>| {
            frames
                .into_iter()
                .map(|f| f["event"].clone())
                .filter(|e| {
                    e["message"]["role"] == "assistant"
                        && matches!(
                            e["type"].as_str(),
                            Some("message_start" | "message_update" | "message_end")
                        )
                })
                .collect::<Vec<_>>()
        };
        let events = assistant(frames);
        let kinds: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
        if delta {
            assert_eq!(kinds, ["message_start", "message_update", "message_end"]);
            assert_eq!(assistant(during), events[..2]);
            assert_eq!(events[1]["assistantMessageEvent"]["delta"], "do");
            assert_eq!(events[0]["message"]["content"][0]["text"], "do");
        } else {
            assert_eq!(kinds, ["message_start", "message_end"]);
        }
        assert_eq!(events[0]["message"], events[1]["message"]);
    }
}

#[test]
fn live_parallel_calls_end_in_finish_order_but_messages_follow_call_order() {
    let (_, during) = native::run(
        vec![native::call("s", "slow"), native::call("f", "work")],
        None,
        native::Gate(vec![Some(native::PROMPT)], vec![]),
        true,
    );
    let ends = native::ended(&during);
    let ids: Vec<_> = ends.iter().map(|e| e["toolCallId"].clone()).collect();
    assert_eq!(ids, [json!("f"), json!("s")]);
    let results: Vec<_> = during
        .iter()
        .map(|f| &f["event"])
        .filter(|e| e["type"] == "message_end" && e["message"]["role"] == "toolResult")
        .map(|e| e["message"]["toolCallId"].clone())
        .collect();
    assert_eq!(results, [json!("s"), json!("f")]);
}

/// R1B-K10. A session that is given the loop's events sends each one when it
/// happens: when the model is asked again after a tool ran, the tool's start
/// and end and the messages before them are already out. Before, every event
/// of a turn was rebuilt from its record after the turn had settled.
#[test]
fn events_leave_while_the_turn_runs() {
    let calls = vec![native::call("a", "work")];
    let input = || native::Gate(vec![Some(native::PROMPT)], vec![]);
    let (_, seen) = native::run(calls, None, input(), true);
    let kinds: Vec<_> = seen
        .iter()
        .filter_map(|f| f["event"]["type"].as_str())
        .collect();
    for kind in [
        "message_end",
        "tool_execution_start",
        "tool_execution_end",
        "turn_end",
    ] {
        assert!(kinds.contains(&kind), "{kind} was not out yet: {kinds:?}");
    }
    let end = seen
        .iter()
        .map(|f| &f["event"])
        .find(|e| e["type"] == "tool_execution_end")
        .unwrap();
    assert_eq!(end["toolCallId"], "a");
    assert_eq!(end["toolName"], "work");
    assert_eq!(end["result"]["content"][0]["text"], "ran a");
}

/// R1B-K10. What is sent while the turn runs is what the settled record gives
/// afterwards: the same events with the same content in the same order. Only
/// the increments, which a record does not hold, are extra.
#[test]
fn live_events_are_the_events_of_the_settled_record() {
    let scenarios = [
        vec![],
        vec![native::call("a", "work")],
        vec![native::call("a", "work"), native::call("b", "deny")],
        vec![native::call("a", "end")],
        vec![native::call("a", "nothing-by-this-name")],
    ];
    for calls in scenarios {
        let input = || native::Gate(vec![Some(native::PROMPT)], vec![]);
        let settled = |frames: Vec<Value>| -> Vec<Value> {
            frames
                .into_iter()
                .filter(|f| {
                    !matches!(
                        f["event"]["type"].as_str(),
                        Some("message_update" | "tool_execution_update")
                    )
                })
                .collect()
        };
        let live = settled(native::run(calls.clone(), None, input(), true).0);
        let replayed = settled(native::run(calls.clone(), None, input(), false).0);
        assert_eq!(live, replayed, "{calls:?}");
    }
}

/// Interface 15. A call the loop refuses at once finishes before a call that
/// runs, so its end event comes first, as in Python. Each end carries its own
/// result, and the turn has exactly one terminal record, which comes last.
#[test]
fn rpc_reports_tool_completions_in_finish_order() {
    let frames = native::turn(
        vec![native::call("a", "work"), native::call("b", "deny")],
        None,
    );
    let ends = native::ended(&frames);
    let order: Vec<_> = ends.iter().map(|e| e["toolCallId"].clone()).collect();
    assert_eq!(order, [json!("b"), json!("a")], "{frames:#?}");
    assert_eq!(ends[0]["isError"], true);
    assert_eq!(
        ends[0]["result"]["content"][0]["text"],
        "Tool policy denied deny (approval_unavailable)"
    );
    assert_eq!(ends[1]["result"]["content"][0]["text"], "ran a");
    let terminal: Vec<_> = frames
        .iter()
        .enumerate()
        .filter(|(_, f)| f.get("result").is_some() || f.get("error").is_some())
        .map(|(i, _)| i)
        .collect();
    assert_eq!(terminal, [frames.len() - 1]);
    assert_eq!(frames.last().unwrap()["result"]["stopReason"], "stop");
}

/// Two calls that both run report their ends as they finish.
#[test]
fn rpc_reports_running_tools_as_they_finish() {
    let frames = native::turn(
        vec![native::call("s", "slow"), native::call("f", "work")],
        None,
    );
    let order: Vec<_> = native::ended(&frames)
        .iter()
        .map(|e| e["toolCallId"].clone())
        .collect();
    assert_eq!(order, [json!("f"), json!("s")], "{frames:#?}");
    // The results still follow the calls, as in Python.
    let results: Vec<_> = frames
        .iter()
        .map(|f| &f["event"])
        .filter(|e| e["type"] == "message_end" && e["message"]["role"] == "toolResult")
        .map(|e| e["message"]["toolCallId"].clone())
        .collect();
    assert_eq!(results, [json!("s"), json!("f")]);
}

/// Interface 16. Call IDs are identifiers, not values: they reach the
/// client exactly as the model sent them, even where the text projection
/// would mask part of them, so two calls stay distinct and each result names
/// its call. The tool's text, which echoes the ID, leaves as the tool wrote it.
#[test]
fn rpc_keeps_call_ids_exact_and_distinct() {
    let ids = [
        json!("functions.get_token:0"),
        json!("functions.get_token:1"),
    ];
    let frames = native::turn(
        vec![
            native::call("functions.get_token:0", "work"),
            native::call("functions.get_token:1", "work"),
        ],
        None,
    );
    let message = frames
        .iter()
        .map(|f| &f["event"])
        .find(|e| e["type"] == "message_end" && e["message"]["role"] == "assistant")
        .unwrap();
    let sent: Vec<_> = message["message"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["id"].clone())
        .collect();
    assert_eq!(sent, ids);
    let results: Vec<_> = frames
        .iter()
        .map(|f| &f["event"])
        .filter(|e| e["type"] == "message_end" && e["message"]["role"] == "toolResult")
        .map(|e| {
            (
                e["message"]["toolCallId"].clone(),
                e["message"]["content"][0]["text"].clone(),
            )
        })
        .collect();
    assert_eq!(
        results,
        [
            (ids[0].clone(), json!("ran functions.get_token:0")),
            (ids[1].clone(), json!("ran functions.get_token:1")),
        ]
    );
    for kind in ["tool_execution_start", "tool_execution_end"] {
        let mut seen: Vec<_> = frames
            .iter()
            .map(|f| &f["event"])
            .filter(|e| e["type"] == kind)
            .map(|e| e["toolCallId"].clone())
            .collect();
        seen.sort_by_key(Value::to_string);
        assert_eq!(seen, ids, "{kind}");
    }
    // The JSON transport spells keys for the wire and leaves out the fields
    // the reference leaves out by name (`automation.py:17-29`, `:184-186`).
    // Every other field and every value leaves as it was called.
    assert_eq!(
        machine(json!({"role":"assistant","content":[{"type":"toolCall",
            "id":"functions.get_token:0","arguments":{"api_key":"x","note":"token: abc",
            "tool_call_id":"token=abc","inner":{"type":"toolCall","id":"token=abc"}}}]})),
        json!({"role":"assistant","content":[{"type":"toolCall",
            "id":"functions.get_token:0","arguments":{"note":"token: abc",
            "toolCallId":"token=abc","inner":{"type":"toolCall","id":"token=abc"}}}]})
    );
    assert_eq!(
        machine(json!({"role":"toolResult","tool_call_id":"a:token=1"})),
        json!({"role":"toolResult","toolCallId":"a:token=1"})
    );
}

/// A call ID pairs a call with its result. It is shown as the provider gave
/// it, whatever it looks like (WP-R1).
#[test]
fn call_ids_are_shown_exactly_whatever_they_look_like() {
    let frames = native::turn(
        vec![
            native::call("call:token=ghp_keyvalue", "work"),
            native::call("sk-abcdefghijklmnop", "work"),
        ],
        None,
    );
    // Both run at once, so either may end first.
    let mut ids: Vec<_> = native::ended(&frames)
        .iter()
        .map(|e| e["toolCallId"].clone())
        .collect();
    ids.sort_by_key(Value::to_string);
    assert_eq!(
        ids,
        [
            json!("call:token=ghp_keyvalue"),
            json!("sk-abcdefghijklmnop")
        ],
        "{frames:#?}"
    );
}

/// A tool stopped by an abort while it runs reports reason `aborted`, as
/// Python's ToolExecutionAborted does.
#[test]
fn a_tool_stopped_by_abort_reports_aborted() {
    let abort = r#"{"id":"a","method":"abort"}"#;
    let frames = native::requests(
        vec![native::call("w", "wait")],
        None,
        native::Gate(vec![Some(native::PROMPT), None, Some(abort)], vec![]),
    );
    let ends = native::ended(&frames);
    assert_eq!(ends.len(), 1, "{frames:#?}");
    assert_eq!(
        (ends[0]["reasonCode"].clone(), ends[0]["isError"].clone()),
        (json!("aborted"), json!(true))
    );
    let last = frames.iter().rev().find(|f| f["id"] == "t").unwrap();
    assert_eq!(last["result"]["stopReason"], "aborted");
}

/// The tool lookup comes first, as in Python: an unknown tool with bad
/// arguments is reported as unknown_tool.
#[test]
fn an_unknown_tool_is_reported_before_its_arguments() {
    let bad = json!({"type":"toolCall","id":"e","name":"missing","arguments":"x"});
    let frames = native::turn(vec![bad], Some(&["work"]));
    let ends = native::ended(&frames);
    assert_eq!(ends[0]["reasonCode"], "unknown_tool", "{ends:?}");
    assert_eq!(
        ends[0]["result"]["content"][0]["text"],
        "Tool missing not found. Available tools: work"
    );
}

/// Interface 17. Tool results carry Python's reasonCode, details and
/// terminate. The loop's own refusals have empty details; a tool's success
/// has none, and terminate is set only when the tool asked for it.
#[test]
fn rpc_tool_results_carry_reason_details_and_terminate() {
    let offered = ["work", "deny", "end"];
    let frames = native::turn(
        vec![
            native::call("a", "work"),
            native::call("b", "deny"),
            native::call("c", "missing"),
            native::call("d", "end"),
        ],
        Some(&offered),
    );
    let mut ends = native::ended(&frames);
    ends.sort_by_key(|e| e["toolCallId"].to_string());
    let summary: Vec<_> = ends
        .iter()
        .map(|e| {
            json!([
                e["toolCallId"],
                e["reasonCode"],
                e["result"]["details"],
                e["result"]["terminate"],
                e["result"]["addedToolNames"],
                e["isError"]
            ])
        })
        .collect();
    assert_eq!(
        summary,
        [
            json!(["a", null, null, null, null, false]),
            json!(["b", "before_hook_block", {}, null, null, true]),
            json!(["c", "unknown_tool", {}, null, null, true]),
            json!(["d", null, null, true, null, false]),
        ]
    );
    for e in &ends {
        for key in ["reasonCode"] {
            assert!(e.get(key).is_some(), "{key} missing in {e}");
        }
        for key in ["details", "terminate", "addedToolNames"] {
            assert!(e["result"].get(key).is_some(), "{key} missing in {e}");
        }
    }
    // The tool result messages carry the same details, as Python's do.
    let details: Vec<_> = frames
        .iter()
        .map(|f| &f["event"])
        .filter(|e| e["type"] == "message_end" && e["message"]["role"] == "toolResult")
        .map(|e| {
            json!([
                e["message"]["toolCallId"],
                e["message"]["details"],
                e["message"].get("addedToolNames").is_some()
            ])
        })
        .collect();
    assert_eq!(
        details,
        [
            json!(["a", null, true]),
            json!(["b", {}, true]),
            json!(["c", {}, true]),
            json!(["d", null, true]),
        ]
    );
}

#[cfg(unix)]
#[test]
fn rpc_distinguishes_invalid_authorization_inputs_from_policy_blocks() {
    use waing_host::policy::{Effect, LocalTools, Mode, Policy};
    let root = tempfile::tempdir().unwrap();
    for live in [true, false] {
        let local = LocalTools::new(root.path(), Policy::new(Mode::Enforce, [Effect::Read])).unwrap();
        let duplicate = native::call("spent", "ls");
        // Spend the ID inside the RPC session so the grant belongs to that session.
        let invalid = native::call(&"x".repeat(513), "ls");
        let mut blocked = native::call("blocked", "write");
        blocked["arguments"] = json!({"path":"never","content":"not written"});
        let (frames, _) = native::run_with(
            vec![duplicate.clone(), duplicate, invalid, blocked], None,
            native::Gate(vec![Some(native::PROMPT)], vec![]), live, None, &local,
        );
        let ends = native::ended(&frames);
        assert_eq!(ends.len(), 4, "{frames:#?}");
        assert_eq!(ends[0]["isError"], false);
        let ends = &ends[1..];
        let reasons: Vec<_> = ends.iter().map(|e| &e["reasonCode"]).collect();
        assert_eq!(reasons, ["invalid_arguments", "invalid_arguments", "before_hook_block"]);
        assert_eq!(ends[0]["result"]["content"][0]["text"], "Duplicate tool call");
        assert_eq!(ends[1]["result"]["content"][0]["text"], "Invalid call ID");
        assert!(!root.path().join("never").exists());
    }
}

#[test]
fn rpc_execution_reason_follows_the_tool_outcome_during_cancellation() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use waing_host::{r#loop::{ToolExecution, ToolResult}, runtime::Tools};
    struct Race(bool);
    impl Tools for Race {
        fn authorize(&self, _: &Value) -> Result<(), String> { Ok(()) }
        fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult { unreachable!() }
        fn execute_typed(&self, _: &Value, execution: &ToolExecution<'_>, _: &mut dyn FnMut(&str)) -> ToolResult {
            let failure = ToolResult::Error("Operation aborted".into());
            execution.signal.store(true, Ordering::SeqCst);
            if self.0 {
                execution.mark_aborted();
            }
            failure
        }
    }
    for live in [true, false] {
        for stopped in [true, false] {
            let (frames, _) = native::run_with(
                vec![native::call("r", "race")], None,
                native::Gate(vec![Some(native::PROMPT)], vec![]), live, None, &Race(stopped),
            );
            let ends = native::ended(&frames);
            assert_eq!(ends.len(), 1, "{frames:#?}");
            assert_eq!(ends[0]["isError"], true);
            assert_eq!(ends[0]["reasonCode"], json!(stopped.then_some("aborted")));
        }
    }
}
