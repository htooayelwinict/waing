use waing_bots_wire::{Action, Actor, Command, decode, read_frame};
use serde_json::Value;
use std::io::{Cursor, Read};

fn actor() -> Actor {
    let actor = Actor {
        bot: "b1".into(),
        grant_revision: 3,
        host: "local".into(),
        origin: "terminal".into(),
        person: "p1".into(),
        policy_revision: 4,
        role: "owner".into(),
        tenant: "t1".into(),
    };
    assert_eq!(serde_json::to_value(&actor).unwrap(), vectors()["actor"]);
    actor
}

#[test]
fn encoded_receipt_size_boundary() {
    let v = vectors();
    let command = Command {
        actor: actor(),
        request: decode(&frame(v["body"].as_str().unwrap().as_bytes())).unwrap(),
    };
    let boundary = &v["receipt_boundary"];
    let mut status = boundary["suffix"].as_str().unwrap().to_owned();
    let mut base = v["receipt"].clone();
    base["status"] = boundary["suffix"].clone();
    let limit = v["limit"].as_u64().unwrap() as usize;
    let remaining = limit - serde_json::to_vec(&base).unwrap().len();
    let padding = boundary["padding"].as_str().unwrap();
    status.push_str(&boundary["unit"].as_str().unwrap().repeat(remaining / 6));
    status.push_str(&padding.repeat(remaining % 6));
    let result = command.receipt(&status, 1, 7).unwrap();
    assert_eq!(serde_json::to_vec(&result).unwrap().len(), limit);
    status.push_str(padding);
    assert_eq!(
        command.receipt(&status, 1, 7).unwrap_err().code,
        "frame_too_large"
    );
}

#[test]
fn receipt_binds_request_without_returning_actor() {
    let v = vectors();
    let command = Command {
        actor: actor(),
        request: decode(&frame(v["body"].as_str().unwrap().as_bytes())).unwrap(),
    };
    let result = serde_json::to_value(command.receipt("accepted", 1, 7).unwrap()).unwrap();
    assert_eq!(result, v["receipt"]);
    assert_eq!(
        decode(&frame(&serde_json::to_vec(&result).unwrap()))
            .unwrap_err()
            .code,
        "invalid_request"
    );
}

#[test]
fn bind_digest_to_actor_and_revision() {
    let v = vectors();
    let raw = frame(v["body"].as_str().unwrap().as_bytes());
    let mut command = Command {
        actor: actor(),
        request: decode(&raw).unwrap(),
    };
    assert_eq!(command.digest(), v["sha256"]);
    command.actor.policy_revision += 1;
    assert_ne!(command.digest(), v["sha256"]);
    command.actor.policy_revision -= 1;
    let mut changed = serde_json::to_value(&command.request).unwrap();
    changed["expected_revision"] = 1.into();
    command.request = decode(&frame(&serde_json::to_vec(&changed).unwrap())).unwrap();
    assert_eq!(command.request.expected_revision(), 1);
    assert_ne!(command.digest(), v["sha256"]);
}

#[test]
fn reject_incomplete_and_trailing_data() {
    let good = frame(vectors()["body"].as_str().unwrap().as_bytes());
    for (raw, code) in [
        (vec![], "truncated_frame"),
        (good[..3].to_vec(), "truncated_frame"),
        (good[..good.len() - 1].to_vec(), "truncated_frame"),
        (good.repeat(2), "trailing_data"),
        (frame(&[0xff]), "invalid_utf8"),
        (frame(&[]), "invalid_request"),
        (1048577u32.to_be_bytes().to_vec(), "frame_too_large"),
    ] {
        assert_eq!(decode(&raw).unwrap_err().code, code);
    }
}

#[test]
fn oversize_stops_after_prefix() {
    let mut input = Cursor::new([0u8, 16, 0, 1, 99]);
    assert_eq!(read_frame(&mut input).unwrap_err().code, "frame_too_large");
    assert_eq!(input.position(), 4);
}

fn vectors() -> Value {
    serde_json::from_str(include_str!("../../../tests/bots/fixtures/wire.json")).unwrap()
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut bytes = (body.len() as u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(body);
    bytes
}

#[test]
fn lifecycle_requests() {
    let v = vectors();
    for changes in v["lifecycle"].as_array().unwrap() {
        let mut body: Value = serde_json::from_str(v["body"].as_str().unwrap()).unwrap();
        body.as_object_mut()
            .unwrap()
            .extend(changes.as_object().unwrap().clone());
        let request = decode(&frame(&serde_json::to_vec(&body).unwrap())).unwrap();
        assert_eq!(serde_json::to_value(&request).unwrap(), body);
    }
}

#[test]
fn request_and_digest() {
    let v = vectors();
    let body = v["body"].as_str().unwrap().as_bytes();
    assert_eq!(body.len(), v["bytes"].as_u64().unwrap() as usize);
    let raw = frame(body);
    let decoded = decode(&raw).unwrap();
    assert_eq!(decoded.action(), &Action::List);
    assert_eq!(decoded.target(), "အိမ်🏠");
}

#[test]
fn reject_invalid_requests() {
    for pair in vectors()["refusals"].as_array().unwrap() {
        let data = frame(pair[0].as_str().unwrap().as_bytes());
        let err = decode(&data).expect_err(pair[0].as_str().unwrap());
        assert_eq!(err.code, pair[1].as_str().unwrap());
    }
}

#[test]
fn operation_id_limit_is_in_utf8_bytes() {
    let v = vectors();
    let id = "🏠".repeat(32);
    assert_eq!(
        id.len(),
        v["max_operation_id_bytes"].as_u64().unwrap() as usize
    );
    let body = v["body"].as_str().unwrap().replace("op-1", &id);
    assert_eq!(decode(&frame(body.as_bytes())).unwrap().operation_id(), id);
}

#[test]
fn exact_limit_and_oversize() {
    let v = vectors();
    let limit = v["limit"].as_u64().unwrap() as usize;
    let mut body = v["body"].as_str().unwrap().as_bytes().to_vec();
    body.resize(limit, b' ');
    assert!(decode(&frame(&body)).is_ok());
    body.push(b' ');
    assert_eq!(decode(&frame(&body)).unwrap_err().code, "frame_too_large");
}

struct Fragments(Cursor<Vec<u8>>);
impl Read for Fragments {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(3);
        self.0.read(&mut buf[..n])
    }
}

#[test]
fn fragmented_input() {
    let bytes = frame(vectors()["body"].as_str().unwrap().as_bytes());
    let mut input = Fragments(Cursor::new(bytes.repeat(2)));
    for count in 1..=2 {
        assert_eq!(read_frame(&mut input).unwrap().action(), &Action::List);
        assert_eq!(input.0.position() as usize, count * bytes.len());
    }
}
