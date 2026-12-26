//! Python reference: AgentSession with a transient failure then faux
//! text_response_events("Recovered") (four characters per delta).
use super::*;
use crate::contracts::{Config, Message, Owner, SessionId, SessionKey, SessionSpec};
use crate::r#loop::{Response, StreamEvent, ToolResult};
use crate::runtime::{Call, Driver, Model, Tools};
use std::sync::atomic::AtomicUsize;

#[derive(Default)]
struct Provider {
    attempted: AtomicBool,
    retry_seen: AtomicBool,
    updates: AtomicUsize,
    live: bool,
}

impl Tools for Provider {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        unreachable!()
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        unreachable!()
    }
}

impl Model for Provider {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        unreachable!()
    }

    fn stream(&self, call: Call<'_>) -> Response {
        if !self.attempted.swap(true, SeqCst) {
            return Response {
                message: serde_json::from_value(json!({"role":"assistant","content":[],
                    "stop_reason":"error","error_message":"network_error"}))
                .unwrap(),
                events: vec!["error"],
            };
        }
        assert_eq!(self.retry_seen.load(SeqCst), self.live);
        let mut message: Message =
            serde_json::from_value(json!({"role":"assistant","stop_reason":"stop",
            "content":[{"type":"text","text":""}]}))
            .unwrap();
        (call.event)(StreamEvent {
            kind: "start",
            fields: None,
            partial: Some(&message),
        });
        for (kind, text, fields) in [
            ("text_start", "", json!({"content_index":0})),
            (
                "text_delta",
                "Reco",
                json!({"content_index":0,"delta":"Reco"}),
            ),
            (
                "text_delta",
                "Recovere",
                json!({"content_index":0,"delta":"vere"}),
            ),
            (
                "text_delta",
                "Recovered",
                json!({"content_index":0,"delta":"d"}),
            ),
            (
                "text_end",
                "Recovered",
                json!({"content_index":0,"content":"Recovered"}),
            ),
        ] {
            message.fields["content"][0]["text"] = json!(text);
            (call.event)(StreamEvent {
                kind,
                fields: Some(fields),
                partial: Some(&message),
            });
        }
        assert_eq!(self.updates.load(SeqCst), if self.live { 5 } else { 0 });
        Response {
            message,
            events: vec!["done"],
        }
    }
}

// Drive the reader's dispatch at exact flush boundaries without sleeps.
struct Wire<'a, S> {
    app: &'a S,
    run: &'a Run,
    provider: &'a Provider,
    bytes: Vec<u8>,
    frames: Vec<Value>,
    states: Vec<(String, bool, usize)>,
    next: Option<Arc<Cancellation>>,
}
impl<S: Session> Write for Wire<'_, S> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.bytes.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        let frame: Value = serde_json::from_slice(&self.bytes)?;
        self.bytes.clear();
        let request = json!({"id":2,"method":"continue"});
        let Ok(Action::Result(Control::State { busy, message_count, .. })) =
            dispatch(self.app, &json!({"id":"sample","method":"get_state"}), self.run)
        else {
            panic!("get_state must remain available at every flush");
        };
        self.states.push((frame["event"]["type"].as_str().unwrap_or("reply").to_owned(),
            busy, message_count));
        if let Some(event) = frame.get("event") {
            if event["type"] == "auto_retry_start" {
                self.provider.retry_seen.store(true, SeqCst);
                for method in ["prompt","continue","set_model","set_thinking","compact","close"] {
                    let change = json!({"id":"rejected","method":method,"params":{"invalid":true}});
                    assert!(matches!(dispatch(self.app, &change, self.run),
                        Err(Fault {code:"busy_session", ..})), "{method}");
                }
            }
            if event["type"] == "message_update" {
                self.provider.updates.fetch_add(1, SeqCst);
            }
            assert!(matches!(
                dispatch(self.app, &request, self.run),
                Err(Fault {
                    code: "busy_session",
                    ..
                })
            ));
        } else {
            assert_eq!(frame["result"]["text"], "Recovered");
            let Ok(Action::Start(_, token)) = dispatch(self.app, &request, self.run) else {
                panic!("terminal reply must release the turn")
            };
            self.next = Some(token);
        }
        self.frames.push(frame);
        Ok(())
    }
}

fn run_turn(live: bool) -> (Vec<Value>, Vec<(String, bool, usize)>) {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "test".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let (handle, epoch) = owner
        .session_with_epoch(SessionSpec::Create(SessionKey {
            id: SessionId::new("demo").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let provider = Provider {
        live,
        ..Default::default()
    };
    let mut driver = Driver::new(&provider, &provider);
    driver.max_retries = 2;
    driver.retry_delay_ms = 1;
    let state = SessionState {
        session_id: "demo".into(),
        cwd: "/fixture".into(),
        provider: "local".into(),
        model: "echo".into(),
        thinking: "off".into(),
        count: 0,
    };
    let app = if live {
        NativeSession::observed(state, &handle, |request, started, observer| {
            driver.run_observed(&handle, epoch, request, None, started, observer)
        })
    } else {
        NativeSession::notifying(state, &handle, |request, started| {
            driver.run_notifying(&handle, epoch, request, None, started)
        })
    }
    .with_retries(2, 1);
    let run = Run::default();
    let out = Output(Mutex::new((
        Wire {
            app: &app,
            run: &run,
            provider: &provider,
            bytes: vec![],
            frames: vec![],
            states: vec![],
            next: None,
        },
        Ok(()),
    )));
    let Ok(Action::Start(turn, token)) = dispatch(
        &app,
        &json!({"id":1,"method":"prompt","params":{"text":"Test"}}),
        &run,
    ) else {
        panic!()
    };
    worker(&app, turn, token, json!(1), &run.active, &out);
    let (wire, result) = out.0.into_inner().unwrap();
    result.unwrap();
    assert!(
        matches!(
            dispatch(&app, &json!({"id":3,"method":"close"}), &run),
            Err(Fault {
                code: "busy_session",
                ..
            })
        ),
        "previous worker lost the successor"
    );
    assert!(matches!(
        dispatch(&app, &json!({"id":4,"method":"abort"}), &run),
        Ok(Action::Result(Control::Abort { aborted: true }))
    ));
    assert!(wire.next.unwrap().cancelled());
    (wire.frames, wire.states)
}

#[test]
fn busy_state_counts_completed_messages_at_each_retry_and_flush_boundary() {
    // Agent._process_event appends before notifying observers. _prepare_retry
    // emits the notice before removing the failed answer from the context.
    for live in [true, false] {
        let (_, states) = run_turn(live);
        let mut expected = vec![
            ("agent_start", true, 0), ("turn_start", true, 0),
            ("message_start", true, 0), ("message_end", true, 1),
            ("message_start", true, 1), ("message_end", true, 2),
            ("turn_end", true, 2), ("agent_end", true, 2),
            ("auto_retry_start", true, 2),
            ("agent_start", true, 1), ("turn_start", true, 1),
            ("message_start", true, 1),
        ];
        if live {
            expected.extend([("message_update", true, 1); 5]);
        }
        expected.extend([
            ("message_end", true, 2), ("turn_end", true, 2), ("agent_end", true, 2),
            ("auto_retry_end", true, 2), ("agent_settled", true, 2), ("reply", false, 2),
        ]);
        let observed = states.iter().map(|(kind,busy,n)|(kind.as_str(), *busy, *n)).collect::<Vec<_>>();
        assert_eq!(observed, expected, "live={live}");
    }
}

#[test]
fn retry_context_counts_one_recovery_message_and_discards_unsettled_progress() {
    let state = Mutex::new(SessionState {
        session_id:"demo".into(), cwd:"/fixture".into(), provider:"local".into(),
        model:"echo".into(), thinking:"off".into(), count:4,
    });
    let count = || state.lock().unwrap().count;
    {
        let mut turn = MessageCount::new(&state).unwrap();
        let end = json!({"type":"message_end","message":{"role":"assistant","stop_reason":"error"}});
        let retry = json!({"type":"auto_retry_start","errorMessage":"malformed streamed tool-call arguments"});
        turn.publish(end.clone(), &mut |_|assert_eq!(count(),5));
        turn.publish(retry.clone(), &mut |_|assert_eq!(count(),5));
        assert_eq!(count(),5);
        turn.publish(end, &mut |_|assert_eq!(count(),6));
        turn.publish(retry, &mut |_|assert_eq!(count(),6));
        assert_eq!(count(),5);
        // A submission that fails before settlement cannot change the base
        // seen by a later request.
    }
    assert_eq!(count(),4);
}

#[test]
fn compacted_state_counts_summary_and_retained_tail_before_the_next_answer() {
    let state = Mutex::new(SessionState {
        session_id:"demo".into(), cwd:"/fixture".into(), provider:"local".into(),
        model:"echo".into(), thinking:"off".into(), count:7,
    });
    {
        let mut interrupted = MessageCount::new(&state).unwrap();
        interrupted.publish(json!({"type":"agent_start"}), &mut |_|{});
        MessageCount::compacted(&state,7,6);
        assert_eq!(state.lock().unwrap().count,2);
    }
    assert_eq!(state.lock().unwrap().count,7);
    let mut turn = MessageCount::new(&state).unwrap();
    turn.publish(json!({"type":"message_end","message":{"role":"user"}}), &mut |_|{});
    MessageCount::compacted(&state,8,6);
    assert_eq!(state.lock().unwrap().count,3);
    turn.publish(json!({"type":"message_end","message":{"role":"assistant"}}),
        &mut |_|assert_eq!(state.lock().unwrap().count,4));
    turn.commit(2);
    assert_eq!(state.lock().unwrap().count,4);
}

#[test]
fn retry_stream_and_replay_preserve_the_next_rpc_owner() {
    let (live, _) = run_turn(true);
    let (settled, _) = run_turn(false);
    let kinds = |frames: &[Value]| {
        frames
            .iter()
            .map(|f| f["event"]["type"].as_str().unwrap_or("reply").to_owned())
            .collect::<Vec<_>>()
    };
    let expected = [
        "agent_start",
        "turn_start",
        "message_start",
        "message_end",
        "message_start",
        "message_end",
        "turn_end",
        "agent_end",
        "auto_retry_start",
        "agent_start",
        "turn_start",
        "message_start",
        "message_update",
        "message_update",
        "message_update",
        "message_update",
        "message_update",
        "message_end",
        "turn_end",
        "agent_end",
        "auto_retry_end",
        "agent_settled",
        "reply",
    ];
    assert_eq!(kinds(&live), expected);
    assert_eq!(
        kinds(&settled),
        expected
            .into_iter()
            .filter(|k| *k != "message_update")
            .collect::<Vec<_>>()
    );
    for (frame, kind) in live[12..17].iter().zip([
        "text_start",
        "text_delta",
        "text_delta",
        "text_delta",
        "text_end",
    ]) {
        assert_eq!(frame["event"]["assistantMessageEvent"]["type"], kind);
    }
    for (frame, text) in live[12..17]
        .iter()
        .zip(["", "Reco", "Recovere", "Recovered", "Recovered"])
    {
        let e = &frame["event"];
        assert_eq!(e["message"]["content"][0]["text"], text);
        assert_eq!(e["assistantMessageEvent"]["partial"], e["message"]);
    }
    for frames in [&live, &settled] {
        assert_eq!(
            frames[8]["event"],
            json!({"type":"auto_retry_start","attempt":1,"maxAttempts":2,"delayMs":1,"errorMessage":"network_error"})
        );
        assert_eq!(frames[frames.len() - 3]["event"]["success"], true);
    }
}
