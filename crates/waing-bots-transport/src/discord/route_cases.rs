use super::*;

const APP: &str = "300000000000000001";
const GUILD: &str = "100000000000000001";
const OTHER: &str = "100000000000000002";
const CHANNEL: &str = "400000000000000001";
const PARENT: &str = "400000000000000002";
const USER: &str = "200000000000000001";
const PEER: &str = "200000000000000002";

fn bound(guild: Option<&str>) -> Discord {
    let mut p = Discord::new("fixture",APP,guild,CHANNEL,&[USER],Origin::Loopback(1)).unwrap();
    assert!(p.bind_revision(3));
    p
}

fn inspect(p: &Discord, channel: Value) -> Result<Option<String>, PollError> {
    p.inspect(|path| match path {
        "/api/v10/users/@me" => Ok(json!({"id":APP,"bot":true})),
        _ if path == format!("/api/v10/channels/{CHANNEL}") => Ok(channel.clone()),
        _ => panic!("unexpected Discord request"),
    })
}

#[test]
fn dm_is_one_verified_recipient_and_never_a_guild_or_group_chat() {
    assert!(Discord::new("fixture",APP,None,CHANNEL,&[USER,PEER],OFFICIAL).is_none());
    assert!(Discord::new("fixture",APP,Some(GUILD),CHANNEL,&[USER,USER],OFFICIAL).is_none());
    let p = bound(None);
    let dm = json!({"id":CHANNEL,"type":1,"recipients":[{"id":USER}]});
    assert_eq!(inspect(&p,dm.clone()),Ok(None));
    for (field,value) in [
        ("id",json!(PARENT)), ("guild_id",json!(GUILD)), ("type",json!(3)),
        ("recipients",json!([{"id":PEER}])), ("recipients",json!([{"id":USER},{"id":PEER}])),
        ("recipients",json!([{"id":USER,"bot":true}])),
    ] {
        let mut bad = dm.clone();
        bad[field] = value;
        assert_eq!(inspect(&p,bad),Err(PollError::Unauthorized));
    }
}

#[test]
fn thread_verification_never_changes_parent_guild_or_channel() {
    let mut p = bound(Some(GUILD));
    assert_eq!(inspect(&p,json!({"id":CHANNEL,"type":0,"guild_id":GUILD})),Ok(None));
    let thread = json!({"id":CHANNEL,"type":11,"guild_id":GUILD,"parent_id":PARENT,
        "thread_metadata":{"archived":false,"locked":false}});
    p.parent = inspect(&p,thread.clone()).unwrap();
    assert_eq!(p.parent.as_deref(),Some(PARENT));
    for (field,value) in [
        ("guild_id",json!(OTHER)), ("parent_id",json!(CHANNEL)), ("type",json!(0)),
        ("id",json!(PARENT)), ("parent_id",json!("400000000000000003")),
    ] {
        let mut bad = thread.clone();
        bad[field] = value;
        assert_eq!(inspect(&p,bad),Err(PollError::Unauthorized));
    }
    let mut archived = thread;
    archived["thread_metadata"]["archived"] = json!(true);
    assert!(inspect(&p,archived).is_err());
    assert_eq!(p.inspect(|_| Err(Unavailable)),Err(Unavailable));
    assert_eq!(p.inspect(|_| Ok(json!({"id":OTHER,"bot":true}))),Err(PollError::Unauthorized));
}

#[test]
fn revocation_behind_an_offered_message_never_advances_its_checkpoint() {
    for (kind, id, expected) in [
        ("GUILD_DELETE",GUILD,Revocation::Guild),
        ("THREAD_DELETE",CHANNEL,Revocation::Channel),
        ("CHANNEL_DELETE",PARENT,Revocation::Channel),
    ] {
        let mut p = bound(Some(GUILD));
        p.parent = Some(PARENT.to_owned());
        p.session = Some(Session { id:"session".into(),sequence:1 });
        p.pending = Some((2,Update { id:1,message:None }));
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = observed.clone();
        p.on_revocation(move |installation,scope| {
            record.lock().unwrap().push((installation.to_owned(),scope));
            true
        });
        let unrelated = json!({"s":3,"t":"THREAD_DELETE","d":{"guild_id":OTHER,"id":CHANNEL}});
        p.pending_control(&unrelated).unwrap();
        assert_eq!(p.session.as_ref().unwrap().sequence,1);
        let frame = json!({"s":4,"t":kind,"d":{"guild_id":GUILD,"id":id}});
        assert_eq!(p.pending_control(&frame),Err(PollError::Unauthorized));
        assert_eq!(*observed.lock().unwrap(),vec![(p.installation.clone(),expected)]);
        assert!(p.pending.is_none());
        assert_eq!(p.send(CHANNEL,"late"),Sent::Refused);
    }
}

#[test]
fn a_guild_outage_holds_replies_until_the_same_guild_recovers() {
    let mut p = bound(Some(GUILD));
    p.session = Some(Session {id:"session".into(),sequence:1});
    let outage = json!({"s":2,"t":"GUILD_DELETE","d":{"id":GUILD,"unavailable":true}});
    assert_eq!(p.dispatch(&outage,0),Err(Unavailable));
    assert_eq!(p.session.as_ref().unwrap().sequence,2);
    assert_eq!(p.send(CHANNEL,"late"),Sent::NotSent);
    p.dispatch(&json!({"s":3,"t":"GUILD_CREATE","d":{"id":OTHER}}),0).unwrap();
    assert!(p.unavailable);
    p.dispatch(&json!({"s":4,"t":"GUILD_CREATE","d":{"id":GUILD}}),0).unwrap();
    assert!(!p.unavailable);
    assert!(!p.revoked);
}

#[test]
fn revoked_guard_and_failed_withdrawal_cannot_be_bypassed_by_replay() {
    let mut p = bound(Some(GUILD));
    p.on_delivery(|_| false);
    assert_eq!(p.current(),Err(Unavailable));
    p.on_revocation(|_,_| false);
    p.revoke(Revocation::Guild);
    assert_eq!(p.current(),Err(Unavailable));
    assert_eq!(p.outstanding,Some(Revocation::Guild));
    p.on_revocation(|_,_| true);
    assert_eq!(p.current(),Err(PollError::Unauthorized));
    assert_eq!(p.outstanding,None);
    assert_eq!(p.send(CHANNEL,"late"),Sent::Refused);
}

#[test]
fn mismatched_ready_never_grants_delivery() {
    let mut p = bound(Some(GUILD));
    let ready = json!({"t":"READY","s":1,"d":{"user":{"id":OTHER,"bot":true},"session_id":"mismatch"}});
    assert_eq!(p.dispatch(&ready,0),Err(PollError::Unauthorized));
    assert_eq!(p.current(),Err(PollError::Unauthorized));
    assert_eq!(p.send(CHANNEL,"late"),Sent::Refused);
}
