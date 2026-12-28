use waing_bots_wire::engine::{read_message, sign, verify, write_message};
use serde_json::json;

#[test]
fn result_envelope_boundary() {
    let mut envelope = json!({"body":{"result":"a".repeat(1_048_475)},"signature":"0".repeat(64)});
    let mut bytes = Vec::new();
    write_message(&mut bytes, &envelope).unwrap();
    assert_eq!(bytes.len(), 4 + 1_048_576);
    envelope["body"]["result"] = json!("a".repeat(1_048_476));
    bytes.clear();
    assert_eq!(
        write_message(&mut bytes, &envelope).unwrap_err().code,
        "frame_too_large"
    );
    assert!(bytes.is_empty());
}

#[test]
fn python_handshake_and_frame_contract() {
    let fields = json!({"epoch":1,"session":"abc"});
    let tag = sign(&[0; 32], "host", &fields);
    assert_eq!(
        tag,
        "c3c39b8ba7f6b8bcdedbc861430f9a26be287d7d3f0a042a055a683fdc34bb87"
    );
    assert!(verify(&[0; 32], "host", &fields, &tag));
    assert!(!verify(&[0; 32], "engine", &fields, &tag));
    assert!(!verify(&[0; 32], "host", &fields, "bad"));
    let mut bytes = Vec::new();
    write_message(&mut bytes, &fields).unwrap();
    assert_eq!(read_message(&mut bytes.as_slice()).unwrap(), fields);
    for invalid in [
        b"\0\x10\0\x01".as_slice(),
        b"\0\0\0\x03{}",
        b"\0\0\0\x02[]",
        b"\0\0\0\x0d{\"a\":1,\"a\":2}",
    ] {
        assert!(read_message(&mut &invalid[..]).is_err());
    }
}

#[test]
fn mirrored_engine_records() {
    use waing_bots_wire::engine::{Attempt, Cursor, Hello, Snapshot};
    let hello = json!({"major":1,"session":"abc","epoch":2,"generation":1,"cursor":3,"challenge":"c","nonce":"n","signature":"s"});
    let decoded: Hello = serde_json::from_value(hello.clone()).unwrap();
    assert_eq!(serde_json::to_value(&decoded).unwrap(), hello);
    assert_eq!(decoded.cursor, Cursor(3));
    let scope = Attempt {
        session: "abc".into(),
        epoch: 2,
        generation: 1,
    };
    let snapshot = json!({"state":scope,"signature":"s"});
    let decoded: Snapshot = serde_json::from_value(snapshot.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), snapshot);
    assert!(serde_json::from_value::<Cursor>(json!(-1)).is_err());
    assert!(serde_json::from_value::<Cursor>(json!(i64::MAX)).is_ok());
    assert!(serde_json::from_value::<Cursor>(json!(1u64 << 63)).is_err());
}

// 25.01: the private engine envelope carries an unknown field byte-for-byte.
// The envelope accepts only canonical JSON (sorted keys, no spaces), so the
// unknown field is written in canonical order; a non-canonical frame is refused.
#[test]
fn engine_envelope_unknown_field_round_trips_byte_exact() {
    let body = r#"{"kind":"result","x_future":{"alpha":[1.5,"雪"],"zeta":1}}"#;
    let mut frame = (body.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(body.as_bytes());
    let value = read_message(&mut frame.as_slice()).unwrap();
    assert_eq!(value["x_future"], json!({"alpha":[1.5,"雪"],"zeta":1}));
    let mut out = Vec::new();
    write_message(&mut out, &value).unwrap();
    assert_eq!(out, frame);
    let reordered = r#"{"kind":"result","x_future":{"zeta":1,"alpha":[1.5,"雪"]}}"#;
    let mut frame = (reordered.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(reordered.as_bytes());
    assert_eq!(read_message(&mut frame.as_slice()).unwrap_err().code, "invalid_frame");
}

// Reference diff (25.01): the same canonical and reordered bodies through the Python
// reference `transport.receive` and `send`, recorded by
// crates/waing-host/tests/reference/contracts.py.
#[test]
fn reference_engine_envelope_matches_python() {
    let reference: serde_json::Value = serde_json::from_str(include_str!(
        "../../waing-host/tests/reference/contracts.json"
    ))
    .unwrap();
    for name in ["canonical", "reordered"] {
        let case = &reference["envelope"][name];
        let body = case["input"].as_str().unwrap();
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(body.as_bytes());
        let native = match read_message(&mut frame.as_slice()) {
            Ok(value) => {
                let mut out = Vec::new();
                write_message(&mut out, &value).unwrap();
                json!({"input": body, "output": String::from_utf8(out[4..].to_vec()).unwrap(), "same_frame": out == frame})
            }
            Err(error) => json!({"input": body, "error": error.code}),
        };
        assert_eq!(&native, case, "reference diff: engine envelope {name} differs from the Python reference");
    }
}

// WP9-1: every digest, tag and private frame is made from the canonical bytes
// (sorted keys at every depth), whatever order a value was built or received in.
// The expected values were computed from the Python reference form,
// `json.dumps(sort_keys=True, separators=(",", ":"))`.
#[test]
fn canonical_bytes_do_not_depend_on_key_order() {
    let text = r#"{"b":{"z":1,"a":[{"y":2,"x":"雪"}]},"a":null}"#;
    let value: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        waing_bots_wire::canonical(&value),
        r#"{"a":null,"b":{"a":[{"x":"雪","y":2}],"z":1}}"#
    );
}

#[test]
fn tags_and_digests_are_pinned_for_fixed_input() {
    use waing_bots_wire::engine::epoch_key;
    let receipt: serde_json::Value = serde_json::from_str(
        r#"{"revision":1,"cursor":2,"operation_id":"op","digest":"d","status":"accepted"}"#,
    )
    .unwrap();
    assert_eq!(
        sign(&[7; 32], "admission", &json!(["s", 1, receipt])),
        "69f654611c627cd231dc234a334658cd970544dadb2b18fd2e514a4251103f08"
    );
    let key: String = epoch_key(&[7; 32], "s", 1, 2)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        key,
        "e933986127c2bdf79e8669b94f51ce9bc4e9a2e6dbf2f42477f05c148d567795"
    );
    let mut frame = Vec::new();
    let envelope: serde_json::Value =
        serde_json::from_str(r#"{"signature":"s","body":{"result":"r","kind":"k"}}"#).unwrap();
    write_message(&mut frame, &envelope).unwrap();
    assert_eq!(
        &frame[4..],
        br#"{"body":{"kind":"k","result":"r"},"signature":"s"}"#
    );
}
