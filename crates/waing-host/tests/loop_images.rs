//! Images in tool results, and the rule that keeps images from a model.
use serde_json::{Value, json};
use std::sync::{Mutex, atomic::AtomicBool};
use waing_host::{contracts::*, r#loop::*, runtime};

fn prompt(text: &str, images: Vec<String>) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new("fixture").unwrap(),
        turn: Turn::Prompt {
            text: text.into(),
            images,
        },
    }
}
fn assistant(content: Value, stop: &str) -> Message {
    let mut m: Message =
        serde_json::from_value(json!({"role":"assistant","content":content})).unwrap();
    m.fields.insert("stop_reason".into(), json!(stop));
    m
}
fn handle() -> Handle {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "local".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    owner
        .session(SessionSpec::Create(SessionKey {
            id: SessionId::new("test").unwrap(),
            generation: 1,
        }))
        .unwrap()
}
fn picture() -> Value {
    json!({"type":"image","mime_type":"image/png","data":"AAAA"})
}
fn placeholder() -> Value {
    json!({"type":"text","text":"Image reading is disabled."})
}

/// One tool call whose result is a text and a picture, then a plain answer.
#[derive(Default)]
struct Pictures {
    terminate: bool,
    image: Option<Value>,
    requests: Mutex<Vec<Vec<Message>>>,
}
impl Callbacks for Pictures {
    fn respond(&self, history: &[Message]) -> Response {
        let mut requests = self.requests.lock().unwrap();
        requests.push(history.to_vec());
        let message = if requests.len() == 1 {
            assistant(
                json!([{"type":"toolCall","name":"look","id":"call_1","arguments":{}}]),
                "toolUse",
            )
        } else {
            assistant(json!([{"type":"text","text":"done"}]), "stop")
        };
        Response {
            message,
            events: vec!["start", "done"],
        }
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Content {
            content: vec![
                json!({"type":"text","text":"a picture"}),
                self.image.clone().unwrap_or_else(picture),
            ],
            terminate: self.terminate,
        }
    }
}

// The audit's row L15; agent_loop.py:813-815 accepts image blocks in a tool
// result and :953-961 puts the content in the result message as it is.
#[test]
fn a_tool_result_keeps_its_image_block_for_the_next_model_call() {
    let callbacks = Pictures::default();
    let mut state = SessionState::new(&callbacks);
    let outcome = run_turn(&mut state, prompt("hello", vec![])).unwrap();

    let result = &outcome.messages[2];
    assert_eq!(result.role, "toolResult");
    assert_eq!(result.fields["is_error"], false);
    assert_eq!(
        result.fields["content"],
        json!([{"type":"text","text":"a picture"}, picture()])
    );
    let requests = callbacks.requests.lock().unwrap();
    assert_eq!(requests[1][2], *result);
    let end = outcome
        .events
        .iter()
        .find(|e| e.kind == "tool_execution_end")
        .unwrap();
    assert_eq!((end.reason, end.terminate), (None, false));
}
// agent_loop.py:228: a result with pictures can end the run like any other.
#[test]
fn a_result_with_an_image_can_end_the_run() {
    let callbacks = Pictures {
        terminate: true,
        ..Default::default()
    };
    let mut state = SessionState::new(&callbacks);
    let outcome = run_turn(&mut state, prompt("hello", vec![])).unwrap();
    assert_eq!(callbacks.requests.lock().unwrap().len(), 1);
    let end = outcome
        .events
        .iter()
        .find(|e| e.kind == "tool_execution_end")
        .unwrap();
    assert!(end.terminate);
}

#[test]
fn image_screening_preserves_adjacent_tool_text() {
    for image in [
        json!({"type":"image","mime_type":"text/plain","data":"AAAA"}),
        json!({"type":"image","mime_type":"image/png","data":"bad!"}),
        json!({"type":"image","mime_type":"image/png","data":"data:text/plain;base64,AAAA"}),
        json!({"type":"image","data":"data:image/png;base64,AA=A"}),
        json!({"type":"image","data":"data:image/png;base64,AB=="}),
        json!({"type":"image","data":"data:image/png;base64,A"}),
        // Without padding this decodes to one byte over the 5 MiB limit.
        json!({"type":"image","mime_type":"image/png","data":"A".repeat((5usize * 1024 * 1024).div_ceil(3) * 4)}),
    ] {
        let callbacks = Pictures { image: Some(image), ..Pictures::default() };
        let mut state = SessionState::new(&callbacks);
        let out = run_turn(&mut state, prompt("hello", vec![])).unwrap();
        let content = &out.messages[2].fields["content"];
        assert_eq!(content[0]["text"], "a picture");
        assert_eq!(content[1]["type"], "text");
        assert!(content[1].get("data").is_none());
    }
}

#[test]
fn tool_image_representations_keep_original_blocks_and_bound_url_headers() {
    for image in [
        json!({"type":"image","mime_type":"image/gif","mimeType":"text/plain","data":"AA"}),
        json!({"type":"image","mimeType":"image/gif","data":"AAA"}),
        json!({"type":"image","mime_type":"text/plain","data":"data:image/gif;name=fixture;base64,AA"}),
    ] {
        let callbacks = Pictures {
            image: Some(image.clone()),
            ..Pictures::default()
        };
        let mut state = SessionState::new(&callbacks);
        let out = run_turn(&mut state, prompt("hello", vec![])).unwrap();
        assert_eq!(out.messages[2].fields["content"][1], image);
        assert_eq!(callbacks.requests.lock().unwrap()[1][2], out.messages[2]);
    }

    let callbacks = Pictures {
        image: Some(json!({
            "type":"image",
            "data":format!("data:image/gif;name={};base64,AAAA", "x".repeat(1 << 20))
        })),
        ..Pictures::default()
    };
    let mut state = SessionState::new(&callbacks);
    let out = run_turn(&mut state, prompt("hello", vec![])).unwrap();
    assert_eq!(
        out.messages[2].text(),
        "[Tool output exceeded the frame limit]"
    );
}

/// A model that records the content of every message it is given.
#[derive(Default)]
struct Seen(Mutex<Vec<Vec<Value>>>);
impl runtime::Model for Seen {
    fn respond(&self, history: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        self.0.lock().unwrap().push(
            history
                .iter()
                .map(|m| m.fields["content"].clone())
                .collect(),
        );
        Response {
            message: assistant(json!([{"type":"text","text":"done"}]), "stop"),
            events: vec!["start", "done"],
        }
    }
}
struct NoTools;
impl runtime::Tools for NoTools {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Err("no tools".into())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Error("no tools".into())
    }
}
fn message(role: &str, content: Value) -> Message {
    serde_json::from_value(json!({"role":role,"content":content})).unwrap()
}

// The audit's row X10; agent_session_services.py:816-845 and
// settings_manager.py:678-679: images are kept from the model only when
// asked. Then every image of a user or tool result message becomes the
// placeholder, and placeholders next to each other are one.
#[test]
fn images_reach_the_model_unless_blocking_is_asked_for() {
    let history = vec![
        message("user", json!([picture(), {"type":"text","text":"a"}, picture()])),
        message("assistant", json!([{"type":"text","text":"seen"}, picture()])),
        message(
            "toolResult",
            json!([{"type":"text","text":"b"}, picture(), picture()]),
        ),
    ];
    let run = |allow: Option<bool>| {
        let model = Seen::default();
        let mut driver = runtime::Driver::new(&model, &NoTools);
        if let Some(allow) = allow {
            driver.allow_images = allow;
        }
        driver.history = history.clone();
        driver
            .run(&handle(), 1, prompt("next", vec!["BBBB".into()]), None)
            .unwrap();
        model.0.into_inner().unwrap().remove(0)
    };

    // The default: nothing is replaced.
    let kept = run(None);
    assert_eq!(kept[0], history[0].fields["content"]);
    assert_eq!(kept[2], history[2].fields["content"]);
    assert_eq!(kept[3][1]["type"], "image");

    let blocked = run(Some(false));
    assert_eq!(
        blocked[0],
        json!([placeholder(), {"type":"text","text":"a"}, placeholder()])
    );
    // An assistant message is not changed.
    assert_eq!(blocked[1], history[1].fields["content"]);
    assert_eq!(
        blocked[2],
        json!([{"type":"text","text":"b"}, placeholder()])
    );
    assert_eq!(
        blocked[3],
        json!([{"type":"text","text":"next"}, placeholder()])
    );
}

#[cfg(all(unix, feature = "coding"))]
mod local {
    use super::*;
    use waing_host::policy::{Effect, LocalTools, Mode, Policy};

    /// Asks for one `read`, then answers plainly.
    struct Reader(Seen, &'static str);
    impl runtime::Model for Reader {
        fn respond(&self, history: &[Message], a: &AtomicBool, t: &mut dyn FnMut(&str)) -> Response {
            let mut response = self.0.respond(history, a, t);
            if history.len() == 1 {
                response.message = assistant(
                    json!([{"type":"toolCall","name":"read","id":"call_1","arguments":{"path":self.1}}]),
                    "toolUse",
                );
            }
            response
        }
    }

    // Acceptance 1: `read` on a PNG gives the model an image block.
    #[test]
    fn read_on_a_png_gives_the_model_an_image_block() {
        let root = tempfile::tempdir().unwrap();
        let png = [137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82];
        std::fs::write(root.path().join("dot.png"), png).unwrap();
        let tools = LocalTools::new(
            root.path(),
            Policy::new(Mode::Enforce, [Effect::Read, Effect::Write]),
        )
        .unwrap();
        let model = Reader(Seen::default(), "dot.png");
        let driver = runtime::Driver::new(&model, &tools);
        driver
            .run(&handle(), 1, prompt("look at dot.png", vec![]), None)
            .unwrap();

        let seen = model.0.0.lock().unwrap();
        let result = &seen[1][2];
        assert_eq!(result[0], json!({"type":"text","text":"Read image file [image/png]"}));
        assert_eq!(result[1]["type"], "image");
        assert_eq!(result[1]["mime_type"], "image/png");
        assert_eq!(result[1]["data"], "iVBORw0KGgoAAAANSUhEUg==");
    }

    const IMAGE_LIMIT: usize = 5 * 1024 * 1024;

    fn boundary_gif() -> Vec<u8> {
        // A one-pixel GIF followed by length-delimited comment sub-blocks.
        let mut gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x01D\x00\x21\xfe".to_vec();
        let mut remaining = IMAGE_LIMIT - gif.len() - 2;
        while remaining > 0 {
            let count = if remaining == 257 { 254 } else { 255.min(remaining - 1) };
            assert!(count > 0);
            gif.push(count as u8);
            gif.resize(gif.len() + count, b'x');
            remaining -= count + 1;
        }
        gif.extend_from_slice(b"\x00\x3b");
        assert_eq!(gif.len(), IMAGE_LIMIT);
        gif
    }

    #[test]
    fn admitted_five_mib_image_survives_the_tool_finalizer() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("dot.gif"), boundary_gif()).unwrap();
        let tools = LocalTools::new(root.path(), Policy::new(Mode::Enforce, [Effect::Read])).unwrap();
        let model = Reader(Seen::default(), "dot.gif");
        let handle = handle();
        let request = prompt("look at dot.gif", vec![]);
        runtime::Driver::new(&model, &tools).run(&handle, 1, request.clone(), None).unwrap();

        let seen = model.0.0.lock().unwrap();
        let content = &seen[1][2];
        assert_eq!(content[0]["text"], "Read image file [image/gif]");
        assert_eq!(content[1]["mime_type"], "image/gif");
        assert_eq!(content[1]["data"].as_str().unwrap().len(), IMAGE_LIMIT.div_ceil(3) * 4);
        let OperationState::Terminal { result, .. } = handle.lookup(request.operation).unwrap() else {
            panic!("the image read did not settle");
        };
        let journal: Value = serde_json::from_str(&result).unwrap();
        assert!(journal["transcript"][2]["content"] == *content);
        assert!(handle.events(Cursor(0)).unwrap().last().unwrap().unwrap().result_in_lookup);
    }

    #[test]
    fn admitted_five_mib_image_survives_persistent_reopen() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("dot.gif"), boundary_gif()).unwrap();
        let file_args = json!({"path":"dot.gif"});
        let expected = waing_host::files::Files::new(root.path())
            .unwrap()
            .execute("read", file_args, || false)
            .unwrap()
            .image
            .expect("the file tool admitted the GIF");
        let journal_dir = tempfile::tempdir().unwrap();
        let config = || Config {
            version: (1, 0), principal: "fixture".into(), policy_revision: 1, required: vec![],
        };
        let key = SessionKey { id: SessionId::new("image").unwrap(), generation: 1 };
        let request = prompt("look at dot.gif", vec![]);
        {
            let owner = Owner::open_persistent(journal_dir.path(), config()).unwrap();
            let (handle, epoch) = owner.session_with_epoch(SessionSpec::Create(key.clone())).unwrap();
            let tools = LocalTools::new(root.path(), Policy::new(Mode::Enforce, [Effect::Read])).unwrap();
            let model = Reader(Seen::default(), "dot.gif");
            runtime::Driver::new(&model, &tools).run(&handle, epoch, request.clone(), None).unwrap();
        }
        let reopened = Owner::open_persistent(journal_dir.path(), config()).unwrap();
        let (handle, _) = reopened.session_with_epoch(SessionSpec::Resume(key)).unwrap();
        let OperationState::Terminal { result, .. } = handle.lookup(request.operation).unwrap() else {
            panic!("image result did not survive reopen");
        };
        let journal: Value = serde_json::from_str(&result).unwrap();
        let content = &journal["transcript"][2]["content"];
        assert_eq!(content[0]["text"], "Read image file [image/gif]");
        assert!(content[1] == expected, "reopened journal must preserve the complete image block");
        let event = handle.events(Cursor(0)).unwrap().last().unwrap().unwrap();
        assert_eq!(event.kind, EventKind::Settled);
        assert!(event.result_in_lookup);
    }
}
