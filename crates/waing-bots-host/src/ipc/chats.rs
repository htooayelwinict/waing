//! Owner chat operations after the profile handshake. Reads never refresh a
//! runner, create Home, acknowledge a turn or mark a conversation seen.
use crate::{
    Host, Result,
    chats::{Chat, Chats},
    fault,
    session_adapter::EXECUTOR,
    turns::Audience,
};
use serde_json::{Value, json};

fn invalid() -> waing_bots_wire::Fault {
    fault("invalid_request")
}

fn id(value: &Value) -> Result<&str> {
    value.as_str().filter(|s| {
        s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }).ok_or_else(invalid)
}

fn index(request: &Value, name: &str, default: usize) -> Result<usize> {
    match request.get(name) {
        None => Ok(default),
        Some(v) => v.as_u64().and_then(|n| usize::try_from(n).ok()).ok_or_else(invalid),
    }
}

fn root<'a>(roots: &'a [Chat], key: &str) -> Result<&'a Chat> {
    roots.iter().find(|r| r.id == key && !r.background).ok_or_else(|| fault("chat_missing"))
}

fn active<'a>(roots: &'a [Chat], key: &str) -> Result<&'a Chat> {
    let chat = root(roots, key)?;
    if chat.retired {
        return Err(fault("chat_replaced"));
    }
    if chat.agent != EXECUTOR {
        return Err(fault("unsupported_agent"));
    }
    Ok(chat)
}

fn browse(
    host: &Host,
    bot: &str,
    chats: &Chats<'_>,
    action: &str,
    request: &Value,
) -> Result<Value> {
    let limit = index(request, "limit", 50)?;
    let offset = index(request, "offset", 0)?;
    if !(1..=100).contains(&limit) {
        return Err(invalid());
    }
    let all = request.get("all").map_or(Ok(false), |v| v.as_bool().ok_or_else(invalid))?;
    let focus = request.get("chatId").map(id).transpose()?;
    let worker_offset = index(request, "workerOffset", 0)?;
    if focus.is_some() && offset != 0 || focus.is_none() && worker_offset != 0 {
        return Err(invalid());
    }
    let mut roots = if action == "search" {
        let text = request["query"].as_str().ok_or_else(invalid)?;
        if text.trim().is_empty() || text.encode_utf16().count() > 200 {
            return Err(invalid());
        }
        // The durable index includes background runs. Exclude those before
        // applying the owner's limit or counting the remaining hits.
        chats.search(text, usize::MAX)?.0
    } else if let Some(key) = focus {
        vec![root(&chats.list(true)?, key)?.clone()]
    } else {
        chats.list(all)?
    };
    roots.retain(|r| !r.background && (action != "own" || !r.home));
    let more = roots.len().saturating_sub(offset).saturating_sub(limit);
    // The worker API lazily creates its tables. On profiles with no worker
    // links, rendering a tree should not initialize the delegation subsystem.
    let has_work = action == "tree" && host.connection()?.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='bot_work')",
        [], |r| r.get::<_, bool>(0),
    ).map_err(|_| fault("storage_error"))?;
    let mut rows = Vec::new();
    for r in roots.iter().skip(offset).take(limit) {
        let mut row = json!({
            "id":r.id, "title":super::visible_text(&r.title), "agent":r.agent,
            "home":r.home, "unread":r.unread, "closed":!r.visible || r.retired,
            "retired":r.retired, "supported":r.agent == EXECUTOR
        });
        if action == "tree" {
            // A current dispatch binding is not proof that a worker is running.
            // Keep host addresses, task keys and private dispatch IDs out of the view.
            let work = if has_work { host.address_work(bot, "chat", &r.id)? } else { Vec::new() };
            let workers: Vec<_> = work.iter().skip(worker_offset).take(20)
                .map(|w| json!({"generation":w.at.generation,"current":w.current}))
                .collect();
            row["workersMore"] = json!(work.len().saturating_sub(worker_offset).saturating_sub(workers.len()));
            row["workers"] = json!(workers);
            if focus.is_some() {
                row["history"] = json!(super::history(&chats.messages(&r.id)?));
            }
        }
        rows.push(row);
    }
    Ok(json!({"chats":rows,"more":more}))
}

fn change(host: &Host, bot: &str, chats: &Chats<'_>, action: &str, request: &Value) -> Result<Value> {
    host.check_bot_start(bot)?;
    // A saved launch choice overrides the local default. An absent row is
    // distinct from the reference registry's display default.
    if matches!(action, "side" | "reset")
        && host.configured_bot_launch(bot)?.is_some_and(|l| l.agent != EXECUTOR)
    {
        return Err(fault("unsupported_agent"));
    }
    if action == "side" {
        if let Some(agent) = request.get("agent")
            && agent.as_str().ok_or_else(invalid)? != EXECUTOR
        {
            return Err(fault("unsupported_agent"));
        }
        return Ok(json!({"id":chats.side(EXECUTOR, EXECUTOR, &[], false)?.id}));
    }
    let roots = chats.list(true)?;
    let key = if action == "adoptContinuedHome" { "replacedSessionId" } else { "chatId" };
    let current = active(&roots, id(&request[key])?)?;
    match action {
        "open" => {
            if !current.visible {
                chats.visible(&current.id, true)?;
            }
            Ok(json!({"id":current.id}))
        }
        "reset" => Ok(json!({"id":chats.reset(&current.id, EXECUTOR, None, false)?.id})),
        "adoptContinuedHome" => {
            let next = active(&roots, id(&request["nextSessionId"])?)?;
            let home = chats.adopt(&current.id, &next.id, EXECUTOR, false)
                .map_err(|e| if e.code == "invalid_continuation" { invalid() } else { e })?;
            Ok(json!({"id":home.id}))
        }
        _ => Err(invalid()),
    }
}

// The selected Home is a snapshot. Never resolve a name again on submission.
pub(super) fn named(host: &Host, q: &Value, client: Option<waing_host::openai::OpenAi>) -> Result<Value> {
    let action = q["panel"].as_str().ok_or_else(invalid)?;
    let bot = id(&q["bot"])?;
    let actor = super::owner(bot);
    let status = host.bot_status(&actor)?;
    if status.revision != q["revision"].as_i64().ok_or_else(invalid)? {
        return Err(fault("stale_revision"));
    }
    host.check_bot_start(bot)?;
    let chats = host.chats(bot, Audience::Owner);
    let opening = action == "namedHome";
    let sending = action == "namedSend";
    let fields = if opening { 4 } else if sending { 8 } else { 7 };
    if q.as_object().is_none_or(|obj| obj.len() != fields) || opening != client.is_none() {
        return Err(invalid());
    }
    let chat = if opening {
        chats.home(EXECUTOR)?
    } else {
        let session = id(&q["session"])?;
        active(&chats.list(true)?, session)?.clone()
    };
    if !chat.home || chat.retired || !chat.visible || chat.background || chat.agent != EXECUTOR {
        return Err(fault("chat_replaced"));
    }
    let generation = || -> Result<i64> {
        let db = host.connection()?;
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='engine_attempts' AND type='table')",
            [], |row| row.get(0)
        ).map_err(|_| fault("storage_error"))?;
        if !exists { return Ok(0); }
        db.query_row("SELECT COALESCE((SELECT generation FROM engine_attempts WHERE session=?),0)",
            [&chat.id], |row| row.get(0)).map_err(|_| fault("storage_error"))
    };
    let current = generation()?;
    let messages = chats.messages(&chat.id)?;
    let pending = messages.iter().find(|message| matches!(message.state.as_str(), "claimed" | "queued"));
    if opening {
        let mut data = json!({"id":chat.id, "generation":current, "history":super::history(&messages)});
        if let Some(message) = pending {
            data["pending"] = json!(message.id);
        }
        return Ok(json!({"panel":action, "data":data}));
    }
    if q["generation"].as_i64() != Some(current) { return Err(fault("stale_revision")); }
    let op = id(&q["op"])?;
    let provider = client.ok_or_else(|| fault("provider_required"))?;
    let text = if sending {
        if pending.is_some() { return Err(fault("recovery_required")); }
        Some(q["text"].as_str().ok_or_else(invalid)?)
    } else {
        if pending.is_none_or(|m| m.id != op || m.body["sender"] != "owner") {
            return Err(fault("stale_revision"));
        }
        None
    };
    let result = super::chat::send(host, &actor, &chat.id, op, text, false, provider)?;
    let data = json!({"op":op, "generation":generation()?, "reply":result["reply"]});
    Ok(json!({"panel":action, "data":data}))
}

pub(super) fn handle(host: &Host, q: &Value) -> Result<Value> {
    let bot = id(&q["bot"])?;
    let request = &q["request"];
    let action = request["action"].as_str().ok_or_else(invalid)?;
    let fields: &[&str] = match action {
        "list" => &["all", "offset", "limit"],
        "own" => &["offset", "limit"],
        "tree" => &["chatId", "workerOffset", "offset", "limit"],
        "search" => &["query", "offset", "limit"],
        "seen" => &["sessionIds"],
        "unseen" => &[],
        "open" | "reset" => &["chatId"],
        "queue" => &["chatId", "op", "text"],
        "followUpMode" => &["mode"],
        "steer" | "followUp" => &["chatId","turnId","op","text"],
        "side" => &["agent"],
        "adoptContinuedHome" => &["replacedSessionId", "nextSessionId"],
        _ => return Err(invalid()),
    };
    if q.as_object().is_none_or(|m| m.len() != 4)
        || request.as_object().ok_or_else(invalid)?.keys()
            .any(|k| k != "action" && !fields.contains(&k.as_str()))
    {
        return Err(invalid());
    }
    if !host.bot_status(&super::owner(bot))?.enabled {
        return Err(fault("bots_disabled"));
    }
    let chats = host.chats(bot, Audience::Owner);
    let data = match action {
        "list" | "own" | "tree" | "search" => browse(host, bot, &chats, action, request)?,
        "followUpMode" => super::steering::preference(host,bot,request.get("mode"))?,
        "steer" | "followUp" => {
            let session=id(&request["chatId"])?;
            let turn=id(&request["turnId"])?;
            let op=id(&request["op"])?;
            let text=request["text"].as_str().ok_or_else(invalid)?;
            super::chat::validate_text(text)?;
            if turn==op {return Err(invalid());}
            if action=="followUp" {
                super::steering::follow(host,bot,session,turn,op,text)?
            } else {
                if text.len()>16384 {return Err(invalid());}
                super::steering::send(host,bot,session,turn,op,text)?
            }
        }
        "queue" => {
            let session = id(&request["chatId"])?;
            let op = id(&request["op"])?;
            let text = request["text"].as_str().ok_or_else(invalid)?;
            super::chat::validate_text(text)?;
            chats.queue_owner(session, op, text)?;
            json!({"id":session,"op":op})
        }
        // The old mailbox badge always clears. Per-chat unread lives on the roots.
        "unseen" => json!({"unseen":{}}),
        "seen" => {
            let ids = request["sessionIds"].as_array().filter(|a| a.len() <= 100).ok_or_else(invalid)?;
            let roots = chats.list(true)?;
            let targets = ids.iter().map(|value| root(&roots, id(value)?)).collect::<Result<Vec<_>>>()?;
            for target in targets {
                chats.seen(&target.id)?;
            }
            json!({"ok":true})
        }
        _ => host.with_recovery(&format!("launch:{bot}"), || change(host, bot, &chats, action, request))?,
    };
    Ok(json!({"panel":"chats","data":data}))
}

#[cfg(test)]
mod tests {
    use crate::{delegation::Bind, ipc, session_adapter::EXECUTOR, turns::{Audience, Card}};
    use serde_json::{Value, json};

    #[test]
    fn owner_follow_ups_wait_for_explicit_resume_in_order() {
        let dir = crate::test_profile();
        let host = crate::open(dir.path()).unwrap();
        let bot = host.roster_change("local",json!({"action":"bots.create","target":"local",
            "operation_id":"create-chat","name":"Atlas"})).unwrap()["bot"]["id"]
            .as_str().unwrap().to_owned();
        let mine = host.chats(&bot, Audience::Owner);
        let home = mine.home(EXECUTOR).unwrap();
        let other = host.chats(&bot, Audience::Teammate("owner".into())).home(EXECUTOR).unwrap();
        let background = mine.side(EXECUTOR, EXECUTOR, &[], true).unwrap();
        let foreign = mine.side(EXECUTOR, "codex", &[], false).unwrap();
        let linked = mine.side(EXECUTOR, EXECUTOR, &[], false).unwrap();
        mine.link_thread(&linked.id).unwrap();
        let closed = mine.side(EXECUTOR, EXECUTOR, &[], false).unwrap();
        mine.visible(&closed.id, false).unwrap();
        let (a,b,c) = ("a".repeat(32),"b".repeat(32),"c".repeat(32));
        let queue = |session: &str, op: &str, text: &str| {
            let q = json!({"panel":"chats","bot":bot,"roster":host.roster_id,
                "request":{"action":"queue","chatId":session,"op":op,"text":text}});
            ipc::panel(&host, &q, None, &ipc::telegram::State::default()).map(|v|v["data"].clone())
        };
        for (chat, code) in [
            (&home,"stale_revision"), (&other,"chat_missing"), (&background,"chat_missing"),
            (&foreign,"unsupported_agent"), (&closed,"chat_replaced"), (&linked,"chat_missing"),
        ] {
            assert_eq!(queue(&chat.id,&b,"wait").unwrap_err().code,code);
        }
        let session = &home.id;
        // Personal Item boards attach the owner chat to rooms even after
        // its last Item has been reassigned. That does not make it a group.
        let add = json!({"panel":"orchestration","bot":bot,"roster":host.roster_id,
            "op":"e".repeat(32),"request":{"action":"item.add","text":"Check totals"}});
        let board = || ipc::panel(&host, &add, None, &ipc::telegram::State::default()).unwrap();
        let receipt = board();
        assert_eq!(receipt["data"]["itemId"], add["op"]);
        assert_eq!(board(), receipt);
        let foreign_board = mine.side(EXECUTOR, EXECUTOR, &[], false).unwrap();
        host.create_room(&foreign_board.id, "other").unwrap();
        let former_group = mine.side(EXECUTOR, EXECUTOR, &[], false).unwrap();
        host.create_room(&former_group.id, &bot).unwrap();
        host.connection().unwrap().execute(
            "INSERT INTO members(room,actor,active,epoch) VALUES(?,'other',0,1)",
            [&former_group.id],
        ).unwrap();
        let group = mine.side(EXECUTOR, EXECUTOR, &[], false).unwrap();
        host.create_room(&group.id, &bot).unwrap();
        host.connection().unwrap().execute_batch(
            "CREATE TABLE IF NOT EXISTS owner_group_rooms(
                id TEXT PRIMARY KEY,parent TEXT NOT NULL,title TEXT NOT NULL DEFAULT '')",
        ).unwrap();
        host.connection().unwrap().execute(
            "INSERT INTO owner_group_rooms(id,parent) VALUES(?,'group')", [&group.id],
        ).unwrap();
        for blocked in [&foreign_board, &former_group, &group] {
            assert_eq!(queue(&blocked.id, &b, "wait").unwrap_err().code, "chat_missing");
            assert!(mine.messages(&blocked.id).unwrap().is_empty());
        }
        mine.enqueue(session,&Card {id:&a,sender:"owner",text:"start",..Default::default()},
            false,false).unwrap();
        mine.claim(session,&a).unwrap().unwrap();
        // A reservation without a live admission (including after a crash) isn't enough.
        assert_eq!(queue(session,&b,"wait").unwrap_err().code,"stale_revision");
        host.with_owner_turn(session,&a,|| {
            assert_eq!(queue(session,&a,"start").unwrap_err().code,"operation_conflict");
            assert_eq!(queue(session,&b," ").unwrap_err().code,"invalid_request");
            assert_eq!(queue(session,&b,&"x".repeat(waing_bots_wire::MAX_BODY/8+1)).unwrap_err().code,
                       "invalid_request");
            assert_eq!(queue(session,&b,"wait")?,json!({"id":session,"op":b}));
            assert_eq!(queue(session,&b,"wait")?,json!({"id":session,"op":b}));
            assert_eq!(queue(session,&b,"different").unwrap_err().code,"operation_conflict");
            queue(session,&c,"after")?;
            Ok(())
        }).unwrap();
        let pending = mine.messages(session).unwrap();
        assert_eq!(pending.len(),3);
        mine.verify_follow_up(session, &pending[1]).unwrap();
        assert_eq!(pending[0].state,"claimed");
        for row in &pending[1..] {
            assert_eq!(row.state,"queued");
            assert_eq!(row.body["steer"],false);
        }
        ipc::chat::check_order(&pending,&a).unwrap();
        assert_eq!(ipc::chat::check_order(&pending,&b).unwrap_err().code,"session_busy");
        mine.finish(session,&a,"first").unwrap();
        assert_eq!(queue(session,&b,"wait").unwrap()["op"],b);
        assert_eq!(queue(session,&"d".repeat(32),"late").unwrap_err().code,"stale_revision");
        let waiting = mine.messages(session).unwrap();
        ipc::chat::check_order(&waiting,&b).unwrap();
        assert_eq!(ipc::chat::check_order(&waiting,&c).unwrap_err().code,"session_busy");
        assert!(mine.claim(session,&c).unwrap().is_none());
        let next = mine.reset(session,EXECUTOR,None,false).unwrap();
        let mut moved = mine.messages(&next.id).unwrap();
        assert!(ipc::chat::fresh_carried_queue(&moved,&next.id,&b));
        assert!(!ipc::chat::fresh_carried_queue(&waiting,session,&b));
        assert!(!ipc::chat::fresh_carried_queue(&moved,&next.id,&c));
        mine.verify_follow_up(&next.id,&moved[0]).unwrap();
        moved[0].body["hold"] = json!("delivery_unconfirmed");
        assert!(mine.verify_follow_up(&next.id,&moved[0]).is_err());
        host.connection().unwrap().execute(
            "UPDATE bot_chat_messages SET body=json_set(body,'$.hold','send_failed')
             WHERE session=? AND id=? AND state='queued'", [&next.id,&b],
        ).unwrap();
        let mut moved = mine.messages(&next.id).unwrap();
        assert!(moved[0].owner_follow_up());
        mine.verify_follow_up(&next.id,&moved[0]).unwrap();
        moved[0].body["text"] = json!("changed after handoff");
        assert_eq!(mine.verify_follow_up(&next.id,&moved[0]).unwrap_err().code,"operation_conflict");
        moved[1].body["mail"] = json!(true);
        assert_eq!(ipc::chat::check_order(&moved,&b).unwrap_err().code,"session_busy");
        drop(host);
        let host = crate::open(dir.path()).unwrap();
        let mine = host.chats(&bot,Audience::Owner);
        let moved = mine.messages(&next.id).unwrap();
        assert!(moved.iter().all(|m|m.restart_held));
        ipc::chat::check_order(&moved,&b).unwrap();
        assert_eq!(ipc::chat::check_order(&moved,&c).unwrap_err().code,"session_busy");
        assert!(mine.resume_card(&next.id,&b).unwrap());
        mine.claim(&next.id,&b).unwrap().unwrap();
        mine.finish(&next.id,&b,"second").unwrap();
        ipc::chat::check_order(&mine.messages(&next.id).unwrap(),&c).unwrap();
        assert!(mine.messages(&next.id).unwrap()[1].restart_held);
    }

    #[test]
    fn personal_roots_filter_before_paging_and_never_switch_executors() {
        let dir = crate::test_profile();
        let host = crate::open(dir.path()).unwrap();
        let body = json!({"action":"bots.create","target":"local","name":"Atlas",
            "expected_revision":0,"operation_id":"make","major":1}).to_string();
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend(body.as_bytes());
        let request = waing_bots_wire::decode(&frame).unwrap();
        let (_, view) = host.execute(waing_bots_wire::Command {
            actor: ipc::owner("local"), request,
        }).unwrap();
        let bot = view["bot"]["id"].as_str().unwrap();
        let read = |request: Value| {
            let q = json!({"panel":"chats","bot":bot,"roster":host.roster_id,"request":request});
            ipc::panel(&host, &q, None, &ipc::telegram::State::default())
                .map(|v| v["data"].clone())
        };
        let mine = host.chats(bot, Audience::Owner);
        let other = host.chats(bot, Audience::Teammate("owner".into()));
        let home = mine.home(EXECUTOR).unwrap();
        let side = mine.side(EXECUTOR, EXECUTOR, &[], false).unwrap();
        let foreign = mine.side(EXECUTOR, "codex", &[], false).unwrap();
        let background = mine.side(EXECUTOR, EXECUTOR, &[], true).unwrap();
        let teammate = other.home(EXECUTOR).unwrap();
        mine.rename(&side.id, "River").unwrap();
        mine.rename(&background.id, "River background").unwrap();
        other.rename(&teammate.id, "River teammate").unwrap();
        mine.visible(&side.id, false).unwrap();
        let hits = read(json!({"action":"search","query":"river","limit":1})).unwrap();
        assert_eq!(hits["more"], 0);
        assert_eq!(hits["chats"][0]["id"], side.id);
        assert_eq!(hits["chats"][0]["closed"], true);
        assert_eq!(read(json!({"action":"open","chatId":side.id})).unwrap()["id"], side.id);
        for hidden in [&background.id, &teammate.id] {
            for action in ["tree", "open"] {
                assert_eq!(read(json!({"action":action,"chatId":hidden})).unwrap_err().code,
                           "chat_missing");
            }
        }
        assert_eq!(read(json!({"action":"open","chatId":foreign.id})).unwrap_err().code,
                   "unsupported_agent");
        assert_eq!(read(json!({"action":"adoptContinuedHome","replacedSessionId":home.id,
                        "nextSessionId":foreign.id})).unwrap_err().code, "unsupported_agent");
        host.bind_work(&Bind { bot, source:"chat", address:&side.id, task:"task",
            dispatch:"private-dispatch", host:"local" }).unwrap().unwrap();
        let tree = read(json!({"action":"tree","chatId":side.id})).unwrap();
        assert_eq!(tree["chats"][0]["workers"], json!([{"generation":1,"current":true}]));
        assert!(!tree.to_string().contains("private-dispatch"));
        mine.enqueue(&home.id, &Card { id:"draft", text:"queued", sender:"owner",
            ..Default::default() }, true, false).unwrap();
        let next = read(json!({"action":"reset","chatId":home.id})).unwrap();
        assert_eq!(mine.messages(next["id"].as_str().unwrap()).unwrap()[0].id, "draft");
        assert!(mine.messages(&home.id).unwrap().is_empty());
    }
}

#[cfg(test)]
#[test]
fn automatic_follow_up_pins_the_queue_after_settings_change() {
    use crate::turns::Card;
    let dir=crate::test_profile();
    let host=crate::open(dir.path()).unwrap();
    let bot=host.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":"make","name":"Atlas"})).unwrap()["bot"]["id"].as_str().unwrap().to_owned();
    let chats=host.chats(&bot,Audience::Owner);
    let home=chats.home(EXECUTOR).unwrap();
    let call=|r:Value| handle(&host,&json!({"panel":"chats","bot":bot,"roster":host.roster_id,"request":r}))
        .map(|r|r["data"].clone());
    let turn="a".repeat(32);
    let op="b".repeat(32);
    let follow=json!({"action":"followUp","chatId":home.id,"turnId":turn,"op":op,"text":"remember"});
    assert_eq!(call(json!({"action":"followUpMode"})).unwrap()["mode"],"steer");
    chats.enqueue(&home.id,&Card{id:&turn,sender:"owner",text:"first",..Default::default()},false,false).unwrap();
    chats.claim(&home.id,&turn).unwrap().unwrap();
    host.with_owner_turn(&home.id,&turn,|| {
        let mut stale=follow.clone();
        stale["turnId"]=json!("d".repeat(32));
        assert!(call(stale).is_err());
        let queued=call(follow.clone())?;
        assert_eq!(queued["mode"],"queue");
        let mut direct=follow.clone();
        direct["action"]=json!("steer");
        assert_eq!(call(direct).unwrap_err().code,"operation_conflict");
        let reserved="e".repeat(32);
        host.connection()?.execute("INSERT INTO owner_steering VALUES(?,?,?,?,NULL)",
            rusqlite::params![bot,home.id,reserved,"pending"]).unwrap();
        assert_eq!(call(json!({"action":"queue","chatId":home.id,"op":reserved,"text":"remember"}))
            .unwrap_err().code,"operation_conflict");
        let mut pending=follow.clone();
        pending["op"]=json!(reserved);
        assert_eq!(call(pending).unwrap_err().code,"operation_conflict");
        let _active=super::steering::Active::open(&host,&bot,&home.id,&turn)?;
        assert_eq!(call(follow.clone())?,queued);
        assert_eq!(call(json!({"action":"followUpMode","mode":"queue"}))?["mode"],"queue");
        let mut next=follow.clone();
        next["op"]=json!("c".repeat(32));
        assert_eq!(call(next.clone())?["mode"],"queue");
        next["text"]=json!("changed");
        assert_eq!(call(next).unwrap_err().code,"operation_conflict");
        Ok(())
    }).unwrap();
    assert_eq!(chats.messages(&home.id).unwrap().len(),3);
}
