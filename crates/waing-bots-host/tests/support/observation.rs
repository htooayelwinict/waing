use serde_json::{Value, json};
// Observe the fixture's in-process counter before each child exits. A replayed
// transcript alone cannot distinguish a duplicate invocation from a retry.
pub fn fixture_observation(root: &std::path::Path, session: &str) -> Value {
    use waing_bots_wire::engine::{epoch_key, read_message, sign, verify, write_message};
    use std::{os::unix::net::UnixStream, time::Duration};
    let db = rusqlite::Connection::open(root.join("bots/bots.sqlite3")).unwrap();
    let (secret, nonce): ([u8; 32], String) = db
        .query_row(
            "SELECT secret,lower(hex(randomblob(32))) FROM engine_attempts WHERE session=?",
            [session],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let epoch: i64 = db
        .query_row(
            "SELECT epoch FROM engine_attempts WHERE session=?",
            [session],
            |r| r.get(0),
        )
        .unwrap();
    let key = epoch_key(&secret, session, 1, epoch);
    let mut socket =
        UnixStream::connect(root.join("bots/engines").join(session).join("engine.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let challenge = read_message(&mut socket).unwrap();
    let fields = json!({"major":1,"session":session,"generation":1,"epoch":epoch,"cursor":0,"challenge":challenge["challenge"],"nonce":nonce});
    let mut hello = fields.clone();
    hello["signature"] = sign(&key, "host", &fields).into();
    write_message(&mut socket, &hello).unwrap();
    let state = read_message(&mut socket).unwrap();
    assert!(verify(
        &key,
        "engine",
        &json!({"hello":fields,"state":state["state"]}),
        state["signature"].as_str().unwrap()
    ));
    let body = json!({"method":"events","after":0,"fixture_observation":true});
    let signature = sign(&key, "request", &json!({"hello":fields,"body":body}));
    write_message(&mut socket, &json!({"body":body,"signature":signature})).unwrap();
    let reply = read_message(&mut socket).unwrap();
    assert!(verify(
        &key,
        "reply",
        &json!({"hello":fields,"body":reply["body"]}),
        reply["signature"].as_str().unwrap()
    ));
    reply["body"].clone()
}
