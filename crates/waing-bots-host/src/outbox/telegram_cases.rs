use super::*;
use crate::{ingress::Gate,turns::Audience::Owner};

fn queue(h:&Host, body:&str) -> Event<'static> {
    h.create_room("room","b").unwrap();
    h.sharing(&Owner,true,true).unwrap();
    h.membership("room",&Owner,"p",true,0).unwrap();
    let e=Event{actor:waing_bots_wire::Actor{bot:"b".into(),host:"machine".into(),origin:"telegram".into(),
        person:"p".into(),policy_revision:1,role:"member".into(),tenant:"team".into(),grant_revision:1},
        room:"room",account:"acct",installation:"app",device:"d",thread:"-42#4",id:"-42:4",
        body:"question",expires:20000};
    h.receive(&e,&e,1,Gate::Ready).unwrap();
    assert_eq!(h.answer(&e,&e,2,|_|Some(body.to_owned())).unwrap(),Reply::Held);
    e
}

#[test]
fn telegram_restarts_at_first_unconfirmed_chunk_and_never_replays_unknown() {
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let prefix="😀".repeat(2048);
    let e=queue(&h,&format!("{prefix}tail"));
    let mut sent=Vec::new();
    let (_,err)=h.drain_replies(&e,3,|p|{
        sent.push((p.thread.clone(),p.body.clone()));
        if sent.len()==1 {Submission::Accepted("-42:5".into())} else {Submission::Held(String::new())}
    });
    assert!(err.is_none());
    assert_eq!(sent,vec![("-42#4".to_owned(),prefix),("-42".to_owned(),"tail".to_owned())]);
    drop(h);
    let h=crate::open(dir.path()).unwrap();
    let (out,err)=h.drain_replies(&e,4,|p|{
        assert_eq!(p.body,"tail");
        assert_eq!(p.thread,"-42");
        Submission::Unknown
    });
    assert!(err.is_none());
    assert_eq!(out,vec![(1,Reply::Unknown)]);
    assert!(h.drain_replies(&e,5,|_|panic!("duplicate")).0.is_empty());
    assert_eq!(h.confirm_reply(&e,"-42:5").unwrap(),Reply::Denied);
    assert_eq!(h.confirm_reply(&e,"-42:6").unwrap(),Reply::Delivered("-42:6".into()));
}

#[test]
fn telegram_chunk_checks_membership_again_after_every_receipt() {
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let e=queue(&h,&"a".repeat(4097));
    let (out,err)=h.drain_replies(&e,3,|p|{
        assert_eq!(p.body.len(),4096);
        h.membership("room",&Owner,"p",false,h.test_room_revision("room")).unwrap();
        Submission::Accepted("-42:5".into())
    });
    assert!(err.is_none());
    assert_eq!(out,vec![(1,Reply::Denied)]);
}

#[test]
fn telegram_confirming_an_uncertain_prefix_only_releases_remaining_text() {
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let e=queue(&h,&"x".repeat(4097));
    h.drain_replies(&e,3,|_|Submission::Unknown);
    assert_eq!(h.confirm_reply(&e,"-42:8").unwrap(),Reply::Held);
    let (rows,err)=h.drain_replies(&e,4,|p|{
        assert_eq!(p.body,"x");
        Submission::Accepted("-42:9".into())
    });
    assert!(err.is_none());
    assert_eq!(rows,vec![(1,Reply::Delivered("-42:9".into()))]);
}

#[test]
fn late_telegram_confirmation_after_a_lost_handoff_only_delivers_a_final_chunk() {
    for accepted in 0..=2 {
        let dir=crate::test_profile();
        let h=crate::open(dir.path()).unwrap();
        let e=queue(&h,&"a".repeat(8193));
        let mut sent=0;
        let lost=std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            h.drain_replies(&e,3,|_| {
                if sent==accepted {panic!("lost after dispatch");}
                sent+=1;
                Submission::Accepted(format!("-42:{sent}"))
            })
        }));
        assert!(lost.is_err());
        drop(h);
        let h=crate::open(dir.path()).unwrap();
        let (rows,err)=h.drain_replies(&e,e.expires,|_|panic!("uncertain send retried"));
        assert!(err.is_none() && rows.is_empty());
        let rows=h.reply_records(&e).unwrap();
        assert_eq!(rows[0].reply,Reply::Unknown);
        assert!(rows[0].text.is_none());
        drop(h);
        let h=crate::open(dir.path()).unwrap();
        assert_eq!(h.confirm_reply(&e,"-41:3").unwrap(),Reply::Denied);
        if accepted>0 {assert_eq!(h.confirm_reply(&e,"-42:1").unwrap(),Reply::Denied);}
        let expected=if accepted==2 {Reply::Delivered("-42:3".into())} else {Reply::Expired};
        assert_eq!(h.confirm_reply(&e,"-42:3").unwrap(),expected);
        assert_eq!(h.reply_records(&e).unwrap()[0].reply,expected);
        assert!(h.drain_replies(&e,e.expires+1,|_|panic!("expired suffix retried")).0.is_empty());
    }
}

#[test]
fn purged_legacy_telegram_send_without_proof_of_finality_stays_unknown() {
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let e=queue(&h,&"a".repeat(4097));
    h.records(|t|{
        t.execute("UPDATE bot_replies SET state='unknown',text=NULL",[]).map_err(db)?;
        Ok(())
    }).unwrap();
    assert_eq!(h.confirm_reply(&e,"-42:7").unwrap(),Reply::Denied);
    assert_eq!(h.reply_records(&e).unwrap()[0].reply,Reply::Unknown);
}
