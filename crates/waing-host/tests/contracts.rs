use serde_json::json;
use waing_host::contracts::*;
#[test]
fn identity() {
    assert_eq!((TITLE, CLI), ("Waing", "waing"))
}
#[test]
fn replay() {
    let v = json!({"role":"assistant","content":[{"type":"text","text":"雪"},{"type":"image","data":"AA==","mime_type":"image/png"},{"type":"toolCall","id":"a|b","name":"x","arguments":{}},{"type":"text","text":"🙂"}],"stop_reason":"aborted","future":2});
    let m: Message = serde_json::from_value(v.clone()).unwrap();
    assert_eq!(m.text(), "雪🙂");
    assert_eq!(serde_json::to_value(m).unwrap(), v);
}
#[test]
fn pressure() {
    let u = Usage {
        input: 1,
        output: 4,
        cache_read: 2,
        cache_write: 3,
        ..Default::default()
    };
    assert_eq!((u.prompt(), u.total()), (6, 10));
    assert_eq!(
        Usage {
            total_tokens: 9,
            ..u
        }
        .total(),
        9
    )
}
#[test]
fn ordering() {
    let mut p = StreamProtocol::default();
    assert!(p.accept("text_delta").is_err());
    p.accept("start").unwrap();
    assert!(p.accept("start").is_err());
    p.accept("error").unwrap();
    assert!(p.accept("done").is_err());
    StreamProtocol::default().accept("done").unwrap()
}
#[test]
fn projection() {
    let m:Message=serde_json::from_value(json!({"role":"assistant","stop_reason":"toolUse","content":[{"type":"toolCall","id":"call_1"}]})).unwrap();
    let v: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/parity/fixtures/traces.json")).unwrap();
    assert_eq!(m.trace(), v["approval"]["messages"][1]);
}
use waing_host::contracts::values::*;
#[test]
fn abort_once() {
    use std::sync::{Arc, Mutex};
    let mut a = AbortSignal::default();
    let seen = Arc::new(Mutex::new(vec![]));
    for i in 1..=2 {
        let s = seen.clone();
        a.register(move || s.lock().unwrap().push(i));
        a.abort();
        a.abort();
    }
    assert_eq!(*seen.lock().unwrap(), [1, 2]);
    assert!(a.aborted())
}
#[test]
fn sensitive_fields() {
    let raw = json!([{"x-api_key":"fixture","text":"Bearer fixture","public":1}]);
    assert_eq!(
        redact(&raw, &[]),
        json!([{"x-api_key":"[REDACTED]","text":"Bearer [REDACTED]","public":1}])
    )
}
#[test]
fn diagnostic_text() {
    assert_eq!(trace_text("four abc", &["four", "abc"]), "[REDACTED] abc");
    assert_eq!(trace_text("Bearer fixture", &[]), "[REDACTED]")
}
#[test]
fn image_bounds() {
    assert!(ImageOptions::new(11, 60., 100).is_err());
    assert!(ImageOptions::new(10, 60., 100).is_ok());
    assert!(ImageModel::new("", "p", "a").is_err())
}
#[test]
fn coercion() {
    let schema = json!({"type":"object","properties":{"x":{"type":"integer"},"flags":{"type":"array","items":{"type":"boolean"}}}});
    let input = json!({"x":"2.0","flags":["true",0]});
    assert_eq!(coerce(&input, &schema), json!({"x":2,"flags":[true,false]}));
    assert_eq!(input["x"], "2.0")
}
#[test]
fn first_non_null() {
    assert_eq!(
        first_defined(&[json!(null), json!(false), json!(1)]),
        Some(&json!(false))
    )
}
#[test]
fn lines() {
    assert_eq!(["", "a\nb", "a\nb\n", "\n"].map(line_count), [0, 2, 2, 1])
}
#[test]
fn distribution() {
    assert_eq!(
        owner(&["Waing", "waing"]).unwrap().as_deref(),
        Some("waing")
    );
    assert!(owner(&["other"]).is_err());
    assert_eq!(owner(&[]), Ok(None))
}

// 25.01: unknown optional fields at the named boundaries. Each case adds an
// unknown field and requires it byte-for-byte on output. The field is written
// in a natural order (not sorted) with a float, an array and non-ASCII text.
mod unknown_fields {
    use serde_json::{Value, json};
    use waing_host::contracts::Message;
    use waing_host::contracts::sessions::Session;

    const FIELD: &str = r#""x_future":{"zeta":1,"alpha":[1.5,"雪"]}"#;
    fn field_value() -> Value {
        json!({"zeta":1,"alpha":[1.5,"雪"]})
    }
    fn session_file(dir: &std::path::Path) -> (std::path::PathBuf, Vec<u8>) {
        let path = dir.join("s.jsonl");
        let header = r#"{"type":"session","version":3,"id":"s1","timestamp":"2026-12-18T00:00:00.000Z","cwd":"/w"}"#;
        let row = format!(
            r#"{{"type":"custom_future","id":"e1","parentId":null,"timestamp":"2026-12-18T00:00:01.000Z",{FIELD}}}"#
        );
        let message = format!(
            r#"{{"type":"message","id":"e2","parentId":"e1","timestamp":"2026-12-18T00:00:02.000Z","message":{{"role":"user","content":"hi","timestamp":1,{FIELD}}}}}"#
        );
        let bytes = format!("{header}\n{row}\n{message}\n").into_bytes();
        std::fs::write(&path, &bytes).unwrap();
        (path, bytes)
    }

    #[test]
    fn session_jsonl_unknown_field_survives_append_reopen_and_export() {
        let dir = tempfile::tempdir().unwrap();
        let (path, original) = session_file(dir.path());
        let mut session = Session::open(&path).unwrap();
        let reply: Message =
            serde_json::from_value(json!({"role":"assistant","stop_reason":"stop","content":[{"type":"text","text":"ok"}],"timestamp":2})).unwrap();
        session.append(&reply).unwrap();
        drop(session);
        // The writer appends; the record with the unknown field keeps its exact bytes.
        let after = std::fs::read(&path).unwrap();
        assert_eq!(&after[..original.len()], &original[..]);
        let reopened = Session::read(&path).unwrap();
        assert_eq!(reopened.entries[0]["x_future"], field_value());
        assert_eq!(reopened.entries[1]["message"]["x_future"], field_value());
        let history = reopened.history().unwrap();
        assert_eq!(serde_json::to_value(&history[0]).unwrap()["x_future"], field_value());
        let exported = dir.path().join("export.jsonl");
        reopened.export(&exported).unwrap();
        let copy = Session::read(&exported).unwrap();
        assert_eq!(copy.entries[0]["x_future"], field_value());
        assert_eq!(copy.entries[1]["message"]["x_future"], field_value());
    }

    // WP9-1 (session_store.py:564-572): the exported header has the
    // reference's key order, timestamp before cwd.
    #[test]
    fn the_exported_header_has_the_reference_key_order() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = session_file(dir.path());
        let exported = dir.path().join("export.jsonl");
        Session::open(&path).unwrap().export(&exported).unwrap();
        let text = std::fs::read_to_string(&exported).unwrap();
        let first = text.lines().next().unwrap();
        let stamp = serde_json::from_str::<Value>(first).unwrap()["timestamp"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            first.replace(&stamp, "T"),
            r#"{"type":"session","version":3,"id":"s1","timestamp":"T","cwd":"/w"}"#
        );
    }

    // WP9-1: the reference's escaping (json.dumps, ensure_ascii): short forms
    // for the usual controls, \uXXXX for the others, for DEL and for every
    // character outside ASCII, with a pair for one outside the first plane.
    #[test]
    fn an_exported_row_is_escaped_as_the_reference_escapes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let header = r#"{"type":"session","version":3,"id":"s1","timestamp":"2026-12-18T00:00:00.000Z","cwd":"/w"}"#;
        let row = "{\"type\":\"custom_future\",\"id\":\"e1\",\"parentId\":null,\"timestamp\":\"2026-12-18T00:00:01.000Z\",\"a\":\"\x7f\\u001f\\n\u{1F600}\u{e9}~ \\\"\\\\\"}";
        std::fs::write(&path, format!("{header}\n{row}\n")).unwrap();
        let exported = dir.path().join("export.jsonl");
        Session::open(&path).unwrap().export(&exported).unwrap();
        let text = std::fs::read_to_string(&exported).unwrap();
        assert_eq!(
            text.lines().nth(1).unwrap(),
            r#"{"type":"custom_future","id":"e1","parentId":null,"timestamp":"2026-12-18T00:00:01.000Z","a":"\u007f\u001f\n\ud83d\ude00\u00e9~ \"\\"}"#
        );
    }

    // WP9-1: a key that is renamed for the file keeps its place, in the
    // message, in its blocks and in its usage.
    #[test]
    fn a_renamed_key_keeps_its_place_in_the_session_file() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = session_file(dir.path());
        let mut session = Session::open(&path).unwrap();
        let reply: Message = serde_json::from_value(json!({
            "role":"assistant","stop_reason":"stop",
            "content":[{"type":"text","text_signature":"s","text":"ok","x_one":1,"x_two":2}],
            "usage":{"input":1,"cache_read":3,"output":2,"cache_write":4,"total_tokens":5},
            "timestamp":2,"x_one":1,"x_two":2
        }))
        .unwrap();
        session.append(&reply).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let row: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        let mut want = serde_json::to_string(&reply).unwrap();
        for (from, to) in [
            ("stop_reason", "stopReason"),
            ("text_signature", "textSignature"),
            ("cache_read", "cacheRead"),
            ("cache_write", "cacheWrite"),
            ("total_tokens", "totalTokens"),
        ] {
            assert!(want.contains(&format!("\"{from}\":")), "{from} in {want}");
            want = want.replace(&format!("\"{from}\":"), &format!("\"{to}\":"));
        }
        assert_eq!(row["message"].to_string(), want);
    }

    // WP9-1: the export keeps the keys of an unknown field in their order and
    // writes it as the reference does, with non-ASCII escaped (ruling for 25.01:
    // exported files match Python byte for byte).
    #[test]
    fn session_jsonl_unknown_field_is_byte_exact_on_export() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = session_file(dir.path());
        let session = Session::open(&path).unwrap();
        let exported = dir.path().join("export.jsonl");
        session.export(&exported).unwrap();
        let text = std::fs::read_to_string(&exported).unwrap();
        assert_eq!(
            text.matches(&FIELD.replace('雪', "\\u96ea")).count(),
            2,
            "unknown field is not byte-for-byte in the export:\n{text}"
        );
    }

    #[cfg(feature = "coding")]
    use waing_host::automation::{
        Cancellation, Reply, Session as RpcSession, SessionError, SessionState, Turn, run_rpc,
    };
    #[cfg(feature = "coding")]
    struct Rpc;
    #[cfg(feature = "coding")]
    impl RpcSession for Rpc {
        fn bind(&self, _: &str, _: bool) {}
        fn dispose(&self) {}
        fn state(&self) -> Reply<SessionState> {
            Err(SessionError)
        }
        fn history(&self) -> Vec<Value> {
            vec![]
        }
        fn turn(&self, _: Turn, _: &Cancellation, event: &mut dyn FnMut(Value)) -> Reply<Vec<Value>> {
            let mut future: Value = serde_json::from_str(&format!(r#"{{"type":"future_event",{FIELD}}}"#)).unwrap();
            future["n"] = json!(1);
            event(future);
            Ok(vec![json!({"role":"assistant","stop_reason":"stop","content":[{"type":"text","text":"ok"}]})])
        }
        fn set_model(&self, _: &str, _: &str) -> Reply<bool> {
            Ok(false)
        }
        fn set_thinking(&self, l: &str) -> Reply<String> {
            Ok(l.into())
        }
        fn compact(&self, _: Option<&str>, _: bool) -> Reply<Value> {
            Ok(json!({}))
        }
    }
    #[cfg(feature = "coding")]
    fn rpc(input: &str) -> String {
        let mut out = vec![];
        assert_eq!(run_rpc(&Rpc, input.as_bytes(), &mut out).unwrap(), 0);
        String::from_utf8(out).unwrap()
    }

    #[cfg(feature = "coding")]
    #[test]
    fn rpc_frame_unknown_fields_are_accepted_and_forwarded() {
        let out = rpc(&format!(
            "{{\"id\":\"p\",\"method\":\"prompt\",{FIELD},\"params\":{{\"text\":\"hi\",{FIELD}}}}}\n"
        ));
        let frames: Vec<Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let event = frames
            .iter()
            .find(|f| f["event"]["type"] == "future_event")
            .unwrap_or_else(|| panic!("no forwarded event in {out}"));
        // The public projection renames snake_case keys (x_future -> xFuture).
        assert_eq!(event["event"]["xFuture"], field_value(), "{out}");
        assert_eq!(frames.last().unwrap()["result"]["text"], "ok", "{out}");
    }

    // WP9-1: a forwarded unknown field keeps its keys in their order.
    #[cfg(feature = "coding")]
    #[test]
    fn rpc_frame_unknown_field_is_byte_exact_on_output() {
        let out = rpc("{\"id\":\"p\",\"method\":\"prompt\",\"params\":{\"text\":\"hi\"}}\n");
        let renamed = FIELD.replace("x_future", "xFuture");
        assert!(
            out.contains(&renamed),
            "unknown field is not byte-for-byte in the RPC frame:\n{out}"
        );
    }

    // Reference diffs (25.01). reference/contracts.json is written by reference/contracts.py
    // from the Python reference over the same inputs as the tests above.
    fn reference() -> Value {
        serde_json::from_str(include_str!("reference/contracts.json")).unwrap()
    }
    fn lines(value: &Value) -> Vec<String> {
        value.as_array().unwrap().iter().map(|l| l.as_str().unwrap().to_owned()).collect()
    }
    fn parse(rows: &[String]) -> Vec<Value> {
        rows.iter().map(|r| serde_json::from_str(r).unwrap()).collect()
    }
    /// A JSON value with its object keys kept in the order they were written.
    /// Read apart from `serde_json::Value`, so the check does not depend on how
    /// that type orders keys.
    enum Kept {
        Leaf(Value),
        Array(Vec<Kept>),
        Object(Vec<(String, Kept)>),
    }
    impl<'de> serde::Deserialize<'de> for Kept {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Reader;
            impl<'de> serde::de::Visitor<'de> for Reader {
                type Value = Kept;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a JSON value")
                }
                fn visit_bool<E>(self, v: bool) -> Result<Kept, E> {
                    Ok(Kept::Leaf(v.into()))
                }
                fn visit_i64<E>(self, v: i64) -> Result<Kept, E> {
                    Ok(Kept::Leaf(v.into()))
                }
                fn visit_u64<E>(self, v: u64) -> Result<Kept, E> {
                    Ok(Kept::Leaf(v.into()))
                }
                fn visit_f64<E>(self, v: f64) -> Result<Kept, E> {
                    Ok(Kept::Leaf(v.into()))
                }
                fn visit_str<E>(self, v: &str) -> Result<Kept, E> {
                    Ok(Kept::Leaf(v.into()))
                }
                fn visit_unit<E>(self) -> Result<Kept, E> {
                    Ok(Kept::Leaf(Value::Null))
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Kept, A::Error> {
                    let mut items = vec![];
                    while let Some(item) = seq.next_element()? {
                        items.push(item);
                    }
                    Ok(Kept::Array(items))
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Kept, A::Error> {
                    let mut members: Vec<(String, Kept)> = vec![];
                    while let Some((key, value)) = map.next_entry::<String, Kept>()? {
                        if members.iter().any(|(known, _)| *known == key) {
                            return Err(serde::de::Error::custom(format!("key {key:?} is written twice")));
                        }
                        members.push((key, value));
                    }
                    Ok(Kept::Object(members))
                }
            }
            deserializer.deserialize_any(Reader)
        }
    }
    impl Kept {
        /// Compact JSON as serde_json writes it, keys in the order they were read.
        fn write(&self, out: &mut String) {
            match self {
                Kept::Leaf(value) => out.push_str(&value.to_string()),
                Kept::Array(items) => {
                    out.push('[');
                    for (i, item) in items.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        item.write(out);
                    }
                    out.push(']');
                }
                Kept::Object(members) => {
                    out.push('{');
                    for (i, (key, value)) in members.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        out.push_str(&Value::from(key.as_str()).to_string());
                        out.push(':');
                        value.write(out);
                    }
                    out.push('}');
                }
            }
        }
    }
    /// `Ok` when the two sides differ in nothing but the order of object keys:
    /// the values are equal, and every row on either side is exactly the compact
    /// JSON of its own value with its keys left where they are. Nothing here
    /// assumes which keys either side sorts.
    fn only_key_order_differs(native: &[String], python: &[String]) -> Result<(), String> {
        if parse(native) != parse(python) {
            return Err("values differ".into());
        }
        for row in native.iter().chain(python) {
            let kept: Kept = serde_json::from_str(row).map_err(|e| format!("{e} in {row}"))?;
            let mut compact = String::new();
            kept.write(&mut compact);
            if compact != *row {
                return Err(format!("not compact JSON in its own key order: {row}"));
            }
        }
        Ok(())
    }
    /// Values first, then bytes: a lost or changed field, spacing, escaping or a
    /// number format fails here, with a message the expected failures below do
    /// not accept. Only a difference in key order goes on to them.
    #[cfg(feature = "coding")]
    fn only_key_order_may_differ(native: &[String], python: &[String]) {
        if let Err(why) = only_key_order_differs(native, python) {
            panic!("native differs from the Python reference beyond key order: {why}\nnative: {native:#?}\npython: {python:#?}");
        }
    }
    #[test]
    fn key_order_is_the_only_difference_the_reference_diffs_let_through() {
        let rows = |row: &str| vec![row.to_owned()];
        let python = rows(r#"{"id":"p","event":{"zeta":1,"alpha":[1.5,"雪"]}}"#);
        // Key order at any depth is let through, the outer frame included.
        for native in [
            r#"{"id":"p","event":{"zeta":1,"alpha":[1.5,"雪"]}}"#,
            r#"{"id":"p","event":{"alpha":[1.5,"雪"],"zeta":1}}"#,
            r#"{"event":{"alpha":[1.5,"雪"],"zeta":1},"id":"p"}"#,
        ] {
            assert_eq!(only_key_order_differs(&rows(native), &python), Ok(()), "{native}");
        }
        // A lost, changed or repeated field, spacing, escaping and number format are not.
        for native in [
            r#"{"id":"p","event":{"alpha":[1.5,"雪"]}}"#,
            r#"{"id":"p","event":{"alpha":[1.5,"雨"],"zeta":1}}"#,
            r#"{"id":"p","event":{"alpha":["雪",1.5],"zeta":1}}"#,
            r#"{"id":"p", "event":{"alpha":[1.5,"雪"],"zeta":1}}"#,
            r#"{"id":"p","event":{"alpha":[1.5,"\u96ea"],"zeta":1}}"#,
            r#"{"id":"p","event":{"alpha":[1.50,"雪"],"zeta":1}}"#,
            r#"{"id":"p","event":{"alpha":[1.5,"雪"],"zeta":1,"zeta":1}}"#,
        ] {
            assert!(only_key_order_differs(&rows(native), &python).is_err(), "{native}");
        }
        // The same holds when the reference side is the one written differently.
        assert!(only_key_order_differs(&python, &rows(r#"{"id":"p","event":{"zeta":1,"alpha":[1.5,"\u96ea"]}}"#)).is_err());
    }

    // WP9-1: exported rows are the reference's bytes: keys in their order and
    // non-ASCII escaped (`\u96ea`), as `export_to_jsonl` writes them.
    #[test]
    fn reference_session_export_rows() {
        let reference = reference();
        let case = &reference["session"];
        let input = case["input"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, input).unwrap();
        let mut session = Session::open(&path).unwrap();
        let reply: Message = serde_json::from_value(
            json!({"role":"assistant","stop_reason":"stop","content":[{"type":"text","text":"ok"}],"timestamp":2}),
        )
        .unwrap();
        session.append(&reply).unwrap();
        drop(session);
        let after = std::fs::read(&path).unwrap();
        assert_eq!(after.starts_with(input.as_bytes()), case["append_keeps_prefix"].as_bool().unwrap());
        let exported = dir.path().join("export.jsonl");
        Session::read(&path).unwrap().export(&exported).unwrap();
        let text = std::fs::read_to_string(&exported).unwrap();
        // Line 0 is a fresh header and line 3 the appended reply; both carry new values.
        let native: Vec<String> = text.lines().skip(1).take(2).map(str::to_owned).collect();
        let escaped = lines(&case["export_rows"]);
        assert!(escaped.iter().all(|row| row.contains("\\u96ea")), "the reference escapes non-ASCII");
        assert_eq!(parse(&native), parse(&escaped), "native values differ from the Python reference");
        let python = escaped;
        assert!(
            native == python,
            "reference diff: session export rows differ from the Python reference\nnative: {native:#?}\npython: {python:#?}"
        );
    }

    // WP9-1: RPC frames are the reference's bytes. The xFuture rename is the
    // reference's own projection.
    #[cfg(feature = "coding")]
    #[test]
    fn reference_rpc_frames() {
        let reference = reference();
        let case = &reference["rpc"];
        let out = rpc(case["input"].as_str().unwrap());
        let native: Vec<String> = out.lines().map(str::to_owned).collect();
        let python = lines(&case["output"]);
        only_key_order_may_differ(&native, &python);
        assert!(
            native == python,
            "reference diff: RPC output frames differ from the Python reference\nnative: {native:#?}\npython: {python:#?}"
        );
    }
}
