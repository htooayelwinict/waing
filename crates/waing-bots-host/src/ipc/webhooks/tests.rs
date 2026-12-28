use super::*;
use crate::{ipc,session_adapter::EXECUTOR,turns::Audience};
use std::{cell::RefCell,collections::HashMap};

const HOOK: &str = "wh_7Kx2pQ9mZbV4tL1r";
const NOW: i64 = 1_800_000_000_000;
// The same public, independently signed bytes as waing-bots-transport/tests/webhook.rs.
const FIXTURE: &str = "whsec_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
fn signed() -> Signed<'static> {
    Signed { id:"call_0123456789abcdefABCD",timestamp:"1800000000",
        signature:"v1,VO2giuplFI5OFU/aPqERuEU6FlxgqLmCQ3mfSqwg0s0=",body:br#"{"action":"opened"}"# }
}

#[derive(Default)]
struct Keys(RefCell<HashMap<String,String>>);

impl OwnerVault for Keys {
    fn create(&self, slot: &str, material: Material<'_>) -> Result<()> {
        let value = match material {
            Material::Access => format!("fixture-access-{slot}"),
            Material::Standard(Some(s)) => s.into(),
            Material::Standard(None) => FIXTURE.into(),
        };
        self.0.borrow_mut().entry(slot.into()).or_insert(value);
        Ok(())
    }
    fn read(&self, slot: &str) -> Result<String> {
        self.0.borrow().get(slot).cloned().ok_or_else(denied)
    }
    fn authenticates(&self, slot: &str, supplied: &str) -> Result<bool> {
        Ok(self.read(slot)?==supplied)
    }
}

fn call(h: &Host, bot: &str, mut request: Value) -> Result<Value> {
    if request["action"]!="list" { request["hookId"] = json!(HOOK); }
    let q = json!({"bot":bot,"roster":h.roster_id,"panel":"webhooks","request":request});
    ipc::panel(h,&q,None,&ipc::telegram::State::default()).map(|v| v["data"].clone())
}

fn fixture(keys: &Keys, filters: Value) -> (tempfile::TempDir,Host,String,String,String) {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let bot = h.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":"create","name":"Atlas"})).unwrap()["bot"]["id"].as_str().unwrap().to_owned();
    h.chats(&bot,Audience::Owner).home(EXECUTOR).unwrap();
    let q = json!({"panel":"schedules","bot":bot,"roster":h.roster_id,"request":{
        "action":"create","name":"Inbound","prompt":"Review","rrule":"FREQ=DAILY"}});
    let rule = ipc::panel(&h,&q,None,&ipc::telegram::State::default()).unwrap()
        ["data"]["automation"]["id"].as_str().unwrap().to_owned();
    let service = Webhooks::new(&h,keys);
    service.install(&bot,HOOK,&rule,&filters).unwrap();
    assert!(service.install(&bot,"wh_1234567890abcdef",&rule,&filters).is_err());
    let mut key = String::new();
    service.reveal(&bot,HOOK,|value| key=value.into()).unwrap();
    assert!(!key.is_empty());
    (dir,h,bot,rule,key)
}

#[test]
fn exact_bytes_and_sender_are_verified_before_the_only_durable_trigger() {
    let keys = Keys::default();
    let (dir,h,bot,rule,key) = fixture(&keys,json!({"where":[{"path":"body.action","op":"=","values":["opened"]}]}));
    let s = Webhooks::new(&h,&keys);
    s.secret(&bot,HOOK,"set",Some(FIXTURE),|_| panic!("pasted secret disclosed")).unwrap();
    let altered = Signed { body:br#"{"action": "opened"}"#,..signed() };
    assert!(s.receive_at(HOOK,&key,Incoming::Standard(&altered),NOW).is_err());
    assert!(s.receive_at(HOOK,&key,Incoming::KeyOnly("one",signed().body),NOW).is_err());
    assert!(s.receive_at(HOOK,"wrong",Incoming::Standard(&signed()),NOW).is_err());
    let id = s.receive_at(HOOK,&key,Incoming::Standard(&signed()),NOW).unwrap();
    assert_eq!(s.receive_at(HOOK,&key,Incoming::Standard(&signed()),NOW+1).unwrap(),id);
    let run = s.dispatch(HOOK,&id).unwrap();
    assert_eq!(h.history(run).unwrap().0,1);
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    let s = Webhooks::new(&h,&keys);
    assert_eq!(s.dispatch(HOOK,&id).unwrap(),run);
    assert_eq!(h.history(run).unwrap().0,1);
    let events: i64 = h.connection().unwrap().query_row(
        "SELECT count(*) FROM events WHERE rule=? AND key=?",params![rule,id],|r| r.get(0)).unwrap();
    assert_eq!(events,1);
    assert_eq!(call(&h,&bot,json!({"action":"check"})).unwrap()["matched"],1);
    assert_eq!(call(&h,&bot,json!({"action":"check","filters":{"textContains":"closed"}}))
        .unwrap()["unmatched"],1);
    for action in ["reveal","rotate","secret"] {
        assert!(call(&h,&bot,json!({"action":action})).is_err());
    }
    assert!(s.reveal(&"b".repeat(32),HOOK,|_| panic!("foreign reveal")).is_err());
    for action in ["card","calls","list"] {
        let data = call(&h,&bot,json!({"action":action})).unwrap().to_string();
        assert!(!data.contains(&key) && !data.contains(FIXTURE));
    }
}

#[test]
fn key_only_has_one_target_and_rotation_cannot_revive_pending_calls() {
    let keys = Keys::default();
    let (_dir,h,bot,rule,key) = fixture(&keys,json!({}));
    let s = Webhooks::new(&h,&keys);
    let raw = br#"{"actor":"owner","automationId":"foreign","url":"https://sender.example/private"}"#;
    let receive = |id,at| s.receive_at(HOOK,&key,Incoming::KeyOnly(id,raw),at);
    let first = receive("one",NOW).unwrap();
    let run = s.dispatch(HOOK,&first).unwrap();
    let saved: String = h.connection().unwrap().query_row("SELECT rule FROM histories WHERE id=?",
        [run],|r| r.get(0)).unwrap();
    assert_eq!(saved,rule);
    assert!(s.receive_at(HOOK,&key,Incoming::KeyOnly("one",b"{}"),NOW).is_err());
    let text = call(&h,&bot,json!({"action":"call","callId":first})).unwrap().to_string();
    assert!(!text.contains("sender.example"));
    s.rotate_at(&bot,HOOK,"keep",false,NOW).unwrap();
    let pending = receive("two",NOW+DAY-1).unwrap();
    assert!(receive("three",NOW+DAY).is_err());
    let changed = s.rotate_at(&bot,HOOK,"stop",true,NOW+DAY).unwrap();
    assert_eq!(changed["cancelledCalls"],1);
    assert_eq!(s.rotate_at(&bot,HOOK,"stop",true,NOW+DAY).unwrap(),changed);
    assert!(s.rotate_at(&bot,HOOK,"stop",false,NOW+DAY).is_err());
    assert!(s.dispatch(HOOK,&pending).is_err());
    assert_eq!(s.dispatch(HOOK,&first).unwrap(),run);
    assert_eq!(call(&h,&bot,json!({"action":"card"})).unwrap()["keyGeneration"],3);
}

#[test]
fn an_expired_missing_slot_does_not_block_current_key_receipts() {
    let keys=Keys::default();
    let (_dir,h,bot,_,previous)=fixture(&keys,json!({}));
    let hooks=Webhooks::new(&h,&keys);
    hooks.rotate_at(&bot,HOOK,"overlap",false,NOW).unwrap();
    let mut current=String::new();
    hooks.reveal(&bot,HOOK,|value|current=value.into()).unwrap();
    // A custom vault can use non-hex keys. Expiry must not make them visible.
    let note=json!({"note":previous}).to_string();
    let before=hooks.receive_at(HOOK,&current,Incoming::KeyOnly("before",note.as_bytes()),NOW+DAY).unwrap();
    let inspect=|id:&str|call(&h,&bot,json!({"action":"call","callId":id})).unwrap()["text"].clone();
    assert_eq!(inspect(&before),"Webhook body not retained");
    keys.0.borrow_mut().retain(|_,value|value.as_str()!=previous.as_str());
    let receive=|key:&str|hooks.receive_at(HOOK,key,Incoming::KeyOnly("after",b"{}"),NOW+DAY);
    assert!(receive(&previous).is_err());
    let id=receive(&current).unwrap();
    assert_eq!(receive(&current).unwrap(),id);
    assert_eq!(inspect(&id),"Webhook body not retained");
    assert_eq!(hooks.pending(HOOK).unwrap(),vec![before,id]);
}

#[test]
fn samples_pause_delete_and_filters_are_scoped_and_fail_closed() {
    let keys = Keys::default();
    let (_dir,h,bot,_,key) = fixture(&keys,json!({"textContains":"refund"}));
    let s = Webhooks::new(&h,&keys);
    let ignored = s.receive_at(HOOK,&key,Incoming::KeyOnly("ignored",b"{}"),NOW).unwrap();
    assert!(s.dispatch(HOOK,&ignored).is_err());
    let sample = json!({"action":"sample","operationId":"test"});
    let previous = call(&h,&bot,sample.clone()).unwrap();
    assert_eq!(previous,call(&h,&bot,sample.clone()).unwrap());
    call(&h,&bot,json!({"action":"pause","paused":true})).unwrap();
    assert!(call(&h,&bot,json!({"action":"sample","operationId":"other"})).is_err());
    assert!(s.receive_at(HOOK,&key,Incoming::KeyOnly("other",b"{}"),NOW).is_err());
    call(&h,&bot,json!({"action":"delete"})).unwrap();
    assert!(call(&h,&bot,sample).is_err());
    assert!(s.reveal(&bot,HOOK,|_| panic!("deleted hook")).is_err());
    assert_eq!(call(&h,&bot,json!({"action":"list"})).unwrap()["hooks"],json!([]));
}

#[test]
fn verified_composio_events_share_rule_filter_and_one_durable_scheduler_reservation() {
    let keys = Keys::default();
    let (_dir,h,bot,_,_) = fixture(&keys,json!({"textContains":"issue"}));
    h.lifecycle(|t| available(t,&bot,HOOK)).unwrap();
    let send = |id:&str,payload:Value| h.lifecycle(|t| composio_event(t,&bot,HOOK,id,&payload,NOW));
    assert_eq!(send("one",json!({"what":"other"})).unwrap()["state"],"ignored");
    let payload = json!({"what":"ISSUE","callback":"https://private.example"});
    let first = send("two",payload.clone()).unwrap();
    assert_eq!(send("two",payload).unwrap(),first);
    assert_eq!(first["state"],"delivered");
    assert_eq!(h.history(first["runId"].as_i64().unwrap()).unwrap().0,1);
    assert_eq!(send("two",json!({"what":"changed"})).unwrap_err().code,"operation_conflict");
    assert!(h.lifecycle(|t| available(t,&"a".repeat(32),HOOK)).is_err());
    call(&h,&bot,json!({"action":"pause","paused":true})).unwrap();
    assert!(h.lifecycle(|t| available(t,&bot,HOOK)).is_err());
    assert!(send("new",json!({"what":"issue"})).is_err());
}

#[test]
fn signing_secret_generation_is_once_and_untrusted_content_is_withheld() {
    let keys = Keys::default();
    let (_dir,h,bot,_,key) = fixture(&keys,json!({}));
    let s = Webhooks::new(&h,&keys);
    let body = json!({"value":key}).to_string();
    let id = s.receive_at(HOOK,&key,Incoming::KeyOnly("private",body.as_bytes()),NOW).unwrap();
    assert_eq!(call(&h,&bot,json!({"action":"call","callId":id})).unwrap()["text"],
        "Webhook body not retained");
    assert!(s.secret(&bot,HOOK,"bad",Some("not-standard"),|_| panic!("invalid key")).is_err());
    let mut observed = 0;
    for _ in 0..2 {
        s.secret(&bot,HOOK,"generate",None,|value| {
            assert!(value==FIXTURE);
            observed+=1;
        }).unwrap();
    }
    assert_eq!(observed,1);
    assert!(s.secret(&bot,HOOK,"generate",Some(FIXTURE),|_| panic!("replay changed")).is_err());
    let stored: bool = h.connection().unwrap().query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_webhook_calls WHERE view IS NOT NULL AND instr(view,?))",
        [&key],|r| r.get(0)).unwrap();
    assert!(!stored);
}

#[test]
fn paths_arity_and_case_follow_the_orca_matcher() {
    let view = json!({"headers":{},"body":{"a":[{"value":3}],"label":"Approved","missing":null}});
    let filters = json!({"where":[{"path":"body.a[0].value","op":"=","values":["3.0"]},
        {"path":"body.missing","op":"!exists"},{"path":"body.label","op":"contains","values":["PROV"]}],
        "subjectFrom":"body.label","subject":"approved"});
    filters::validate(&filters).unwrap();
    assert!(filters::matches(&filters,&view));
    let whole = json!({"textContains":"\"approved\""});
    assert!(!filters::matches(&whole,&json!({"body":"Approved"})));
    for bad in [
        json!({"where":[{"path":"body.x","op":"in","values":[]}]}),
        json!({"where":[{"path":"body.x","op":"exists","values":["1"]}]}),
        json!({"pick":["body.constructor"]}), json!({"subject":"alone"}),
    ] { assert!(filters::validate(&bad).is_err()); }
}

#[test]
fn local_vault_requires_private_single_link_slots_and_survives_restart() {
    use std::os::unix::fs::{PermissionsExt,symlink};
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let vault=local::Vault(&h);
    let slot="a".repeat(48);
    assert!(vault.create("../slot",Material::Access).is_err());
    vault.create(&slot,Material::Access).unwrap();
    let key=vault.read(&slot).unwrap();
    assert_eq!(key.len(),64);
    assert!(vault.authenticates(&slot,&key).unwrap());
    assert!(!vault.authenticates(&slot,&"a".repeat(64)).unwrap());
    assert!(vault.create(&slot,Material::Access).is_err());
    let signing="b".repeat(48);
    vault.create(&signing,Material::Standard(None)).unwrap();
    assert!(waing_bots_transport::webhook::valid_secret(&vault.read(&signing).unwrap()));
    drop(h);
    let h=crate::open(dir.path()).unwrap();
    let vault=local::Vault(&h);
    assert!(vault.authenticates(&slot,&key).unwrap());
    let path=h.state.join(format!("webhook-{slot}.key"));
    let link=h.state.join(format!("webhook-{}.key","c".repeat(48)));
    symlink(&path,&link).unwrap();
    assert!(vault.read(&"c".repeat(48)).is_err());
    std::fs::remove_file(&link).unwrap();
    std::fs::hard_link(&path,&link).unwrap();
    assert!(vault.read(&slot).is_err());
    std::fs::remove_file(&link).unwrap();
    std::fs::set_permissions(&path,std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(vault.read(&slot).is_err());
}

#[test]
fn private_sender_cannot_request_admin_or_override_the_target_and_replays_one_run() {
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=h.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":"local-hook","name":"Atlas"})).unwrap()["bot"]["id"].as_str().unwrap().to_owned();
    h.chats(&bot,Audience::Owner).home(EXECUTOR).unwrap();
    let create=json!({"panel":"schedules","bot":bot,"roster":h.roster_id,"request":{
        "action":"create","name":"Inbound","prompt":"Review","rrule":"FREQ=DAILY"}});
    let rule=ipc::panel(&h,&create,None,&ipc::telegram::State::default()).unwrap()
        ["data"]["automation"]["id"].clone();
    let mut admin=json!({"action":"install","hookId":HOOK,"roster":h.roster_id,"bot":bot,
        "automationId":rule,"filters":{}});
    local::request(&h,true,&admin).unwrap();
    admin=json!({"action":"reveal","hookId":HOOK,"roster":h.roster_id,"bot":bot});
    assert!(local::request(&h,false,&admin).is_err());
    let key=local::request(&h,true,&admin).unwrap()["key"].clone();
    let mut incoming=json!({"action":"receive","hookId":HOOK,"key":key,"eventId":"one",
        "body":"{\"action\":\"opened\"}"});
    assert!(local::request(&h,true,&incoming).is_err());
    let receipt=local::request(&h,false,&incoming).unwrap();
    assert!(receipt["runId"].is_i64());
    assert!(!receipt.to_string().contains(key.as_str().unwrap()));
    assert_eq!(local::request(&h,false,&incoming).unwrap(),receipt);
    incoming["automationId"]=rule;
    assert!(local::request(&h,false,&incoming).is_err());
    incoming.as_object_mut().unwrap().remove("automationId");
    incoming["body"]=json!("{}");
    assert!(local::request(&h,false,&incoming).is_err());
    admin["roster"]=json!("different");
    assert!(local::request(&h,true,&admin).is_err());
}

#[test]
fn other_and_retired_keys_do_not_become_call_text_and_failed_reservations_roll_back() {
    let keys=Keys::default();
    let (_dir,h,bot,_,_)=fixture(&keys,json!({}));
    let vault=local::Vault(&h);
    let hooks=Webhooks::new(&h,&vault);
    // Replace the synthetic fixture's access key and retire it twice.
    let mut old=String::new();
    hooks.rotate(&bot,HOOK,"initial",true).unwrap();
    hooks.reveal(&bot,HOOK,|s|old=s.into()).unwrap();
    hooks.rotate(&bot,HOOK,"second",true).unwrap();
    hooks.rotate(&bot,HOOK,"third",true).unwrap();
    let mut key=String::new();
    hooks.reveal(&bot,HOOK,|s|key=s.into()).unwrap();
    let create=json!({"panel":"schedules","bot":bot,"roster":h.roster_id,"request":{
        "action":"create","name":"Another","prompt":"Review","rrule":"FREQ=DAILY"}});
    let rule=ipc::panel(&h,&create,None,&ipc::telegram::State::default()).unwrap()
        ["data"]["automation"]["id"].as_str().unwrap().to_owned();
    let other="wh_1234567890abcdef";
    hooks.install(&bot,other,&rule,&json!({})).unwrap();
    let mut another=String::new();
    hooks.reveal(&bot,other,|s|another=s.into()).unwrap();
    for (event,secret) in [("old",old),("other",another)]{
        let body=json!({"note":secret}).to_string();
        let id=hooks.receive(HOOK,&key,Incoming::KeyOnly(event,body.as_bytes())).unwrap();
        assert_eq!(call(&h,&bot,json!({"action":"call","callId":id})).unwrap()["text"],
            "Webhook body not retained");
    }
    let q=json!({"action":"receive","hookId":HOOK,"key":key,"eventId":"atomic","body":"{}"});
    h.connection().unwrap().execute_batch("CREATE TEMP TRIGGER block_receipt BEFORE UPDATE OF run
        ON bot_webhook_calls BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
    assert!(local::request(&h,false,&q).is_err());
    assert_eq!(hooks.pending(HOOK).unwrap().len(),2);
    h.connection().unwrap().execute_batch("DROP TRIGGER block_receipt").unwrap();
    let value=local::request(&h,false,&q).unwrap();
    assert_eq!(local::request(&h,false,&q).unwrap(),value);
}

#[test]
fn private_socket_reopens_and_replays_escaped_utf8_without_accepting_duplicate_fields() {
    use std::{io::{Read,Write},net::Shutdown,os::unix::net::UnixStream};
    let (dir,h,bot,_,_)=fixture(&Keys::default(),json!({}));
    let admin=json!({"action":"reveal","hookId":HOOK,"roster":h.roster_id,"bot":bot});
    drop(h);
    let exchange=|admin,document:&str|->Result<Value>{
        let (mut peer,channel)=UnixStream::pair().unwrap();
        peer.write_all(document.as_bytes()).unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        local::exchange(dir.path(),admin,channel)?;
        let mut reply=vec![];
        peer.read_to_end(&mut reply).unwrap();
        Ok(serde_json::from_slice(&reply).unwrap())
    };
    // Replace the fixture's in-memory key using the actual private vault.
    let mut rotate=admin.clone();
    rotate["action"]=json!("rotate");
    rotate["operationId"]=json!("rotate");
    rotate["stopNow"]=json!(true);
    exchange(true,&rotate.to_string()).unwrap();
    let key=exchange(true,&admin.to_string()).unwrap()["key"].clone();
    let body=json!({"note":"✓: \"quoted\" \\ end"}).to_string();
    let request=json!({"action":"receive","hookId":HOOK,"key":key,"eventId":"socket",
        "headers":{"x-id":"a"},"body":body}).to_string();
    let duplicate=request.replace(r#""x-id":"a""#,r#""x-id":"b","x-\u0069d":"a""#);
    assert!(exchange(false,&duplicate).is_err());
    assert!(exchange(false,&format!("{request}\n")).is_err());
    let receipt=exchange(false,&request.replace('✓',r"\u2713")).unwrap();
    assert_eq!(exchange(false,&request).unwrap(),receipt);
    let h=crate::open(dir.path()).unwrap();
    assert_eq!(h.history(receipt["runId"].as_i64().unwrap()).unwrap().0,1);
    assert_eq!(call(&h,&bot,json!({"action":"calls"})).unwrap()["calls"].as_array().unwrap().len(),1);
}

#[test]
fn sender_socket_refuses_admin_duplicate_keys_and_truncated_documents() {
    use std::{io::Write,net::Shutdown,os::unix::net::UnixStream};
    let dir=crate::test_profile();
    for bytes in [r#"{"action":"reveal","hookId":"wh_7Kx2pQ9mZbV4tL1r"}"#,
        r#"{"action":"reveal","action":"receive"}"#,r#"{"action":"receive""#] {
        let (mut peer,channel)=UnixStream::pair().unwrap();
        peer.write_all(bytes.as_bytes()).unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        assert!(local::exchange(dir.path(),false,channel).is_err());
    }
}

#[test]
fn envelope_filters_use_lowercase_public_headers_and_repeated_form_fields() {
    let keys=Keys::default();
    let (_dir,h,bot,_,key)=fixture(&keys,json!({"where":[
        {"path":"headers.Sentry-Hook-Resource","op":"=","values":["event_alert"]},
        {"path":"body.tag","op":"=","values":["two words"]}]}));
    let headers=json!({"Content-Type":"application/x-www-form-urlencoded; charset=utf-8",
        "Sentry-Hook-Resource":"event_alert","Cookie":"discard","X-Forwarded-For":"discard",
        "Authorization":"discard","X-Hub-Signature":"discard","X-Api-Key":"discard"});
    let clean=envelope::headers(Some(&headers)).unwrap();
    assert_eq!(clean.as_object().unwrap().len(),2);
    for bad in [json!({"x-a":"a","X-A":"b"}),json!({"a":"\r\n"}),json!({"x":false})] {
        assert!(envelope::headers(Some(&bad)).is_err());
    }
    let hooks=Webhooks::new(&h,&keys);
    let input=Incoming::KeyOnly("form",b"tag=one&tag=two+words&item=%E2%9C%93");
    let receipt=hooks.accept(HOOK,&key,input,&clean).unwrap();
    assert!(receipt["runId"].is_i64());
    let text=call(&h,&bot,json!({"action":"call","callId":receipt["callId"]})).unwrap();
    assert!(text["text"].as_str().unwrap().contains("two words"));
    assert!(!text.to_string().contains("discard"));
    assert!(envelope::body(&clean,b"name=%zz").is_err());
    assert_eq!(envelope::body(&json!({"content-type":"text/plain"}),b"Disk FULL").unwrap(),"Disk FULL");
    assert!(envelope::body(&json!({"content-type":"application/octet-stream"}),b"unknown").is_err());
}

#[test]
fn private_retirement_preserves_overlap_and_only_removes_tracked_files_after_commit() {
    use std::os::unix::fs::symlink;
    let keys=Keys::default();
    let (root,h,bot,_,_)=fixture(&keys,json!({}));
    let vault=local::Vault(&h);
    let hooks=Webhooks::new(&h,&vault);
    let current=||h.lifecycle(|t|Ok(load(t,Some(&bot),HOOK)?.access)).unwrap();
    hooks.rotate_at(&bot,HOOK,"local",true,NOW).unwrap();
    let first=current();
    hooks.rotate_at(&bot,HOOK,"overlap",false,NOW).unwrap();
    let second=current();
    let unrelated="e".repeat(48);
    vault.create(&unrelated,Material::Access).unwrap();
    assert_eq!(local::retire(&h,&bot,HOOK,NOW+DAY-1).unwrap(),0);
    assert!(vault.read(&first).is_ok());
    let path=h.state.join(format!("webhook-{first}.key"));
    let moved=h.state.join("moved-fixture");
    std::fs::rename(&path,&moved).unwrap();
    symlink(&moved,&path).unwrap();
    assert!(local::retire(&h,&bot,HOOK,NOW+DAY).is_err());
    assert!(path.is_symlink());
    std::fs::remove_file(&path).unwrap();
    vault.create(&first,Material::Access).unwrap();
    assert!(local::retire(&h,&bot,HOOK,NOW+DAY).is_err());
    assert!(path.is_file());
    std::fs::remove_file(&path).unwrap();
    std::fs::rename(&moved,&path).unwrap();
    assert_eq!(local::retire(&h,&bot,HOOK,NOW+DAY).unwrap(),1);
    assert!(!path.exists());
    assert!(vault.read(&second).is_ok());
    hooks.secret(&bot,HOOK,"sign",None,|_|{}).unwrap();
    call(&h,&bot,json!({"action":"delete"})).unwrap();
    drop(h);
    let h=crate::open(root.path()).unwrap();
    let admin=json!({"action":"retire","roster":h.roster_id,"bot":bot,"hookId":HOOK});
    assert!(local::request(&h,false,&admin).is_err());
    assert_eq!(local::request(&h,true,&admin).unwrap(),json!({"retired":2}));
    assert_eq!(local::request(&h,true,&admin).unwrap(),json!({"retired":0}));
    assert!(local::Vault(&h).read(&second).is_err());
    assert!(local::Vault(&h).read(&unrelated).is_ok());
}

#[test]
fn a_missing_local_slot_cannot_finish_enrollment() {
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let slot="f".repeat(48);
    let vault=local::Vault(&h);
    let file=vault.write_slot(&slot,Material::Access).unwrap();
    std::fs::remove_file(h.state.join(format!("webhook-{slot}.key"))).unwrap();
    assert!(vault.enrolled_identity(&slot,&file).is_err());
}
