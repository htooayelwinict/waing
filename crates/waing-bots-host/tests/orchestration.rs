//! Closed command surface. Actor binding lives entirely in the host.
//! Reference: stablyai-orca 3036a454 orchestration/messaging and cli/bots/bot-items.ts.
use waing_bots_wire::orchestration::Request;
use serde_json::json;

#[test]
fn sender_cannot_be_supplied() {
    let request = json!({"action":"send","type":"question","to":"bot:Iris",
        "subject":"Check totals","body":"Does the summary include refunds?"});
    assert!(Request::parse(&request).is_ok());
    for key in ["from","sender","actor","session","botId","role","owner","policy","epoch","recipientSession"] {
        let mut spoofed = request.clone();
        spoofed[key] = json!("Atlas");
        assert!(Request::parse(&spoofed).is_err(), "{key}");
    }
    for invalid in [
        json!({"action":"check","to":"bot:Iris"}),
        json!({"action":"inbox","ack":true}),
        json!({"action":"item.comment","itemId":"42","text":"approve","expectedVersion":7,"approve":true}),
        json!({"action":"item.set","itemId":"42","status":"working"}),
        json!({"action":"reply","id":"q","body":"Yes","to":"bot:Elsewhere"}),
        json!({"action":"send","type":"status","to":"bot:Iris","subject":"Progress"}),
        json!({"action":"item.status","itemId":"42","text":"private","expectedVersion":1}),
    ] {
        assert!(Request::parse(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn pinned_commands_keep_read_history_separate_from_delivery() {
    for request in [
        json!({"action":"inbox"}),
        json!({"action":"check"}),
        json!({"action":"item.list"}),
        json!({"action":"item.show","itemId":"42"}),
        json!({"action":"item.reassign","itemId":"42","expectedVersion":7,"to":"bot:Iris"}),
        json!({"action":"reply","id":"q","body":"Yes, refunds are included."}),
    ] {
        assert_eq!(Request::parse(&request).unwrap().value(), &request);
    }
}


#[test]
fn pinned_orca_orchestration_fixture_maps_planned_command_semantics() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!("fixtures/orca-orchestration.json")).unwrap();
    assert!(fixture["reference"].as_str().unwrap().contains("planned source expectations"));
    for case in fixture["cases"].as_array().unwrap() {
        let request = &case["request"];
        let valid = case["valid"].as_bool().unwrap();
        assert_eq!(Request::parse(request).is_ok(), valid, "{}", case["name"]);
        assert!(case["source"].as_str().unwrap().starts_with("src/"));
        assert!(!case["semantics"].as_str().unwrap().is_empty());
    }
}
