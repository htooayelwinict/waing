use super::*;

const APP: &str = "cli_0123456789abcdef";
const NOW: i64 = 1_790_000_000;

fn envelope(kind: &str, event: Value) -> Value {
    json!({"schema":"2.0","header":{"event_type":kind,"event_id":"event",
        "app_id":APP,"tenant_key":"tenant","create_time":(NOW * 1000).to_string()},"event":event})
}

#[test]
fn authenticated_metadata_distinguishes_mentions_from_quoted_text_and_bots() {
    let provider = Lark::new(APP,"fixture","tenant",&["ou_alice","ou_bot"],FEISHU)
        .unwrap().with_bot_open_id("ou_bot").unwrap();
    let mut v = envelope("im.message.receive_v1", json!({
        "sender":{"sender_id":{"open_id":"ou_alice"},"sender_type":"user","tenant_key":"tenant"},
        "message":{"message_id":"om_1","chat_id":"oc_1","chat_type":"group",
            "create_time":(NOW*1000).to_string(),"message_type":"text",
            "content":json!({"text":"@_user_1 hello"}).to_string()}}));
    let decode = |v: &Value| provider.inbound(&serde_json::to_vec(v).unwrap(), NOW);
    assert!(!decode(&v).unwrap().mentioned);
    v["event"]["message"]["mentions"] = json!([{"key":"@_user_1","id":{"open_id":"ou_bot"}}]);
    let offer = decode(&v).unwrap();
    assert!(offer.mentioned);
    assert_eq!(offer.message.text,"hello");
    assert_eq!(offer.message.thread,"oc_1/om_1");
    v["event"]["sender"]["sender_id"]["open_id"] = json!("ou_bot");
    assert!(decode(&v).is_none());
}

#[test]
fn a_card_is_never_a_user_turn_and_other_tenants_cannot_tap_it() {
    let provider = Lark::new(APP,"fixture","tenant",&["ou_alice"],LARK)
        .unwrap().with_bot_open_id("ou_bot").unwrap();
    let mut v = envelope("card.action.trigger",json!({
        "operator":{"open_id":"ou_alice","tenant_key":"tenant"},
        "context":{"open_chat_id":"oc_dm","open_message_id":"om_card"},
        "action":{"value":{"action":"answer","promptId":"p","optionId":"deny"}}}));
    let decode = |v: &Value| provider.inbound(&serde_json::to_vec(v).unwrap(),NOW);
    let offer = decode(&v).unwrap();
    assert_eq!(offer.message.text,"");
    assert!(matches!(offer.card.unwrap().choice,Choice::Answer{option_id,..} if option_id=="deny"));
    v["event"]["operator"]["tenant_key"] = json!("another");
    assert!(decode(&v).is_none());
    v["event"]["operator"]["tenant_key"] = json!("tenant");
    v["event"]["action"]["value"] = json!({"action":"stop","externalId":"other:oc_dm"});
    assert!(decode(&v).is_none());
}
