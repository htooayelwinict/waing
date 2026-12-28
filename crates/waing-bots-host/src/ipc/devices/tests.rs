use crate::{Host, Result, ipc, turns::Audience::Owner, share_devices::{Grant, Computer},
    pairing::{Answer, Mobile, PhoneHost, Revoked, Roster, Share}};
use serde_json::{Value,json};

fn bot(h: &Host, name: &str) -> String {
    h.roster_change("local", json!({"action":"bots.create","target":"local",
        "operation_id":format!("make-{name}"),"name":name})).unwrap()["bot"]["id"]
        .as_str().unwrap().to_owned()
}

fn call(h: &Host, bot: &str, q: Value) -> Result<Value> {
    let q = json!({"panel":"devices","roster":h.roster_id,"bot":bot,"request":q});
    ipc::panel(h,&q,None,&ipc::telegram::State::default()).map(|v| v["data"].clone())
}

#[test]
fn device_snapshot_and_revoke_stay_on_the_selected_bot_and_never_publish_keys() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let a = bot(&h,"Atlas");
    let b = bot(&h,"Iris");
    h.sharing(&Owner,true,true).unwrap();
    let invite = h.share_add(&Owner,&a,&["a@example.org"],1).unwrap();
    h.share_resolve(&a,&invite[0].share_id,"a@example.org","alice",None).unwrap();
    let share = h.grant_bot_share(&Owner,&a,"alice").unwrap();
    let Grant::Key(parent) = h.admit_share_computer(&a,"alice","public-computer").unwrap()
        else { panic!() };
    let mut computer = Computer { device:&parent,child:false,workspace_view:true };
    assert!(h.paired_provision(&computer,&share,"public-phone").is_err());
    computer.workspace_view = false;
    let Grant::Key(phone) = h.paired_provision(&computer,&share,"public-phone").unwrap()
        else { panic!() };
    let list = call(&h,&a,json!({"action":"list"})).unwrap();
    assert_eq!(list["devices"].as_array().unwrap().len(),2);
    assert!(!list.to_string().contains("public-"));
    assert_eq!(call(&h,&b,json!({"action":"list"})).unwrap()["devices"],json!([]));
    let revoke = json!({"action":"revoke","deviceId":phone});
    assert_eq!(call(&h,&b,revoke.clone()).unwrap()["revoked"],false);
    assert_eq!(call(&h,&a,revoke.clone()).unwrap()["revoked"],true);
    assert_eq!(call(&h,&a,revoke).unwrap()["revoked"],false);
    assert_eq!(h.paired_provision(&computer,&share,"public-phone").unwrap(),Grant::Refused);
    let next = call(&h,&a,json!({"action":"list","cursor":list["cursor"]})).unwrap();
    assert_eq!(next["reset"],true);
    assert_eq!(next["devices"].as_array().unwrap().len(),1);
    for q in [
        json!({"action":"list","public":"x"}),json!({"action":"list","parent":parent}),
        json!({"action":"provision","shareId":share}),json!({"action":"accept","shareId":share}),
        json!({"action":"rosters","scope":"account","pairing":"forged"}),
    ] {
        assert!(call(&h,&a,q).is_err());
    }
}

struct Link { online: bool }
impl PhoneHost for Link {
    type Offer = ();
    fn final_answers(&self) -> bool { true }
    fn provision(&mut self, _: &str, _: &str) -> Answer<()> {
        Answer::Key("device-key".into(),())
    }
    fn end(&mut self, _: &str, _: &str) -> Revoked {
        if self.online { Revoked::Ended } else { Revoked::Failed }
    }
}

#[test]
fn offline_phone_removal_is_durable_and_drains_only_on_the_pinned_machine() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let b = bot(&h,"Atlas");
    h.sharing(&Owner,true,true).unwrap();
    h.apply_shares(&Owner,&[Share{id:"share",host_key:Some("host-key"),ready:false}]).unwrap();
    let mut mobile = Mobile {device:"phone",delegated:true};
    assert!(h.mobile_shares(&mobile).is_err());
    mobile.delegated = false;
    assert_eq!(h.mobile_shares(&mobile).unwrap()["requests"][0]["shareId"],"share");
    assert!(h.mobile_answer(&mobile,"share",true).unwrap());
    let mut link = Link{online:false};
    assert!(h.mobile_provision(&mobile,"share","phone-public","wrong",&mut link).is_err());
    h.mobile_provision(&mobile,"share","phone-public","host-key",&mut link).unwrap();
    let list = json!({"action":"shares","scope":"account"});
    let view = call(&h,&b,list.clone()).unwrap().to_string();
    for hidden in ["host-key","device-key","phone-public"] { assert!(!view.contains(hidden)); }
    call(&h,&b,json!({"action":"forgetPhone","scope":"account","phoneId":"phone"})).unwrap();
    assert!(h.mobile_shares(&mobile).is_err());
    assert_eq!(h.end_removed("share",Some("host-key"),&mut link).unwrap(),1);
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    assert_eq!(call(&h,&b,list).unwrap()["pendingRevocations"],1);
    link.online = true;
    assert_eq!(h.end_removed("share",Some("wrong"),&mut link).unwrap(),1);
    assert_eq!(h.end_removed("share",Some("host-key"),&mut link).unwrap(),0);
}

#[test]
fn a_lost_cursor_reloads_the_current_pairing_only_and_keeps_offline_distinct_from_empty() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let b = bot(&h,"Atlas");
    let read = |pairing: &str,bots| h.remember_rosters(&[Roster{server:"server",pairing,bots}],true).unwrap();
    let q = json!({"action":"rosters","scope":"account","cursor":"lost"});
    read("pair-one",Some(vec!["bot-a".into()]));
    read("pair-one",None);
    let cached = call(&h,&b,q.clone()).unwrap();
    assert_eq!(cached["reset"],true);
    assert_eq!(cached["servers"][0]["unreachable"],true);
    assert_eq!(cached["servers"][0]["bots"],json!(["bot-a"]));
    assert!(!cached.to_string().contains("pair-one"));
    read("pair-two",None);
    assert!(call(&h,&b,q.clone()).unwrap()["servers"][0]["bots"].is_null());
    read("pair-two",Some(vec![]));
    assert_eq!(call(&h,&b,q).unwrap()["servers"][0]["bots"],json!([]));
}


#[test]
fn revoked_device_and_stale_inventory_cursor_never_select_a_replacement_target() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let a = bot(&h,"Atlas");
    let read = |pairing: &str, bots| h.remember_rosters(&[Roster{server:"server",pairing,bots}],true).unwrap();
    read("pair-one",Some(vec!["atlas".into()]));
    let first = call(&h,&a,json!({"action":"rosters","scope":"account"})).unwrap();
    read("pair-two",Some(vec!["iris".into()]));
    let stale = call(&h,&a,json!({"action":"rosters","scope":"account","cursor":first["cursor"]})).unwrap();
    assert_eq!(stale["reset"],true);
    assert_eq!(stale["servers"][0]["bots"],json!(["iris"]));
    assert!(call(&h,&a,json!({"action":"rosters","scope":"account","environmentId":"other"})).unwrap()["servers"].as_array().unwrap().is_empty());
}
