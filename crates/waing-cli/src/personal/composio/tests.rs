use super::*;

#[test]
fn event_answers_are_scoped_to_the_requested_identity_and_exclude_private_fields() {
    let q=json!({"action":"eventsStatus","hookId":"wh_7Kx2pQ9mZbV4tL1r","trigger":"DOC_CREATED",
        "app":"docs","accountId":"acct1"});
    let mut answer=json!({"hookId":q["hookId"],"trigger":q["trigger"],"app":"docs",
        "accountId":"acct1","active":true,"pending":false,"attempt":null});
    assert!(valid_event(&q,&answer));
    answer["accountId"]=json!("acct2");
    assert!(!valid_event(&q,&answer));
    answer["accountId"]=json!("acct1");
    answer["token"]=json!("fixture");
    assert!(!valid_event(&q,&answer));
}

#[test]
fn project_generation_is_required_before_removal(){
    assert!(valid_status(&json!({"configured":false,"projectEpoch":null,"declined":false,"usageKnown":false})));
    assert!(valid_status(&json!({"configured":true,"projectEpoch":2,"declined":false,"usageKnown":false})));
    assert!(!valid_status(&json!({"configured":true,"projectEpoch":null,"declined":false,"usageKnown":false})));
}
