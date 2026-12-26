use serde_json::json;
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::atomic::AtomicBool,
};
use waing_host::credentials::Store;
use waing_host::openai::OpenAi;
#[test]
fn stored_openai_binding_is_scoped() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::new(home.path());
    store.set_key("openai", "synthetic-stored").unwrap();
    let make = |m, r, e| OpenAi::from_credentials(m, home.path(), r, e);
    let p = make("openai/gpt-5.4", None, Some("fallback")).unwrap();
    assert_eq!(p.binding(), ("gpt-5.4", None));
    let mut bytes = vec![];
    p.bootstrap(&mut bytes).unwrap();
    assert!(bytes.ends_with(b"synthetic-stored"));
    assert!(!p.route().contains("synthetic"));
    let mut override_bytes = vec![];
    make("gpt-5.4", Some("explicit"), None)
        .unwrap()
        .bootstrap(&mut override_bytes)
        .unwrap();
    assert!(override_bytes.ends_with(b"explicit"));
    assert!(make("other/gpt-5.4", None, None).is_err());
    store.logout("openai").unwrap();
    assert!(make("gpt-5.4", None, None).is_err());
    assert!(make("gpt-5.4", None, Some("fixture")).is_ok());
}
#[test]
fn projected_deltas_and_reference_usage() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let p = OpenAi::loopback("gpt-5.4", listener.local_addr().unwrap().port()).unwrap();
    let worker = std::thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        let mut request = [0; 4096];
        let _ = client.read(&mut request).unwrap();
        client
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        for ev in [
            json!({"type":"response.output_text.delta","delta":"雪"}),
            json!({"type":"response.incomplete","response":{"id":"a","status":"incomplete","incomplete_details":{"reason":"max_tokens"},"output":[{"type":"message","content":[{"type":"output_text","text":"雪"}]}],"usage":{"input_tokens":11,"input_tokens_details":{"cached_tokens":3,"cache_write_tokens":2}}}}),
        ] {
            for b in format!("data: {ev}\r\n\r\n").bytes() {
                client.write_all(&[b]).unwrap();
            }
        }
    });
    let mut text = String::new();
    // A request needs a question: the one builder refuses an empty chat (W5B-K19).
    let asked = [serde_json::from_value(json!({"role":"user","content":"snow"})).unwrap()];
    let r = p.respond(&asked, &AtomicBool::new(false), &mut |s| text.push_str(s));
    assert_eq!(r.message.fields["stop_reason"], "length");
    assert_eq!(r.message.fields["usage"]["input"], 6);
    assert_eq!(r.message.fields["usage"]["cache_write"], 2);
    assert_eq!(text, "雪");
    worker.join().unwrap();
}
