use super::*;

#[test]
fn setup_filters_request_fields_before_the_owner_handshake() {
    for request in [
        json!({"action":"connectToken","approve":true,"token":"never forward this"}),
        json!({"action":"connectToken"}),
        json!({"action":"checkPrivacy","telegramBotId":"17","approve":false}),
        json!({"action":"people","telegramBotId":"17","query":"17:private"}),
        json!({"action":"people","telegramBotId":"17","query":"x".repeat(201)}),
        json!({"action":"state","host":"spoof"}),
        json!({"action":"clearWebhookAndConnect","pairingId":"pair"}),
        json!({"action":"retry","telegramBotId":"17","approve":true,"endpoint":"override"}),
    ] {
        assert!(!allowed(&request));
    }
    assert!(allowed(&json!({"action":"connectToken","approve":true})));
    assert!(allowed(&json!({"action":"people","telegramBotId":"17","query":"Ada"})));
    assert!(allowed(&json!({"action":"state"})));
}

#[test]
fn diagnostics_cannot_return_unreviewed_fields() {
    let request = json!({"action":"exportDiagnostics","telegramBotId":"12345"});
    let mut data = json!({"schemaVersion":1,"maskedBotId":"***345","pollState":"disconnected",
        "pollingConflict":false,"canReadAllGroupMessages":null,"canJoinGroups":null,
        "hasTopicsEnabled":null,"lastErrorKind":null});
    assert!(valid(&request, &data));
    data["username"] = json!("private");
    assert!(!valid(&request, &data));
    data.as_object_mut().unwrap().remove("username");
    data["lastErrorKind"] = json!("unfiltered API response");
    assert!(!valid(&request, &data));
}
