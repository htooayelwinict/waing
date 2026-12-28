mod support;
use waing_bots_transport::{
    Provider, Sent,
    linear::Linear,
    rest::{encode, timestamp},
    signature::{fresh, verify_hex},
};
use support::{Fake, reply};

#[test]
fn signatures_and_timestamps() {
    assert!(verify_hex(
        &[0x0b; 20],
        b"Hi There",
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    ));
    assert!(!verify_hex(&[], b"", "00"));
    assert!(!fresh(i64::MIN, i64::MAX));
    assert!(fresh(300, 600));
    assert_eq!(timestamp("1970-01-01T00:00:00.001Z"), Some(0));
    assert_eq!(timestamp("2024-02-29T01:00:00+01:00"), Some(1709164800));
    for s in [
        "2023-02-29T00:00:00Z",
        "2020-12-01T24:00:00Z",
        "2024-02-29T01:00:00+25:00",
        "2025-09-15T12:00:00.abcZ",
        "🌱",
    ] {
        assert_eq!(timestamp(s), None);
    }
    assert_eq!(encode("a &/?"), "a%20%26%2F%3F");
}
#[test]
fn redirects_header_injection_oversize_and_cut_answers() {
    let fake = Fake::new(vec![
        reply(307, "Location: /bad\r\n", ""),
        reply(200, "", &"x".repeat(8 * 1024 * 1024 + 1)),
        None,
    ]);
    assert!(Linear::new("x\r\nUser-Agent: bad", "w", "i", "a", fake.origin()).is_none());
    let mut client = Linear::new("fixture", "w", "i", "a", fake.origin()).unwrap();
    for _ in 0..3 {
        assert_eq!(client.send("i", "test"), Sent::Unknown);
        assert!(fake.recv().starts_with("POST /graphql "));
    }
}
