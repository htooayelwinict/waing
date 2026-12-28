use super::*;
use crate::{ingress::{Ack, Gate}, items::Prompt, turns::Audience::Owner};
use waing_bots_transport::lark::{CardAction, Choice};

const APP: &str = "cli_0123456789abcdef";
const NOW: i64 = 1_790_000_000_000;

fn setup() -> (tempfile::TempDir, Host, String) {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let bot = h.roster_change("local", json!({"action":"bots.create","target":"local",
        "operation_id":"make","name":"Atlas"})).unwrap()["bot"]["id"].as_str().unwrap().to_owned();
    h.create_room("team",&bot).unwrap();
    h.sharing(&Owner,true,true).unwrap();
    h.membership("team",&Owner,"alice",true,0).unwrap();
    (dir,h,bot)
}

fn provider() -> Value {
    json!({"app_id":APP,"region":"lark","tenant":"tenant","bot_open_id":"ou_bot",
        "owner_open_id":"ou_alice","app_enabled":true,"group_msg_status":"active"})
}

fn panel(h: &Host, bot: &str, q: Value) -> Result<Value> {
    let q = json!({"panel":"lark","roster":h.roster_id,"bot":bot,"request":q});
    crate::ipc::panel(h,&q,None,&crate::ipc::telegram::State::default()).map(|r| r["data"].clone())
}

fn event<'a>(bot: &str, thread: &'a str, id: &'a str) -> Event<'a> {
    Event { actor:waing_bots_wire::Actor { bot:bot.into(),grant_revision:1,host:"host".into(),
        origin:"lark".into(),tenant:APP.into(),person:"alice".into(),policy_revision:1,
        role:"member".into() }, room:"team",account:APP,installation:APP,device:"device",
        thread,id,body:"hello",expires:NOW + 120_000 }
}

#[test]
fn setup_is_local_pending_until_host_confirmation_and_never_accepts_panel_credentials() {
    let (_dir,h,bot) = setup();
    let call = |q| panel(&h,&bot,q);
    let qr = call(json!({"action":"startQr","region":"feishu"})).unwrap();
    let session = &qr["sessionId"];
    assert_eq!(call(json!({"action":"pollQr","sessionId":session})).unwrap()["status"],"pending");
    call(json!({"action":"cancelQr","sessionId":session})).unwrap();
    assert_eq!(call(json!({"action":"pollQr","sessionId":session})).unwrap()["status"],"expired");
    assert!(call(json!({"action":"startQr","region":"lark"})).is_err());
    let manual = json!({"action":"connectManual","appId":APP,"region":"lark","statusCards":true});
    for field in ["appSecret","token","ownerOpenId","groupMsgStatus","enabled","tenant"] {
        let mut bad = manual.clone();
        bad[field] = json!("untrusted");
        assert!(call(bad).is_err());
    }
    assert_eq!(call(manual).unwrap()["status"],"pending");
    assert!(require(&h,&bot,APP).is_err());
    configure(&h,&bot,&provider()).unwrap();
    assert!(require(&h,&bot,APP).is_ok());
    assert_eq!(call(json!({"action":"checkApproval","appId":APP})).unwrap()["groupMsgStatus"],"active");
    assert_eq!(call(json!({"action":"completePairing","appId":APP})).unwrap()["paired"],true);
    let diagnostics = call(json!({"action":"exportDiagnostics","appId":APP})).unwrap().to_string();
    for private in [APP, "ou_alice", "tenant", "ou_bot"] { assert!(!diagnostics.contains(private)); }
    let mut off = provider();
    off["enabled"] = json!(false);
    configure(&h,&bot,&off).unwrap();
    assert!(require(&h,&bot,APP).is_err());
    call(json!({"action":"disconnect","appId":APP})).unwrap();
    assert!(configure(&h,&bot,&provider()).is_err());
    assert_eq!(call(json!({"action":"state"})).unwrap()["apps"],json!([]));
}

#[test]
fn omitted_flags_never_lift_a_denial_and_relink_cannot_change_tenant() {
    let (_dir,h,bot) = setup();
    let mut off = provider();
    off["enabled"] = json!(false);
    configure(&h,&bot,&off).unwrap();
    configure(&h,&bot,&provider()).unwrap();
    assert!(require(&h,&bot,APP).is_err());
    let mut on = provider();
    on["enabled"] = json!(true);
    configure(&h,&bot,&on).unwrap();
    panel(&h,&bot,json!({"action":"disconnect","appId":APP})).unwrap();
    panel(&h,&bot,json!({"action":"connectManual","region":"lark","appId":APP})).unwrap();
    assert!(require(&h,&bot,APP).is_err());
    let mut other = provider();
    other["tenant"] = json!("other");
    assert!(configure(&h,&bot,&other).is_err());
    configure(&h,&bot,&on).unwrap();
    assert!(require(&h,&bot,APP).is_ok());
}

#[test]
fn only_an_admitted_group_root_binds_and_a_group_host_prompt_has_no_callback() {
    let (_dir,h,bot) = setup();
    configure(&h,&bot,&provider()).unwrap();
    let e = event(&bot,"oc_room/om_root","om_root");
    assert!(!bound(&h,&e).unwrap());
    assert!(matches!(h.receive(&e,&e,NOW,Gate::Ready).unwrap(),Ack::Received(_)));
    assert!(bound(&h,&event(&bot,e.thread,"om_follow")).unwrap());
    assert!(!bound(&h,&event(&bot,"oc_else/om_root","om_follow")).unwrap());
    let note = prompt_card(true,true,"private-id","private-summary",&[("allow","private-label")]);
    for private in ["private","callback","optionId","promptId"] {
        assert!(!note.to_string().contains(private));
    }
    assert_eq!(h.membership("team",&Owner,"alice",false,1).unwrap_err().code, "room_changed");
    h.membership("team",&Owner,"alice",false,h.test_room_revision("team")).unwrap();
    assert!(!bound(&h,&e).unwrap());
}

#[test]
fn a_tap_requires_the_current_grant_card_chat_and_call_and_cannot_be_replayed() {
    let (_dir,h,bot) = setup();
    configure(&h,&bot,&provider()).unwrap();
    principals(&h,&bot,APP,&[("ou_alice".into(),"alice".into())]).unwrap();
    let e = event(&bot,"oc_dm","om_start");
    h.receive(&e,&e,NOW,Gate::Ready).unwrap();
    let p = Prompt { id:"p1",room:e.room,session:"session",generation:1,policy:1,
        arguments:"args",expires:e.expires };
    h.ask(&p).unwrap();
    bind_prompt(&h,&e,"om_card",&p,true,&["allow","deny"]).unwrap();
    let card = CardAction {message:"om_card".into(),chat:"oc_dm".into(),operator:"ou_alice".into(),
        choice:Choice::Answer{prompt_id:"p1".into(),option_id:"allow".into()}};
    let mut callback = event(&bot,"oc_dm","ev_1");
    callback.actor.grant_revision = 2;
    assert!(!tap(&h,&callback,&card,NOW).unwrap());
    callback.actor.grant_revision = 1;
    callback.thread = "oc_another";
    assert!(!tap(&h,&callback,&card,NOW).unwrap());
    callback.thread = "oc_dm";
    assert!(tap(&h,&callback,&card,NOW).unwrap());
    assert!(!tap(&h,&callback,&card,NOW).unwrap());
    assert!(h.consume(&p,NOW).unwrap());
    assert!(!h.consume(&p,NOW).unwrap());
}

#[test]
fn stop_only_withdraws_the_current_bound_reply_and_notice_is_throttled_per_sender() {
    let (_dir,h,bot) = setup();
    configure(&h,&bot,&provider()).unwrap();
    principals(&h,&bot,APP,&[("ou_alice".into(),"alice".into())]).unwrap();
    let e = event(&bot,"oc_dm","om_start");
    h.receive(&e,&e,NOW,Gate::Ready).unwrap();
    bind_status(&h,&e,"om_status").unwrap();
    let card = CardAction {message:"om_status".into(),chat:"oc_dm".into(),operator:"ou_alice".into(),
        choice:Choice::Stop{external_id:format!("{APP}:oc_dm")}};
    let callback = event(&bot,"oc_dm","ev_2");
    assert!(tap(&h,&callback,&card,NOW).unwrap());
    assert!(!tap(&h,&callback,&card,NOW).unwrap());
    assert_eq!(h.answer(&e,&e,NOW, |_| panic!("stopped")).unwrap(),crate::outbox::Reply::NotSent);
    assert!(take_notice(&h,&e,false,NOW).unwrap());
    assert!(!take_notice(&h,&e,false,NOW+1).unwrap());
    assert!(take_notice(&h,&e,false,NOW+3_600_000).unwrap());
}
