use super::*;

fn me(id: i64) -> Value {
    json!({"ok":true,"result":{"id":id,"is_bot":true,"can_read_all_group_messages":true,
        "has_topics_enabled":true}})
}

#[test]
fn verification_binds_the_numeric_bot_and_never_returns_raw_api_errors() {
    let mut methods = Vec::new();
    let result = inspect("12", Check::Verify, |method, _| {
        methods.push(method);
        Ok((200,me(13)))
    });
    assert_eq!(result.unwrap_err(), SetupError::Unauthorized);
    assert_eq!(methods, ["getMe"]);
    let rejected = inspect("12", Check::Verify, |_, _| Ok((401,json!({
        "ok":false,"description":"private provider detail"
    }))));
    assert_eq!(rejected.unwrap_err().code(), "unauthorized");
    let privacy = inspect("12", Check::Privacy, |method, _| {
        assert_eq!(method, "getMe");
        Ok((200,me(12)))
    }).unwrap();
    assert!(privacy.read_all && privacy.join_groups && privacy.topics);
}

#[test]
fn webhook_deletion_is_explicit_and_never_discards_pending_updates() {
    for clear in [false,true] {
        let mut methods = Vec::new();
        let check = if clear { Check::ClearWebhook } else { Check::Verify };
        let result = inspect("12", check, |method, body| {
            methods.push(method);
            Ok((200, match method {
                "getMe" => me(12),
                "getWebhookInfo" => json!({"ok":true,"result":{"url":"private webhook"}}),
                "deleteWebhook" => {
                    assert!(clear);
                    assert_eq!(*body, json!({"drop_pending_updates":false}));
                    json!({"ok":true,"result":true})
                }
                _ => panic!("unexpected method"),
            }))
        });
        if clear {
            assert!(result.is_ok());
            assert_eq!(methods, ["getMe","getWebhookInfo","deleteWebhook"]);
        } else {
            assert_eq!(result.unwrap_err(), SetupError::WebhookConflict);
            assert_eq!(methods, ["getMe","getWebhookInfo"]);
        }
    }
}

#[test]
fn malformed_success_and_unknown_clear_are_never_reported_as_connected() {
    let result = inspect("12", Check::Verify, |method,_| Ok((200,
        if method == "getMe" { me(12) } else { json!({"ok":true,"result":{}}) })));
    assert_eq!(result.unwrap_err(), SetupError::Unavailable);
    let result = inspect("12", Check::ClearWebhook, |method,_| match method {
        "getMe" => Ok((200, me(12))),
        "getWebhookInfo" => Ok((200, json!({"ok":true,"result":{"url":"private webhook"}}))),
        _ => Err(Failure::Unknown),
    });
    assert_eq!(result.unwrap_err(), SetupError::Uncertain);
}
