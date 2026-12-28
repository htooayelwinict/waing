#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! Raw interactive sessions on a private pseudo-terminal.
#[path = "parity_interface_support/mod.rs"]
mod support;
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering::SeqCst},
    mpsc,
};
use std::time::{Duration, Instant};
use support::*;
use waing_host::{
    automation::{NativeSession, Observer, SessionState},
    contracts::{
        Config, Handle, Message, OperationId, OperationState, Owner, Receipt, SessionId,
        SessionKey, SessionSpec, TurnRequest,
    },
    r#loop::{Response, ToolResult},
    runtime::{Driver, FinalInboxRead, Inbox, Model, Tools},
};

#[test]
fn keys_edit_a_multiline_draft_before_submission() {
    let end = session(|p, _, _, _| {
        // Shift+Enter, Up, Home and word deletion act before Enter.
        p.press("ab\x1b[13;2ucd extra\x17\x1b[A\x1b[HX\r");
        p.expect("<Xab");
        p.press("/exit\r");
    });
    assert_eq!(end.app.prompts(), ["Xab\ncd"]);
    assert_eq!(end.code.unwrap(), 0);
}

#[test]
fn exit_restores_the_terminal() {
    let end = session(|p, _, _, _| p.press("/exit\r"));
    assert_eq!(end.code.unwrap(), 0);
    assert!(end.restored);
    assert!(end.tail.ends_with("\x1b[?2004l\x1b[?25h"), "{:?}", end.tail);
    assert_eq!(
        *end.app.log.lock().unwrap(),
        ["interactive true", "dispose"]
    );
}

#[test]
fn a_paste_is_one_prompt() {
    let end = session(|p, _, _, _| {
        p.press("\x1b[200~one\n/exit\ntwo\x1b[201~");
        p.press("\r");
        p.expect("<one");
        p.press("/exit\r");
    });
    assert_eq!(end.app.prompts(), ["one\n/exit\ntwo"]);
}

#[test]
fn controls_in_a_draft_never_reach_the_terminal() {
    session(|p, _, _, _| {
        p.press("\x1b[200~x\x1b]52;c;QQ==\x07\x1b[2J\u{9b}2Jy\x1b[201~");
        let drawn = p.expect("y\x1b[7m");
        for control in ["\x1b]52", "\x1b[2J", "\u{9b}"] {
            assert!(!drawn.contains(control), "{drawn:?}");
        }
        p.press("\x15/exit\r");
    });
}

#[test]
fn a_slow_owner_call_leaves_the_turn_interruptible() {
    let (mut app, _release) = App::new();
    app.lookup = Some(|app| {
        // Answer only once the turn has been cancelled from the keyboard.
        let until = Instant::now() + Duration::from_secs(5);
        while !app.log.lock().unwrap().contains(&"cancelled".into()) {
            if Instant::now() > until {
                return Err(waing_host::automation::SessionError);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(vec!["Atlas".into()])
    });
    attend(app, |p, _, _| {
        p.press("hold\r");
        p.expect("Working");
        p.press("/bots\r");
        std::thread::sleep(Duration::from_millis(50));
        p.press("\x1b");
        p.expect("> List");
        p.settle();
        p.press("\x1b");
        p.expect("Operation aborted");
        p.press("/exit\r");
    });
}

#[test]
fn a_pasted_interrupt_cannot_end_the_paste() {
    // A line discipline that handles Ctrl-C would drop the start marker, and
    // the rest of the clipboard would run as typed commands.
    let end = session(|p, _, _, _| {
        p.press("\x1b[200~hello\x03\r!touch x\rrun this\r\x1b[201~");
        p.expect("run this");
        p.press("\r");
        p.expect("<hello");
        p.press("/exit\r");
    });
    assert_eq!(end.app.prompts(), ["hello\x03\n!touch x\nrun this"]);
}

/// Send the pieces with a pause between them, then press Enter once. No pasted
/// line may have been submitted before that. Stray marker characters may stay.
fn one_draft(first: &str, pause: u64, rest: &str) {
    let end = session(|p, _, _, _| {
        p.press(first);
        std::thread::sleep(Duration::from_millis(pause));
        p.press(rest);
        p.expect("two");
        p.press("\r");
        p.expect("two>");
        p.press("/exit\r");
    });
    let prompts = end.app.prompts();
    let whole = prompts.len() == 1 && prompts[0].ends_with("one\ntwo");
    assert!(whole, "{first:?}, {pause} ms, {rest:?}: {prompts:?}");
}

const PASTE: &str = "\x1b[200~one\rtwo\x1b[201~";

#[test]
fn a_paste_marker_may_arrive_in_pieces() {
    let end = PASTE.len() - 6;
    for split in (1..6).chain(end + 1..end + 6) {
        for pause in [2, 40] {
            one_draft(&PASTE[..split], pause, &PASTE[split..]);
        }
    }
}

#[test]
fn an_unfinished_sequence_does_not_hide_a_paste() {
    for prefix in [
        "\x1b", "\x1b[", "\x1b[1;", "\x1bO", "\x1b[200", "\x1b[M", "\x1b]0;", "\x1bP", "\x1b_",
    ] {
        for pause in [0, 40] {
            one_draft(prefix, pause, PASTE);
        }
    }
}

#[test]
fn timeouts_never_hide_a_paste_marker() {
    // Every way to time out between the bytes of the marker.
    for timeouts in 0..32 {
        let mut input = waing_host::terminal::Input::default();
        let mut events = vec![];
        for (i, byte) in PASTE.bytes().enumerate() {
            events.extend(input.feed(&[byte]));
            if i < 5 && timeouts >> i & 1 == 1 {
                events.extend(input.timeout());
            }
        }
        let pasted = waing_host::terminal::Event::Paste("one\rtwo".into());
        assert_eq!(events.last(), Some(&pasted), "{timeouts:05b}");
    }
}

#[test]
fn input_during_a_turn_is_sent_once() {
    let (mut app, release) = App::new();
    app.owner = Some(Unsure::default());
    let end = attend(app, |p, _, _| {
        p.press("hold\r");
        p.expect("Working");
        p.press("later\r");
        p.expect("> later");
        release.send(()).unwrap();
        p.expect("released");
        std::thread::sleep(Duration::from_millis(100));
        p.press("/exit\r");
    });
    let owner = end.app.owner.as_ref().unwrap().0.lock().unwrap();
    let steered = owner.iter().filter(|a| a.contains("later")).count();
    let prompted = end.app.prompts().iter().filter(|p| *p == "later").count();
    assert_eq!(steered + prompted, 1, "{owner:?}");
}

#[test]
fn keys_typed_before_a_panel_appears_do_not_answer_it() {
    // Each early input would confirm if it reached the panel: only the
    // input drain keeps it out.
    let paste = format!("\x1b[200~{}\x1b[201~", "x".repeat(6000));
    let erase = "\x7f".repeat(6000);
    for early in [
        "1\r".to_owned(),
        "\x1b[200~1\x1b[201~\r".to_owned(),
        format!("{paste}{erase}1\r"),
    ] {
        let (mut app, _release) = App::new();
        app.owner = Some(Unsure::default());
        let end = attend(app, |p, _, _| {
            p.press(&format!("/remove example\r{early}"));
            p.expect("Remove example?");
            p.settle();
            p.press("\x1b");
            p.expect("waing> ");
            p.press("/remove other\r");
            p.expect("Remove other?");
            p.settle();
            p.press("1\r");
            p.expect("unavailable");
            p.press("/exit\r");
        });
        let owner = end.app.owner.as_ref().unwrap().0.lock().unwrap();
        assert_eq!(owner.len(), 1, "{owner:?}");
        assert!(owner[0].contains("other"), "{owner:?}");
    }
}

/// UI-19 and RC-15: a confirmation takes no answer from Enter alone, as in
/// Python, where a blank entry means No. The person types the number.
#[test]
fn enter_alone_does_not_confirm() {
    let (mut app, _release) = App::new();
    app.owner = Some(Unsure::default());
    let end = attend(app, |p, _, _| {
        p.press("/remove example\r");
        p.expect("Remove example?");
        p.settle();
        p.press("\r");
        p.expect("Package remove cancelled.");
        p.press("/remove other\r");
        p.expect("Remove other?");
        p.settle();
        p.press("\x1b[A\r");
        p.expect("waing> ");
        p.press("/remove third\r");
        p.expect("Remove third?");
        p.settle();
        p.press("1\r");
        p.expect("unavailable");
        p.press("/exit\r");
    });
    let owner = end.app.owner.as_ref().unwrap().0.lock().unwrap();
    assert_eq!(owner.len(), 1, "{owner:?}");
    assert!(owner[0].contains("third"), "{owner:?}");
}

#[test]
fn steady_input_never_answers_a_panel() {
    let (mut app, _release) = App::new();
    app.owner = Some(Unsure::default());
    let end = attend(app, |p, _, slave| {
        // Start a bracketed paste in the same write as the command. The
        // terminal cannot be quiet while this input is incomplete, however
        // long the producer is descheduled after seeing the question.
        p.press("/remove example\r\x1b[200~");
        p.expect("Remove example?");
        p.press("1");
        // Cross the quiet interval on purpose. The redraw acknowledges
        // that the consumer is still handling input with the paste open.
        p.settle();
        resize(slave, 24, 79);
        p.expect("Remove example?");
        // A complete, valid confirmation if the drain is missing.
        p.press("\x1b[201~\r");
        // A resize forces a fresh frame without sending another key.
        // The reader may already be drawing the first frame. Two distinct
        // redraws bracket a call to device.wait, so the terminator has
        // been read before we start counting quiet time.
        let redraw = |p: &mut Person, cols| {
            resize(slave, 24, cols);
            p.expect("\x1b[2J")
        };
        redraw(p, 78);
        redraw(p, 77);
        p.settle();
        // Cross another quiet check before Escape. If the confirmation
        // ran, the editor is already back. Exit cleanly in either case
        // so the owner log below catches the unwanted dispatch.
        redraw(p, 76);
        if !redraw(p, 75).contains("waing> ") {
            p.press("\x1b");
            p.expect("waing> ");
        }
        p.press("/exit\r");
    });
    assert_eq!(end.code.unwrap(), 0);
    assert!(end.restored);
    let owner = end.app.owner.as_ref().unwrap().0.lock().unwrap();
    assert!(owner.is_empty(), "{owner:?}");
}

#[test]
fn a_hangup_cancels_a_turn_that_the_owner_waits_for() {
    let (mut app, _release) = App::new();
    app.lookup = Some(|app| {
        let until = Instant::now() + Duration::from_secs(4);
        while !app.log.lock().unwrap().contains(&"cancelled".into()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(vec![])
    });
    let (master, slave) = pair();
    let mut p = Person::new(master);
    std::thread::scope(|s| {
        let worker = s.spawn(|| waing_host::automation::run_terminal(&app, &slave));
        p.press("hold\r");
        p.expect("Working");
        p.press("/bots\r");
        std::thread::sleep(Duration::from_millis(100));
        drop(p);
        let begun = Instant::now();
        assert_eq!(worker.join().unwrap().unwrap(), 0);
        assert!(begun.elapsed() < Duration::from_secs(2));
    });
}

#[test]
fn a_slow_owner_call_says_so() {
    let (mut app, _release) = App::new();
    app.lookup = Some(|_| {
        std::thread::sleep(Duration::from_millis(200));
        Ok(vec![])
    });
    attend(app, |p, _, _| {
        p.press("/bots\r");
        p.expect("Waiting");
        p.expect("> List");
        p.settle();
        p.press("\x1b");
        p.expect("waing> ");
        p.press("/exit\r");
    });
}

#[test]
fn escape_aborts_the_turn_and_keeps_the_session() {
    let end = session(|p, _, _, _| {
        p.press("hold\r");
        p.expect("Working");
        p.press("\x1b");
        p.expect("Operation aborted");
        p.press("next\r");
        p.expect("<next>");
        p.press("/exit\r");
    });
    assert_eq!(end.app.prompts(), ["hold", "next"]);
    assert!(end.app.log.lock().unwrap().contains(&"cancelled".into()));
}

#[test]
fn a_failed_or_panicking_turn_accepts_a_retry() {
    for broken in ["fail", "panic"] {
        let end = session(|p, _, _, _| {
            p.press(&format!("{broken}\r"));
            let output = p.expect("Turn failed");
            // The panic message went to the same screen, so it is painted afresh.
            assert_eq!(output.contains("\x1b[2J"), broken == "panic");
            p.press("again\r");
            p.expect("<again>");
            p.press("/exit\r");
        });
        assert_eq!(end.app.prompts(), [broken, "again"]);
        assert!(end.restored);
    }
}

#[test]
fn a_draft_survives_the_end_of_a_turn() {
    let end = session(|p, _, release, _| {
        p.press("hold\r");
        p.expect("Working");
        p.press("dra");
        p.expect("dra");
        release.send(()).unwrap();
        p.expect("released");
        p.press("ft\r");
        p.expect("<draft>");
        p.press("/exit\r");
    });
    assert_eq!(end.app.prompts(), ["hold", "draft"]);
}

#[test]
fn input_during_a_turn_runs_next() {
    let end = session(|p, app, release, _| {
        p.press("hold\r");
        p.expect("Working");
        p.press("later\r");
        p.expect("Queued input for the next turn");
        assert_eq!(app.prompts(), ["hold"]);
        release.send(()).unwrap();
        p.expect("<later>");
        p.press("/exit\r");
    });
    assert_eq!(end.app.prompts(), ["hold", "later"]);
}

#[test]
fn exit_during_a_turn_cancels_it() {
    let end = session(|p, _, _, _| {
        p.press("hold\r");
        p.expect("Working");
        p.press("/exit\r");
    });
    assert_eq!(end.code.unwrap(), 0);
    assert!(end.restored);
    assert!(end.app.log.lock().unwrap().contains(&"cancelled".into()));
}

#[test]
fn retry_progress_and_failure_are_shown() {
    session(|p, _, release, _| {
        p.press("retry\r");
        p.expect("Retrying (1/3) in 2s");
        release.send(()).unwrap();
        p.expect("Retry failed after 1 attempts: 503");
        p.press("/exit\r");
    });
}

#[test]
fn panels_use_arrows_enter_and_escape() {
    let end = session(|p, _, _, _| {
        p.press("/bots\r");
        p.expect("> List");
        p.settle();
        p.press("\x1b[B");
        p.expect("> Settings");
        p.press("\x1b[A\r");
        p.expect("Atlas");
        p.settle();
        // Escape and text in one read would be an Alt chord.
        p.press("\x1b");
        p.expect("waing> ");
        p.press("hi\r");
        p.expect("<hi>");
        p.press("/exit\r");
    });
    assert_eq!(end.app.prompts(), ["hi"]);
}

#[test]
fn a_resize_repaints_at_the_new_width() {
    session(|p, _, _, slave| {
        p.press("abcdefghijkl");
        p.expect("l");
        resize(slave, 6, 12);
        // The seven-cell prompt leaves five cells on the first row.
        let drawn = p.expect("fghijkl");
        assert!(drawn.contains("waing> abcde"));
        assert!(drawn.contains("\r\nfghijkl"));
        p.press("\x15/exit\r");
    });
}

#[test]
fn a_resumed_session_shows_its_history() {
    let (app, _release) = App::new();
    let (master, slave) = pair();
    let p = Person::new(master);
    std::thread::scope(|s| {
        let mut p = p;
        let worker = s.spawn(|| waing_host::automation::run_terminal(&app, &slave));
        let shown = p.expect("waing> ");
        assert!(shown.contains("> before"), "{shown:?}");
        assert!(shown.contains("earlier answer"), "{shown:?}");
        p.press("/exit\r");
        p.finish(|| worker.is_finished());
        assert_eq!(worker.join().unwrap().unwrap(), 0);
    });
}

#[test]
fn suspend_and_quit_keys_cannot_leave_the_terminal_raw() {
    // Left to the line discipline, each would signal the process and drop input.
    let end = session(|p, _, _, _| {
        p.press("a\x1ab\x1cc\r");
        p.expect("<abc>");
        p.press("/exit\r");
    });
    assert_eq!(end.app.prompts(), ["abc"]);
}

#[test]
fn a_long_panel_keeps_its_selection_visible() {
    session(|p, _, _, slave| {
        resize(slave, 3, 40);
        p.press("/bots\r");
        p.expect("> List");
        p.settle();
        p.press("\x1b[B\x1b[B");
        p.expect("> Back");
        p.press("\x1b[A\x1b[A");
        p.expect("> List");
        p.press("\x1b");
        p.expect("waing> ");
        p.press("/exit\r");
    });
}

#[test]
fn controls_in_replies_never_reach_the_terminal() {
    session(|p, _, _, _| {
        p.press("\x1b[200~a\x1b]0;title\x07b\x1b[201~\r");
        p.expect("<a]0;titleb>");
        p.press("/exit\r");
    });
}

#[test]
fn a_hangup_ends_the_session_and_cancels_the_turn() {
    let (app, _release) = App::new();
    let (master, slave) = pair();
    let code = std::thread::scope(|s| {
        let worker = s.spawn(|| waing_host::automation::run_terminal(&app, &slave));
        use std::io::Write;
        (&master).write_all(b"hold\r").unwrap();
        while app.prompts().is_empty() {
            assert!(!worker.is_finished());
            std::thread::yield_now();
        }
        drop(master);
        worker.join().unwrap()
    });
    assert_eq!(code.unwrap(), 0);
    assert!(app.log.lock().unwrap().contains(&"cancelled".into()));
}

#[test]
fn the_terminal_is_restored_before_a_stubborn_turn_ends() {
    session(|p, _, release, slave| {
        p.press("stubborn\r");
        p.expect("Working");
        let raw = attrs(slave);
        p.press("/exit\r");
        let until = Instant::now() + Duration::from_secs(3);
        while attrs(slave) == raw {
            assert!(Instant::now() < until, "terminal stayed raw");
            std::thread::sleep(Duration::from_millis(2));
        }
        release.send(()).unwrap();
    });
}

struct NoTools;
impl Tools for NoTools {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Err("no tools".into())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        unreachable!()
    }
}

/// "wait" holds the provider call until the engine aborts it. "flaky" always
/// fails with a retryable error. Other prompts are answered at once.
struct Provider;
impl Model for Provider {
    fn respond(&self, h: &[Message], abort: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        let text = h.last().unwrap().fields["content"].to_string();
        assert!(!text.contains("crash"), "scripted provider panic");
        if text.contains("wait") {
            let until = Instant::now() + Duration::from_secs(5);
            while !abort.load(SeqCst) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let (fields, end) = if text.contains("flaky") {
            let fields = json!({"content":[],"stop_reason":"error",
                "error_message":"503 service unavailable"});
            (fields, "error")
        } else {
            let content = json!([{"type":"text","text":"answered"}]);
            (json!({"content":content,"stop_reason":"stop"}), "done")
        };
        Response {
            message: Message {
                role: "assistant".into(),
                fields: fields.as_object().unwrap().clone(),
            },
            events: vec!["start", end],
        }
    }
}

#[test]
fn the_native_engine_aborts_and_then_answers() {
    for notifying in [true, false] {
        abort_and_answer(notifying);
    }
}

struct HeldProvider {
    entered: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl HeldProvider {
    fn wait_for_terminal(&self, timeout: &str) {
        self.entered.send(()).unwrap();
        match self
            .release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
        {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("{timeout}: Timeout"),
        }
    }
}

impl Model for HeldProvider {
    fn respond(&self, h: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        let answer = match h.last().unwrap().text().as_str() {
            "first question" => {
                self.wait_for_terminal("terminal did not release the model");
                "first answer"
            }
            "older steering" => "older answer",
            "later steering" | "後の steering" => "later answer",
            "next question" => "next answer",
            other => panic!("unexpected model input: {other}"),
        };
        Response {
            message: serde_json::from_value(json!({
                "role": "assistant",
                "stop_reason": "stop",
                "content": [{"type": "text", "text": answer}],
            }))
            .unwrap(),
            events: vec!["start", "done"],
        }
    }
}

#[derive(Clone, Copy)]
enum SteeringCut {
    Running,
    Cancel,
    BeforeFinalRead,
    FinalRead,
    ExitWithCarry,
    PromptOnly,
    LegacyObserved,
}

fn terminal_steering(cut: SteeringCut) -> Vec<Vec<String>> {
    terminal_steering_at_provider(&steering_owner(), "terminal-steering", cut, |_, _| {})
}

fn steering_owner() -> Owner {
    Owner::open(Config {
        version: (1, 0),
        principal: "test".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap()
}

fn terminal_steering_at_provider(
    owner: &Owner,
    session_id: &str,
    cut: SteeringCut,
    at_provider: impl FnOnce(&Handle, OperationId),
) -> Vec<Vec<String>> {
    let (handle, epoch) = owner
        .session_with_epoch(SessionSpec::Create(SessionKey {
            id: SessionId::new(session_id).unwrap(),
            generation: 1,
        }))
        .unwrap();
    let (entered, called) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let provider = HeldProvider {
        entered,
        release: Mutex::new(gate),
    };
    let operations = Mutex::new(Vec::new());
    let state = SessionState {
        session_id: session_id.into(),
        cwd: "/fixture".into(),
        provider: "local".into(),
        model: "echo".into(),
        thinking: "off".into(),
        count: 0,
    };
    let legacy = matches!(cut, SteeringCut::LegacyObserved);
    let execute = |request: TurnRequest,
                   started: &mut dyn FnMut(&Receipt),
                   observe: Observer<'_>,
                   inbox: Option<&Inbox>| {
        let first = {
            let mut operations = operations.lock().unwrap();
            operations.push(request.operation.clone());
            operations.len() == 1
        };
        let mut driver = Driver::new(&provider, &NoTools);
        assert_eq!(inbox.is_some(), !legacy);
        driver.inbox = inbox;
        let held_final = AtomicBool::new(false);
        let final_read = |point| {
            if first
                && matches!(
                    (cut, point),
                    (SteeringCut::BeforeFinalRead, FinalInboxRead::Before)
                        | (SteeringCut::FinalRead, FinalInboxRead::Closed)
                )
                && !held_final.swap(true, SeqCst)
            {
                provider.wait_for_terminal("terminal did not release the final inbox decision");
            }
        };
        driver.on_final_inbox_read = Some(&final_read);
        driver.run_observed(&handle, epoch, request, None, started, observe)
    };
    let app = if legacy {
        NativeSession::observed(state, &handle, |request, started, observe| {
            execute(request, started, observe, None)
        })
    } else {
        NativeSession::observed_with_inbox(state, &handle, execute)
    };
    let called = &called;
    let (held_handle, held_operations) = (&handle, &operations);
    // The script owns the only release sender. Unwinding disconnects the gate
    // before attend joins, including if the provider reaches a later wait.
    let end = attend(app, move |p, _, _| {
        p.press("first question\r");
        called.recv_timeout(Duration::from_secs(5)).unwrap();
        let first_operation = held_operations.lock().unwrap()[0].clone();
        at_provider(held_handle, first_operation);
        if matches!(cut, SteeringCut::PromptOnly) {
            release.send(()).unwrap();
            p.expect("first answer");
            p.press("/exit\r");
            return;
        }
        if matches!(cut, SteeringCut::BeforeFinalRead) {
            release.send(()).unwrap();
            called.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        p.press("older steering\r");
        if legacy {
            let output = p.expect("Queued input for the next turn");
            assert!(!output.contains("Steering accepted for the current turn"));
            release.send(()).unwrap();
            p.expect("older answer");
            p.press("/exit\r");
            return;
        }
        p.expect("Steering accepted for the current turn");
        match cut {
            SteeringCut::Cancel | SteeringCut::ExitWithCarry => {
                p.press("\x03");
                p.expect("Cancelling");
            }
            SteeringCut::FinalRead => {
                release.send(()).unwrap();
                called.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            _ => {}
        }
        if matches!(
            cut,
            SteeringCut::Cancel | SteeringCut::FinalRead | SteeringCut::ExitWithCarry
        ) {
            p.press(match cut {
                SteeringCut::FinalRead => "後の steering\r",
                _ => "later steering\r",
            });
            p.expect("Input kept for the next prompt");
            assert_eq!(held_operations.lock().unwrap().len(), 1);
            release.send(()).unwrap();
            p.expect(match cut {
                SteeringCut::Cancel | SteeringCut::ExitWithCarry => "Operation aborted",
                _ => "older answer",
            });

            if !matches!(cut, SteeringCut::ExitWithCarry) {
                p.press("next question\r");
                p.expect("later answer");
            }
        } else {
            release.send(()).unwrap();
            p.expect("older answer");
        }
        p.press("/exit\r");
    });
    assert_eq!(end.code.unwrap(), 0);
    drop(end.app);
    let operations = operations.lock().unwrap().clone();
    operations
        .into_iter()
        .map(|id| {
            let OperationState::Terminal { result, .. } = handle.lookup(id).unwrap() else {
                panic!("terminal exited before its operation settled");
            };
            let trace: Value = serde_json::from_str(&result).unwrap();
            let rows: Vec<Message> = serde_json::from_value(trace["transcript"].clone()).unwrap();
            rows.iter()
                .filter(|m| m.role == "user")
                .map(Message::text)
                .collect()
        })
        .collect()
}

#[test]
fn unwinding_with_a_held_provider_preserves_the_panic_and_settles() {
    let mut observed = None;
    let panic = catch_unwind(AssertUnwindSafe(|| {
        terminal_steering_at_provider(
            &steering_owner(),
            "unwind",
            SteeringCut::Running,
            |handle, operation| {
                observed = Some((handle.clone(), operation));
                panic!("script failed while the provider was held");
            },
        );
    }))
    .unwrap_err();
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"script failed while the provider was held")
    );

    let (handle, operation) = observed.unwrap();
    let state = handle.lookup(operation).unwrap();
    assert!(
        matches!(state, OperationState::Terminal { .. }),
        "the held operation must settle during teardown: {state:?}"
    );
}

#[test]
fn terminal_steering_is_journaled_in_the_running_operation() {
    assert_eq!(
        terminal_steering(SteeringCut::Running),
        [vec!["first question", "older steering"]]
    );
}

#[test]
fn terminal_steering_before_the_final_read_extends_the_same_operation() {
    assert_eq!(
        terminal_steering(SteeringCut::BeforeFinalRead),
        [vec!["first question", "older steering"]]
    );
}

#[test]
fn terminal_steering_rejected_before_join_follows_older_unread_text() {
    assert_eq!(
        terminal_steering(SteeringCut::Cancel),
        [
            vec!["first question"],
            vec!["next question", "older steering", "later steering"]
        ]
    );
}

#[test]
fn terminal_steering_after_the_final_read_belongs_to_the_next_prompt() {
    assert_eq!(
        terminal_steering(SteeringCut::FinalRead),
        [
            vec!["first question", "older steering"],
            vec!["next question", "後の steering"]
        ]
    );
}

#[test]
fn terminal_steering_carry_stays_with_its_original_session() {
    let owner = steering_owner();
    assert_eq!(
        terminal_steering_at_provider(&owner, "origin", SteeringCut::ExitWithCarry, |_, _| {}),
        [vec!["first question"]]
    );
    assert_eq!(
        terminal_steering_at_provider(&owner, "other", SteeringCut::PromptOnly, |_, _| {}),
        [vec!["first question"]]
    );
}

#[test]
fn terminal_steering_uses_queued_prompts_for_legacy_observed_sessions() {
    assert_eq!(
        terminal_steering(SteeringCut::LegacyObserved),
        [vec!["first question"], vec!["older steering"]]
    );
}

fn abort_and_answer(notifying: bool) {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "test".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let key = SessionKey {
        id: SessionId::new("demo").unwrap(),
        generation: 1,
    };
    let (handle, epoch) = owner.session_with_epoch(SessionSpec::Create(key)).unwrap();
    let mut driver = Driver::new(&Provider, &NoTools);
    driver.max_retries = 3;
    driver.retry_delay_ms = 60_000;
    let state = SessionState {
        session_id: "demo".into(),
        cwd: "/fixture".into(),
        provider: "local".into(),
        model: "echo".into(),
        thinking: "off".into(),
        count: 0,
    };
    let app = if notifying {
        NativeSession::notifying(state, &handle, |request, started| {
            driver.run_notifying(&handle, epoch, request, None, started)
        })
    } else {
        NativeSession::new(state, &handle, |request| {
            driver.run(&handle, epoch, request, None)
        })
    };
    let app = app.with_retries(3, 60_000);
    let end = attend(app, |p, _, _| {
        // Abort a provider call, then a retry backoff, then finish a turn.
        let mut output = String::new();
        for (prompt, shown) in [("wait", "Operation aborted"), ("flaky", "Retry cancelled")] {
            p.press(&format!("{prompt}\r"));
            output += &p.expect("Working");
            std::thread::sleep(Duration::from_millis(50));
            p.press("\x1b");
            output += &p.expect(shown);
        }
        p.press("crash\r");
        p.expect("Turn failed");
        p.press("hello\r");
        output += &p.expect("answered");
        assert!(!output.contains("Error:"), "{output:?}");
        p.press("/exit\r");
    });
    assert_eq!(end.code.unwrap(), 0);
    assert!(end.restored);
}
