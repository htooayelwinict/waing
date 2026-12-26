use super::*;
use super::coding::{Coding, Control, Grant, Outcome, Target};
use std::sync::{Mutex, atomic::{AtomicBool, Ordering}};

struct Driver<'a> {
    check: &'a (dyn Fn() -> Result<()> + Sync),
    apply: &'a (dyn Fn(Control<'_>) -> Result<Outcome> + Sync),
}

impl waing_core::runtime::Tools for Driver<'_> {
    fn workspace_identity(&self) -> std::result::Result<Option<[u8;32]>, waing_core::Error> {
        Ok(Some([7;32]))
    }
    fn authorize(&self, _: &Value) -> std::result::Result<(), String> {
        Err("unavailable".into())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> waing_core::r#loop::ToolResult {
        panic!("no tools")
    }
}

impl Coding for Driver<'_> {
    fn approve(&self, _: &Target) -> Result<Grant> {
        (self.check)()?;
        Ok(Grant { identity:[7;32], bases:vec!["a".repeat(40), "b".repeat(40)],
            branch:"topic".into(), checks:None, pull_request:None })
    }
    fn apply(&self, _: &Target, _: &str, command: Control<'_>) -> Result<Outcome> {
        (self.apply)(command)
    }
}

fn job(h: &Host, home: &str) -> delegation::Work {
    h.add_item(home, "item", "Fix totals", 1).unwrap();
    h.delegate("item", &Audience::Owner, "retained", 0).unwrap()
}

fn pending(h: &Host, bot: &str, op: &str) -> bool {
    h.lifecycle(|t| t.query_row("SELECT result IS NULL FROM work_controls WHERE bot=? AND op=?",
        [bot,op], |r| r.get(0)).map_err(db)).unwrap()
}

#[test]
fn revoked_grant_with_the_same_workspace_does_not_confirm_an_effect() {
    let (_dir, h, bot, home) = setup();
    let job = job(&h, &home);
    let revoked = AtomicBool::new(false);
    let driver = Driver {
        check:&|| if revoked.load(Ordering::SeqCst) { Err(fault("access_denied")) } else { Ok(()) },
        apply:&|_| {
            revoked.store(true,Ordering::SeqCst);
            Ok(Outcome::Steered)
        },
    };
    let context = h.coding_work(&bot,&job,&driver).unwrap();
    let op = "1".repeat(32);
    assert!(context.request(json!({"action":"steer","text":"check","operationId":op})).is_err());
    assert!(pending(&h,&bot,&op));
}

#[test]
fn changed_home_during_approval_or_dispatch_invalidates_the_bound_context() {
    for inspect in [true,false] {
        let (_dir, h, bot, home) = setup();
        let job = job(&h, &home);
        let ready = AtomicBool::new(false);
        let reset = || h.lifecycle(|t| {
            t.execute("UPDATE bot_chats SET home=0 WHERE id=?", [&home]).map_err(db)?;
            Ok(())
        });
        let driver = Driver {
            check:&|| if inspect && ready.load(Ordering::SeqCst) { reset() } else { Ok(()) },
            apply:&|_| { reset()?; Ok(Outcome::StopRequested) },
        };
        let context = h.coding_work(&bot,&job,&driver).unwrap();
        ready.store(true,Ordering::SeqCst);
        let op = "2".repeat(32);
        let request = if inspect { json!({"action":"inspect"}) }
            else { json!({"action":"stop","operationId":op}) };
        assert!(context.request(request).is_err());
        if !inspect { assert!(pending(&h,&bot,&op)); }
    }
}

#[test]
fn takeover_accepts_only_its_own_chat_and_reuses_it_after_an_unknown() {
    let (dir, h, bot, home) = setup();
    let job = job(&h, &home);
    let other = h.chats(&bot,Audience::Owner).side(EXECUTOR,EXECUTOR,&[],false).unwrap().id;
    let take = |n:usize| json!({"action":"takeOver","chat":"new","operationId":format!("{n:032x}")});
    let substitute = Driver { check:&|| Ok(()), apply:&|_| Ok(Outcome::TookOver(other.clone())) };
    assert!(h.coding_work(&bot,&job,&substitute).unwrap().request(take(1)).is_err());
    let sessions = Mutex::new(Vec::new());
    let driver = Driver {
        check:&|| Ok(()),
        apply:&|command| {
            let Control::TakeOver { home:None, new_chat:Some(open), .. } = command else { panic!() };
            let session = open()?;
            assert_ne!(session, other);
            assert_eq!(open()?,session);
            let mut saved = sessions.lock().unwrap();
            saved.push(session.clone());
            if saved.len()==1 { return Err(fault("storage_error")); }
            Ok(Outcome::TookOver(session))
        },
    };
    assert!(h.coding_work(&bot,&job,&driver).unwrap().request(take(2)).is_err());
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    let context = h.coding_work(&bot,&job,&driver).unwrap();
    let result = context.request(take(2)).unwrap();
    assert_eq!(context.request(take(2)).unwrap(),result);
    let saved = sessions.lock().unwrap();
    assert_eq!(saved.len(),2);
    assert_eq!(saved[0],saved[1]);
    assert_eq!(result["sessionId"],saved[0]);
    let foreign = Driver { check:&|| Ok(()), apply:&|_| Ok(Outcome::TookOver(saved[0].clone())) };
    assert!(h.coding_work(&bot,&job,&foreign).unwrap().request(take(3)).is_err());
}

#[test]
fn definitive_refusals_leave_no_empty_chat_or_base_lock_but_unknowns_remain_reserved() {
    let (_dir, h, bot, home) = setup();
    let job = job(&h,&home);
    let seen = Mutex::new(0);
    let driver = Driver {
        check:&|| Ok(()),
        apply:&|command| {
            *seen.lock().unwrap() += 1;
            match command {
                Control::TakeOver { new_chat:Some(open), .. } => { open()?; }
                Control::ChooseBase(base) if base.starts_with('b') => return Err(fault("storage_error")),
                Control::ChooseBase(_) => {}
                _ => panic!(),
            }
            Err(fault("admission_refused"))
        },
    };
    let context = h.coding_work(&bot,&job,&driver).unwrap();
    let base = |name:&str,n:usize| json!({"action":"chooseBase","base":name.repeat(40),
        "operationId":format!("{n:032x}")});
    let take = json!({"action":"takeOver","chat":"new","operationId":"4".repeat(32)});
    for q in [take.clone(),take,base("a",1),base("a",1)] {
        assert_eq!(context.request(q).unwrap_err().code,"admission_refused");
    }
    assert_eq!(h.chats(&bot,Audience::Owner).list(false).unwrap().len(),1);
    assert_eq!(context.request(base("b",2)).unwrap_err().code,"storage_error");
    // A new refusal to retry says nothing about the first attempt.
    let replay = Driver { check:&|| Ok(()), apply:&|_| Err(fault("admission_refused")) };
    assert_eq!(h.coding_work(&bot,&job,&replay).unwrap().request(base("b",2)).unwrap_err().code,
        "admission_refused");
    assert!(pending(&h,&bot,&format!("{:032x}",2)));
    assert_eq!(context.request(base("a",3)).unwrap_err().code,"operation_conflict");
    assert_eq!(*seen.lock().unwrap(),3);
}
