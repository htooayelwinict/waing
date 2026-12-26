use super::*;

#[test]
fn private_actions_and_credential_fields_never_cross_the_cli() {
    let bot = "a".repeat(32);
    let hook = "wh_7Kx2pQ9mZbV4tL1r";
    let id = "call_0123456789abcdefABCD";
    for action in ["reveal","rotate","secret"] {
        assert!(parse(json!({"botId":bot,"action":action,"hookId":hook})).is_err());
    }
    assert!(parse(json!({"botId":bot,"action":"card","hookId":hook,"key":"fixture"})).is_err());
    let (_,q) = parse(json!({"botId":bot,"action":"call","hookId":hook,"callId":id})).unwrap();
    assert!(!valid(&bot,&q,&json!({"callId":id,"text":"https://private.example/path"})));
    assert!(!valid(&bot,&q,&json!({"callId":id,"text":"whsec_fixture"})));
    assert!(!valid(&bot,&q,&json!({"callId":id,"text":"ok","url":"private"})));
}
