use super::*;
use crate::{ipc, turns::Audience::Owner};
use std::os::unix::fs::OpenOptionsExt;
use std::io::Write;

fn setup() -> (tempfile::TempDir, Host, String) {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let bot = h.roster_change("local", json!({"action":"bots.create","target":"local",
        "operation_id":"create","name":"Atlas"})).unwrap()["bot"]["id"].as_str().unwrap().to_owned();
    h.create_room("room", &bot).unwrap();
    h.sharing(&Owner, true, true).unwrap();
    h.membership("room", &Owner, "Ada", true, 0).unwrap();
    h.membership("room", &Owner, "Former", false, 1).unwrap();
    (dir,h,bot)
}

fn panel(h: &Host, bot: &str, request: Value) -> Result<Value> {
    let q = json!({"panel":"telegram","roster":h.roster_id,"bot":bot,"request":request});
    ipc::panel(h, &q, None, &telegram::State::default()).map(|v| v["data"].clone())
}

#[test]
fn setup_is_explicit_and_cannot_accept_credentials_or_override_endpoints() {
    let (_dir, h, bot) = setup();
    for request in [
        json!({"action":"connectToken","token":"not accepted","approve":true}),
        json!({"action":"checkPrivacy","telegramBotId":"17"}),
        json!({"action":"state","loopback":1}),
        json!({"action":"retry","telegramBotId":"17","actor":"owner","approve":true}),
        json!({"action":"people","telegramBotId":"17","query":"17:private"}),
        json!({"action":"disconnect","telegramBotId":"17","approve":false}),
        json!({"action":"clearWebhookAndConnect","pairingId":"pair"}),
    ] {
        assert_eq!(panel(&h, &bot, request).unwrap_err().code, "invalid_request");
    }
    assert_eq!(panel(&h, &bot, json!({"action":"state"})).unwrap(), json!({"bots":[]}));
    assert_eq!(panel(&h, &bot, json!({"action":"startPairing","approve":true})).unwrap(),
        json!({"error":"managed_pairing_unavailable"}));
}

#[test]
fn private_setup_is_scoped_diagnostics_are_masked_and_disconnect_survives_restart() {
    let (dir, h, bot) = setup();
    let mut file = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600)
        .open(dir.path().join(crate::telegram_host::CONFIG)).unwrap();
    let config = json!({"bot":bot,"room":"room","device":"local","host":"machine",
        "telegram":{"token":format!("123456:{}", "x".repeat(25)),"loopback":1},
        "model":{"name":"test","loopback":1},
        "people":{"10":"Ada","20":"Former","30":"owner"}});
    file.write_all(config.to_string().as_bytes()).unwrap();
    drop(file);
    let ask = |action: &str| json!({"action":action,"telegramBotId":"123456"});
    let state = panel(&h, &bot, json!({"action":"state"})).unwrap();
    assert_eq!(state["bots"][0]["telegramBotId"], "123456");
    let mut people = ask("people");
    people["query"] = json!("AD");
    assert_eq!(panel(&h, &bot, people.clone()).unwrap()["people"], json!([{"userId":"10","name":"Ada"}]));
    people["query"] = json!("");
    assert_eq!(panel(&h, &bot, people).unwrap()["people"].as_array().unwrap().len(), 1);
    let data = panel(&h, &bot, ask("exportDiagnostics")).unwrap();
    assert_eq!(data["maskedBotId"], "***456");
    for private in ["123456","Ada","Former","room","machine",&"x".repeat(25)] {
        assert!(!data.to_string().contains(private));
    }
    let retry = json!({"action":"retry","telegramBotId":"123456","approve":true});
    assert_eq!(panel(&h, &bot, retry).unwrap()["error"], "not_connected");
    let disconnect = json!({"action":"disconnect","telegramBotId":"123456","approve":true});
    assert_eq!(panel(&h, &bot, disconnect).unwrap()["disconnected"], true);
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    assert!(disconnected(&h, &bot, "123456").unwrap());
    assert_eq!(panel(&h, &bot, json!({"action":"state"})).unwrap(), json!({"bots":[]}));
    assert_eq!(panel(&h, &bot, ask("claimState")).unwrap()["error"], "not_connected");
}

#[test]
fn managed_redeems_once_keeps_a_pending_conflict_and_requires_matching_clear() {
    use super::pairing::*;
    struct Managed { polls: usize, clears: usize }
    impl Client for Managed {
        fn start(&mut self, _: &str, _: Option<&str>) -> Result<Ticket> {
            Ok(Ticket { id:"ticket".into(), expires:10 })
        }
        fn poll(&mut self, _: &str) -> Result<Redemption> {
            self.polls += 1;
            Ok(Redemption::Ready)
        }
        fn finish(&mut self, bot: &str, id: &str, check: Check) -> std::result::Result<String,SetupError> {
            assert_eq!((bot,id), ("Atlas","ticket"));
            if check == Check::ClearWebhook {
                self.clears += 1;
                Ok("123456".into())
            } else { Err(SetupError::WebhookConflict) }
        }
        fn forget(&mut self, _: &str) {}
    }
    let mut driver = Managed { polls:0, clears:0 };
    let mut state = Sessions::default();
    let mut run = |bot: &str, action: &str, now| {
        let r = json!({"action":action,"pairingId":"ticket","approve":true});
        request(Some((&mut state,&mut driver)), bot, &r, now).unwrap()
    };
    assert_eq!(run("Atlas","startPairing",0)["pairingId"], "ticket");
    assert_eq!(run("Atlas","clearWebhookAndConnect",1)["status"], "expired");
    assert_eq!(run("Atlas","pollPairing",2)["status"], "webhook_conflict");
    assert_eq!(run("Atlas","pollPairing",3)["status"], "webhook_conflict");
    assert_eq!(run("Other","clearWebhookAndConnect",3)["status"], "expired");
    assert_eq!(run("Atlas","clearWebhookAndConnect",4)["status"], "connected");
    assert_eq!(run("Atlas","pollPairing",5)["status"], "expired");
    assert_eq!(run("Atlas","startPairing",6)["pairingId"], "ticket");
    assert_eq!(run("Atlas","pollPairing",10)["status"], "expired");
    assert_eq!((driver.polls,driver.clears), (1,1));
}
