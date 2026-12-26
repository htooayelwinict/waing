use super::*;

#[test]
fn owner_tools_accept_only_closed_scoped_results() {
    let q=json!({"action":"previewPaste"});
    let mut list=json!({"servers":[{"name":"docs","remote":true}]});
    assert!(valid(&q,&list));
    list["servers"][0]["url"]=json!("https://private.example");
    assert!(!valid(&q,&list));
    let q=json!({"action":"signInStatus","attempt":"a".repeat(32)});
    assert!(valid(&q,&json!({"state":"waiting"})));
    assert!(!valid(&q,&json!({"state":"done","code":"fixture"})));
    let q=json!({"action":"sessions.stale","launchId":"a".repeat(64)});
    assert!(valid(&q,&json!({"stale":true})));
    assert!(!valid(&q,&json!({"stale":true,"key":"fixture"})));
}

#[test]
fn active_remote_listener_cannot_expand_personal_client_capabilities() {
    for action in ["call","connect","signIn.start","signIn.finish","finishSignIn"] {
        assert!(!client_allows(action,false));
        assert!(client_allows(action,true));
    }
    for action in ["receipt","list","discover","remove","signOut","signIn.cancel"] {
        assert!(client_allows(action,false));
    }
}
