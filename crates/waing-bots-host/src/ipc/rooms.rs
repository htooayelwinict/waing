//! Owner-only local groups. The host reserves recipient identities and pending
//! operations here. Only a later authenticated dispatcher may admit a turn.
//! The group revision covers membership and defaults. Each room has its own
//! message sequence and each membership lifetime has its own session.
pub(crate) mod runner;
mod history;
use crate::{
    Host, Result, fault,
    groups::{self, db, drafts},
    session_adapter::EXECUTOR,
    store::{require_enabled, require_switch},
    turns::Audience::Owner,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

// Bot membership never creates a teammate grant in the human members table.
const TABLES: &str = "
    CREATE TABLE IF NOT EXISTS owner_groups(
        id TEXT PRIMARY KEY,anchor TEXT NOT NULL,name TEXT NOT NULL,
        revision INTEGER NOT NULL DEFAULT 1,reply TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS owner_group_rooms(
        id TEXT PRIMARY KEY,parent TEXT NOT NULL,title TEXT NOT NULL DEFAULT '');
    CREATE INDEX IF NOT EXISTS owner_group_parent ON owner_group_rooms(parent);
    CREATE TABLE IF NOT EXISTS owner_group_members(
        room TEXT NOT NULL,bot TEXT NOT NULL,position INTEGER NOT NULL,epoch INTEGER NOT NULL,
        session TEXT NOT NULL UNIQUE,active INTEGER NOT NULL,stopped INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY(room,bot));
    CREATE TABLE IF NOT EXISTS owner_group_messages(
        message TEXT PRIMARY KEY,room TEXT NOT NULL,seq INTEGER NOT NULL,digest TEXT NOT NULL,
        UNIQUE(room,seq));
    CREATE TABLE IF NOT EXISTS owner_group_turns(
        operation TEXT PRIMARY KEY,message TEXT NOT NULL,bot TEXT NOT NULL,
        epoch INTEGER NOT NULL,session TEXT NOT NULL,state TEXT NOT NULL DEFAULT 'pending',
        generation INTEGER NOT NULL,digest TEXT NOT NULL,receipt TEXT,reply TEXT,
        UNIQUE(message,bot));
    CREATE TABLE IF NOT EXISTS owner_group_prompts(
        operation TEXT PRIMARY KEY, bot_name TEXT, body TEXT NOT NULL, digest TEXT NOT NULL);
    CREATE TRIGGER IF NOT EXISTS forget_group_prompt AFTER DELETE ON owner_group_turns BEGIN
        DELETE FROM owner_group_prompts WHERE operation=OLD.operation;
    END;
    CREATE INDEX IF NOT EXISTS owner_group_session ON owner_group_turns(session,state);
    CREATE TRIGGER IF NOT EXISTS withdraw_group_post AFTER UPDATE OF state ON owner_group_turns
    WHEN NEW.state IN ('stopped','withdrawn','completed','cancelled') AND NOT EXISTS(
        SELECT 1 FROM owner_group_turns WHERE message=NEW.message AND state IN ('pending','uncertain','admitted','stopping'))
    BEGIN
        UPDATE posts SET withdrawn=1 WHERE (room,seq) IN (
            SELECT room,seq FROM owner_group_messages WHERE message=NEW.message)
            AND NOT EXISTS(SELECT 1 FROM remote_asks a WHERE a.room=posts.room AND a.seq=posts.seq);
    END;
    CREATE TRIGGER IF NOT EXISTS retire_group_member AFTER DELETE ON bots BEGIN
        UPDATE owner_group_turns SET state='withdrawn' WHERE state='pending' AND session IN
            (SELECT session FROM owner_group_members WHERE bot=OLD.id OR room IN
                (SELECT r.id FROM owner_group_rooms r JOIN owner_groups g ON g.id=r.parent WHERE g.anchor=OLD.id));
        UPDATE owner_groups SET revision=revision+1,
            reply=CASE WHEN json_extract(reply,'$.botId')=OLD.id THEN json_object('kind','mentions') ELSE reply END
            WHERE id IN (SELECT room FROM owner_group_members WHERE bot=OLD.id AND active=1);
        UPDATE owner_group_members SET active=0 WHERE bot=OLD.id AND active=1;
    END;";

fn invalid() -> waing_bots_wire::Fault {
    fault("invalid_request")
}

fn key(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| s.len() == 32
        && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))).ok_or_else(invalid)
}

fn label(v: &Value) -> Result<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty() && !s.chars().any(char::is_control)
        && s.encode_utf16().count() <= 64 && !groups::secret_like(s)).ok_or_else(invalid)
}

fn ids(v: &Value) -> Result<Vec<&str>> {
    let mut ids = vec![];
    for item in v.as_array().filter(|a| (1..=32).contains(&a.len())).ok_or_else(invalid)? {
        let id = key(item)?;
        if ids.contains(&id) {
            return Err(invalid());
        }
        ids.push(id);
    }
    Ok(ids)
}

fn room_id(t: &Connection) -> Result<String> {
    t.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0)).map_err(db)
}

fn member_ids(t: &Connection, room: &str) -> Result<Vec<String>> {
    t.prepare("SELECT bot FROM owner_group_members WHERE room=? AND active=1 ORDER BY position")
        .map_err(db)?.query_map([room], |r| r.get(0)).map_err(db)?
        .collect::<rusqlite::Result<_>>().map_err(db)
}

fn members(t: &Connection, room: &str) -> Result<Vec<Value>> {
    t.prepare("SELECT bot,session,epoch,stopped FROM owner_group_members
               WHERE room=? AND active=1 ORDER BY position")
        .map_err(db)?.query_map([room], |r| Ok(json!({
            "botId":r.get::<_,String>(0)?, "sessionId":r.get::<_,String>(1)?,
            "epoch":r.get::<_,i64>(2)?, "stoppedThroughSequence":r.get::<_,i64>(3)?
        }))).map_err(db)?.collect::<rusqlite::Result<_>>().map_err(db)
}

fn summary(t: &Connection, anchor: &str, group: &str) -> Result<Value> {
    let (name, revision, reply): (String, i64, String) = t.query_row(
        "SELECT name,revision,reply FROM owner_groups WHERE id=? AND anchor=?",
        [group, anchor], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional().map_err(db)?.ok_or_else(|| fault("access_denied"))?;
    let mode: Value = serde_json::from_str(&reply).map_err(|_| fault("storage_error"))?;
    let threads = t.prepare("SELECT id,title FROM owner_group_rooms WHERE parent=?1 AND id!=?1 ORDER BY rowid")
        .map_err(db)?.query_map([group], |r| Ok(json!({
            "id":r.get::<_,String>(0)?, "title":super::visible_text(&r.get::<_,String>(1)?)
        }))).map_err(db)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
    Ok(json!({"id":group,"name":name,"revision":revision,"replyMode":mode,
              "members":members(t,group)?,"threads":threads}))
}

fn current(t: &Connection, anchor: &str, group: &str, room: &str) -> Result<()> {
    let owns: bool = t.query_row(
        "SELECT EXISTS(SELECT 1 FROM owner_groups g JOIN owner_group_rooms r ON g.id=r.parent
         JOIN rooms s ON s.id=r.id AND s.bot=g.anchor JOIN bots b ON b.id=g.anchor
         WHERE g.anchor=? AND g.id=? AND r.id=?)",
        [anchor, group, room], |r| r.get(0),
    ).map_err(db)?;
    if !owns {
        return Err(fault("access_denied"));
    }
    groups::access(t, room, "")?;
    Ok(())
}

fn enroll(t: &Connection, room: &str, selected: &[&str]) -> Result<()> {
    for previous in member_ids(t, room)? {
        if selected.contains(&previous.as_str()) {
            continue;
        }
        let session: String = t.query_row(
            "SELECT session FROM owner_group_members WHERE room=? AND bot=?",
            [room, &previous], |r| r.get(0),
        ).map_err(db)?;
        let busy: bool = t.query_row("SELECT EXISTS(SELECT 1 FROM owner_group_turns WHERE session=?
            AND state NOT IN ('pending','stopped','withdrawn','completed','cancelled','failed'))",
            [&session], |r| r.get(0)).map_err(db)?;
        if busy {
            return Err(fault("work_active"));
        }
        t.execute("UPDATE owner_group_turns SET state='withdrawn' WHERE session=? AND state='pending'",
                  [&session]).map_err(db)?;
        t.execute("UPDATE prompts SET retired=1 WHERE room=? AND session=? AND used=0",
                  [room, &session]).map_err(db)?;
        t.execute("UPDATE owner_group_members SET active=0 WHERE session=?", [&session]).map_err(db)?;
    }
    for (position, bot) in selected.iter().enumerate() {
        require_enabled(t, bot)?;
        t.execute("INSERT INTO owner_group_members(room,bot,position,epoch,session,active)
            VALUES(?,?,?,1,lower(hex(randomblob(16))),1)
            ON CONFLICT(room,bot) DO UPDATE SET position=excluded.position,
                epoch=epoch+(active=0), session=CASE WHEN active THEN session ELSE excluded.session END,
                stopped=CASE WHEN active THEN stopped ELSE 0 END,active=1",
            params![room, bot, position as i64]).map_err(db)?;
    }
    Ok(())
}

fn add_room(t: &Connection, anchor: &str, group: &str, room: &str, bots: &[&str]) -> Result<()> {
    t.execute("INSERT INTO rooms(id,bot) VALUES(?,?)", [room, anchor]).map_err(db)?;
    t.execute("INSERT INTO owner_group_rooms(id,parent) VALUES(?,?)", [room, group]).map_err(db)?;
    enroll(t, room, bots)
}

fn update(t: &Connection, group: &str, previous: &Value, q: &Value) -> Result<()> {
    let kept = member_ids(t, group)?;
    let chosen = match q.get("botIds") {
        Some(v) => ids(v)?,
        None => kept.iter().map(String::as_str).collect(),
    };
    let mut mode = q.get("replyMode").unwrap_or(&previous["replyMode"]).clone();
    let keys = mode.as_object().ok_or_else(invalid)?.len();
    match mode["kind"].as_str() {
        Some("mentions" | "all") if keys == 1 => (),
        Some("bot") if keys == 2 => {
            if !chosen.contains(&key(&mode["botId"])?) {
                if q.get("replyMode").is_some() {
                    return Err(invalid());
                }
                mode = json!({"kind":"mentions"});
            }
        }
        _ => return Err(invalid()),
    }
    if q.get("botIds").is_some() {
        let rooms = t.prepare("SELECT id FROM owner_group_rooms WHERE parent=?").map_err(db)?
            .query_map([group], |r| r.get::<_,String>(0)).map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
        for room in rooms {
            enroll(t, &room, &chosen)?;
        }
    }
    let name = label(q.get("name").unwrap_or(&previous["name"]))?;
    t.execute("UPDATE owner_groups SET name=?,reply=?,revision=revision+1 WHERE id=?",
              params![name, mode.to_string(), group]).map_err(db)?;
    Ok(())
}

// A human send has stricter boundaries than a Bot reply. Quotes, code, files
// and block quotes are masked using the same rules as the draft composer.
fn audience(t: &Connection, room: &str, text: &str, mode: &Value) -> Result<Vec<String>> {
    let roster = t.prepare("SELECT b.id,b.name FROM owner_group_members m JOIN bots b ON m.bot=b.id
        WHERE m.room=? AND m.active=1 ORDER BY m.position").map_err(db)?
        .query_map([room], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
    if roster.is_empty() {
        return Err(fault("bot_missing"));
    }
    let prose = drafts::prose(text);
    let mut targets = Vec::new();
    let mut end = 0;
    let mut leading = true;
    for (at, _) in prose.match_indices('@') {
        if at < end || prose[..at].chars().next_back()
            .is_some_and(|c| drafts::letter_or_number(c) || "_.@".contains(c))
        {
            continue;
        }
        leading &= prose[end..at].chars().all(|c| drafts::space(c) || ",:!?".contains(c));
        let tail = &prose[at+1..];
        let matches = |name: &str| {
            let n = tail.char_indices().map(|(i,_)| i).chain([tail.len()]).nth(name.chars().count())?;
            (drafts::name_end(&tail[n..]) && tail[..n].to_lowercase() == name.to_lowercase()).then_some(n)
        };
        let mut longest = 0;
        let mut member = None;
        for (id, name) in &roster {
            if let Some(n) = matches(name) && n >= longest {
                member = (n > longest).then_some(id);
                longest = n;
            }
        }
        let all = matches("everyone");
        if longest == 0 && all.is_none() {
            if leading { return Err(invalid()); }
            continue;
        }
        if all == Some(longest) || (longest > 0 && member.is_none()) {
            return Err(invalid());
        }
        end = at + 1 + longest.max(all.unwrap_or(0));
        for (id, _) in &roster {
            if member.is_none_or(|m| m == id) && !targets.contains(id) {
                targets.push(id.clone());
            }
        }
    }
    if targets.is_empty() {
        match mode["kind"].as_str() {
            Some("all") => targets.extend(roster.into_iter().map(|r| r.0)),
            Some("bot") => targets.push(key(&mode["botId"])?.to_owned()),
            Some("mentions") => (),
            _ => return Err(fault("storage_error")),
        }
    }
    Ok(targets)
}

fn turns(t: &Connection, room: &str, message: Option<&str>, op: Option<&str>) -> Result<Vec<Value>> {
    t.prepare("SELECT a.operation,a.bot,a.session,a.epoch,a.state,m.message,m.seq,a.generation,CASE WHEN a.state='completed' THEN a.reply END FROM owner_group_turns a
        JOIN owner_group_messages m USING(message) WHERE m.room=?1 AND (?2 IS NULL OR m.message=?2)
        AND (?3 IS NULL OR a.operation=?3) ORDER BY a.rowid").map_err(db)?
        .query_map(params![room,message,op], |r| Ok(json!({
            "operationId":r.get::<_,String>(0)?, "botId":r.get::<_,String>(1)?,
            "sessionId":r.get::<_,String>(2)?, "generation":r.get::<_,i64>(7)?, "epoch":r.get::<_,i64>(3)?,
            "state":r.get::<_,String>(4)?,"reply":r.get::<_,Option<String>>(8)?,"messageId":r.get::<_,String>(5)?, "sequence":r.get::<_,i64>(6)?
        }))).map_err(db)?.collect::<rusqlite::Result<_>>().map_err(db)
}

fn message(t: &Connection, room: &str, id: &str) -> Result<Value> {
    let (sequence, body): (i64,String) = t.query_row(
        "SELECT seq,body FROM owner_group_messages JOIN posts USING(room,seq) WHERE room=? AND message=?",
        [room,id], |r| Ok((r.get(0)?,r.get(1)?)),
    ).map_err(db)?;
    Ok(json!({"messageId":id,"sequence":sequence,"text":body,"turns":turns(t,room,Some(id),None)?}))
}

fn send(t: &Connection, group: &Value, room: &str, q: &Value) -> Result<Value> {
    let id = q["messageId"].as_str().filter(|s| s.len() == 36 && s.bytes().enumerate().all(|(i,c)|
        if matches!(i,8|13|18|23) { c == b'-' } else { c.is_ascii_hexdigit() }
    )).ok_or_else(invalid)?;
    let text = q["text"].as_str().map(str::trim).filter(|s| !s.is_empty()
        && s.encode_utf16().count() <= 100_000 && !groups::secret_like(s)).ok_or_else(invalid)?;
    let digest = format!("{:x}", Sha256::digest(waing_bots_wire::canonical(&json!([group["id"],room,text]))));
    let stored: Option<String> = t.query_row(
        "SELECT digest FROM owner_group_messages WHERE message=?", [id], |r| r.get(0),
    ).optional().map_err(db)?;
    if let Some(saved) = stored {
        if saved != digest {
            return Err(fault("operation_conflict"));
        }
        return message(t, room, id);
    }
    if group["revision"] != q["revision"] {
        return Err(fault("stale_revision"));
    }
    let targets = audience(t, room, text, &group["replyMode"])?;
    let seq = groups::append(t, room, &Owner, text)?;
    t.execute("INSERT INTO owner_group_messages VALUES(?,?,?,?)", params![id,room,seq,digest]).map_err(db)?;
    if targets.is_empty() {
        // A mentions-only post with no addressee is visible history without a pending turn.
        t.execute("UPDATE posts SET withdrawn=1 WHERE room=? AND seq=?", params![room,seq]).map_err(db)?;
    }
    if group["id"] != room {
        t.execute("UPDATE owner_group_rooms SET title=? WHERE id=? AND title=''",
                  [groups::thread_title(text).map_err(|_| invalid())?.as_str(),room]).map_err(db)?;
    }
    for recipient in targets {
        require_enabled(t, &recipient)?;
        let supported: bool = t.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM bot_launch WHERE bot=? AND agent!=?)",
            [recipient.as_str(), EXECUTOR], |r| r.get(0),
        ).map_err(db)?;
        if !supported {
            return Err(fault("unsupported_agent"));
        }
        let route = t.query_row(
            "SELECT s.roster_id,g.anchor,g.id,m.session,m.epoch,lower(hex(randomblob(16)))
             FROM owner_group_members m JOIN owner_group_rooms r ON r.id=m.room
             JOIN owner_groups g ON g.id=r.parent JOIN settings s ON s.id=1
             WHERE m.room=? AND m.bot=? AND m.active=1",
            params![room,recipient], |r| Ok(Route {
                roster:r.get(0)?,anchor:r.get(1)?,group:r.get(2)?,session:r.get(3)?,
                epoch:r.get(4)?,operation:r.get(5)?,bot:recipient.clone(),room:room.into(),
                sequence:seq,message:id.into(),generation:1,
            }),
        ).optional().map_err(db)?.ok_or_else(|| fault("access_denied"))?;
        t.execute("INSERT INTO owner_group_turns(operation,message,bot,epoch,session,generation,digest)
            VALUES(?,?,?,?,?,?,?)", params![route.operation,id,recipient,route.epoch,route.session,
                       route.generation,route.digest(text)]).map_err(db)?;
        let prompt=history::prompt(t,&route,text)?;
        if prompt.len()>waing_bots_wire::MAX_BODY || groups::secret_like(&prompt) {return Err(invalid());}
        let inserted=t.execute("INSERT INTO owner_group_prompts(operation,bot_name,body,digest)
            SELECT ?,name,?,? FROM bots WHERE id=?",params![route.operation,prompt,route.digest(&prompt),recipient])
            .map_err(db)?;
        if inserted!=1 {return Err(denied());}
    }
    message(t, room, id)
}

fn stop(t: &Connection, room: &str, target: Option<&str>) -> Result<Value> {
    let through: i64 = t.query_row("SELECT seq FROM rooms WHERE id=?", [room], |r| r.get(0)).map_err(db)?;
    let changed = t.execute("UPDATE owner_group_members SET stopped=?3 WHERE room=?1 AND active=1
        AND (?2 IS NULL OR bot=?2)", params![room,target,through]).map_err(db)?;
    if target.is_some() && changed != 1 {
        return Err(fault("access_denied"));
    }
    let stopped = t.execute("UPDATE owner_group_turns SET state='stopped'
        WHERE state='pending' AND session IN (SELECT session FROM owner_group_members
            WHERE room=?1 AND active=1 AND (?2 IS NULL OR bot=?2))
        AND message IN (SELECT message FROM owner_group_messages WHERE room=?1 AND seq<=?3)",
        params![room,target,through]).map_err(db)?;
    let stopping = t.execute("UPDATE owner_group_turns SET state='stopping'
        WHERE state IN ('admitted','uncertain') AND session IN (SELECT session FROM owner_group_members
            WHERE room=?1 AND active=1 AND (?2 IS NULL OR bot=?2))
        AND message IN (SELECT message FROM owner_group_messages WHERE room=?1 AND seq<=?3)",
        params![room,target,through]).map_err(db)?;
    if let Some(bot) = target {
        t.execute("UPDATE prompts SET retired=1 WHERE room=?1 AND used=0 AND session IN
            (SELECT session FROM owner_group_members WHERE room=?1 AND bot=?2 AND active=1)",
            [room,bot]).map_err(db)?;
    } else {
        groups::stop_remote(t,room,None)?;
        groups::retire_prompts(t,room)?;
        t.execute("UPDATE timers SET fired=1 WHERE room=? AND fired=0", [room]).map_err(db)?;
        t.execute("UPDATE rooms SET rev=rev+1,cutoff=seq WHERE id=?", [room]).map_err(db)?;
    }
    Ok(json!({"throughSequence":through,"pendingStopped":stopped,"stopPending":stopping}))
}

fn remove(t: &Connection, group: &str) -> Result<Value> {
    let rooms = t.prepare("SELECT id FROM owner_group_rooms WHERE parent=?").map_err(db)?
        .query_map([group], |r| r.get::<_, String>(0)).map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
    for room in rooms {
        // Deleting local metadata must never consume an approval or silently
        // abandon work that has crossed into another host subsystem.
        let busy: bool = t.query_row(
            "SELECT EXISTS(SELECT 1 FROM owner_group_turns JOIN owner_group_messages USING(message)
                    WHERE room=?1 AND state NOT IN ('withdrawn','stopped','completed','cancelled','failed'))
             OR EXISTS(SELECT 1 FROM prompts WHERE room=?1 AND used=0 AND retired=0)
             OR EXISTS(SELECT 1 FROM work_items WHERE room=?1)
             OR EXISTS(SELECT 1 FROM remote_asks WHERE room=?1)
             OR EXISTS(SELECT 1 FROM timers WHERE room=?1 AND fired=0)
             OR EXISTS(SELECT 1 FROM members WHERE room=?1)
             OR EXISTS(SELECT 1 FROM histories WHERE room=?1)
             OR EXISTS(SELECT 1 FROM posts p WHERE p.room=?1 AND NOT EXISTS(
                 SELECT 1 FROM owner_group_messages m WHERE m.room=p.room AND m.seq=p.seq))",
            [&room], |r| r.get(0),
        ).map_err(db)?;
        if busy { return Err(fault("work_active")); }
        let threads: bool = t.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='group_threads')",
            [], |r| r.get(0),
        ).map_err(db)?;
        if threads && t.query_row("SELECT EXISTS(SELECT 1 FROM group_threads WHERE room=?)",
            [&room], |r| r.get::<_,bool>(0)).map_err(db)?
        {
            return Err(fault("work_active"));
        }
        for statement in [
            "DELETE FROM owner_group_turns WHERE message IN (SELECT message FROM owner_group_messages WHERE room=?)",
            "DELETE FROM owner_group_messages WHERE room=?",
            "DELETE FROM owner_group_members WHERE room=?",
            "DELETE FROM owner_group_rooms WHERE id=?",
            "DELETE FROM room_sidebar WHERE room=?",
            "DELETE FROM posts WHERE room=?",
            "DELETE FROM rooms WHERE id=?",
        ] {
            t.execute(statement, [&room]).map_err(db)?;
        }
    }
    t.execute("DELETE FROM owner_groups WHERE id=?", [group]).map_err(db)?;
    Ok(json!({"deleted":true}))
}

fn read(t: &Connection, room: &str, group: Value, q: &Value) -> Result<Value> {
    let before = q.get("beforeSequence").map(|n| n.as_i64().filter(|v| *v > 0)
        .ok_or_else(invalid)).transpose()?;
    let mut query = t.prepare("SELECT message FROM owner_group_messages WHERE room=?1
        AND (?2 IS NULL OR seq<?2) ORDER BY seq DESC LIMIT 41").map_err(db)?;
    let mut messages = vec![];
    let mut budget = waing_bots_wire::MAX_BODY.saturating_sub(group.to_string().len() + 16384);
    let mut more = false;
    for item in query.query_map(params![room,before], |r| r.get::<_,String>(0)).map_err(db)? {
        let row = message(t, room, &item.map_err(db)?)?;
        let size = row.to_string().len() + 1;
        if messages.len() == 40 || size > budget {
            if messages.is_empty() { return Err(fault("frame_too_large")); }
            more = true;
            break;
        }
        budget -= size;
        messages.push(row);
    }
    messages.reverse();
    Ok(json!({"group":group,"members":members(t,room)?,"messages":messages,"more":more}))
}

fn apply(t: &Transaction<'_>, bot: &str, action: &str, q: &Value, order: &[(String, Option<i64>)]) -> Result<Value> {
    if action != "stop" {
        require_switch(t)?;
    }
    t.execute_batch(TABLES).map_err(db)?;
    t.execute_batch("CREATE TABLE IF NOT EXISTS room_sidebar(room TEXT PRIMARY KEY,position INTEGER NOT NULL);")
        .map_err(db)?;
    if action == "list" {
        let mut groups = vec![];
        for (id, position) in order {
            let exists = t.query_row("SELECT EXISTS(SELECT 1 FROM owner_groups WHERE id=? AND anchor=?)",
                [id.as_str(),bot], |r| r.get::<_,bool>(0)).map_err(db)?;
            if exists {
                let mut row = summary(t,bot,id)?;
                if let Some(n) = position { row["sidebarOrder"] = json!(n); }
                groups.push(row);
            }
        }
        return Ok(json!({"groups":groups}));
    }
    if action == "create" {
        require_enabled(t, bot)?;
        let roster = ids(&q["botIds"])?;
        let group = room_id(t)?;
        let mode = json!({"kind":"bot","botId":roster[0]});
        t.execute("INSERT INTO owner_groups(id,anchor,name,reply) VALUES(?,?,?,?)",
            params![group,bot,label(&q["name"])?,mode.to_string()]).map_err(db)?;
        add_room(t,bot,&group,&group,&roster)?;
        return Ok(json!({"group":summary(t,bot,&group)?}));
    }
    let group = key(&q["groupId"])?;
    let room = q.get("threadId").map(key).transpose()?.unwrap_or(group);
    if room == group && q.get("threadId").is_some() { return Err(invalid()); }
    current(t,bot,group,room)?;
    if action == "stop" {
        return stop(t,room,q.get("targetBotId").map(key).transpose()?);
    }
    if action == "delete" {
        return remove(t, group);
    }
    if action == "turnRows" {
        let items = turns(t,room,None,Some(key(&q["operationId"])?))?;
        if items.is_empty() { return Err(fault("access_denied")); }
        return Ok(json!({"items":items}));
    }
    let prior = summary(t,bot,group)?;
    match action {
        "read" => return read(t,room,prior,q),
        "update" => {
            if q["revision"] != prior["revision"] { return Err(fault("stale_revision")); }
            update(t,group,&prior,q)?;
        }
        "newThread" => {
            let bots = member_ids(t,group)?;
            if bots.is_empty() { return Err(fault("bot_missing")); }
            let id = room_id(t)?;
            add_room(t,bot,group,&id,&bots.iter().map(String::as_str).collect::<Vec<_>>())?;
            return Ok(json!({"threadId":id,"group":summary(t,bot,group)?}));
        }
        "renameThread" if room != group => {
            let text = q["title"].as_str().ok_or_else(invalid)?;
            if groups::secret_like(text) { return Err(invalid()); }
            let title = groups::thread_title(text).map_err(|_| invalid())?;
            t.execute("UPDATE owner_group_rooms SET title=? WHERE id=?", [title.as_str(),room]).map_err(db)?;
        }
        "send" => {
            t.execute_batch(crate::identity::TABLES).map_err(db)?;
            return Ok(json!({"message":send(t,&prior,room,q)?}));
        }
        _ => return Err(invalid()),
    }
    Ok(json!({"group":summary(t,bot,group)?}))
}

pub(super) fn handle(host: &Host, panel: &Value) -> Result<Value> {
    let bot = key(&panel["bot"])?;
    let q = &panel["request"];
    let action = q["action"].as_str().ok_or_else(invalid)?;
    let fields: &[&str] = match action {
        "list" => &[],
        "create" => &["name","botIds"],
        "update" => &["groupId","revision","name","botIds","replyMode"],
        "reorder" => &["groupId","sidebarOrder"],
        "read" => &["groupId","threadId","beforeSequence"],
        "turnRows" => &["groupId","threadId","operationId"],
        "send" => &["groupId","threadId","revision","messageId","text"],
        "stop" => &["groupId","threadId","targetBotId"],
        "newThread" | "delete" => &["groupId"],
        "renameThread" => &["groupId","threadId","title"],
        _ => return Err(invalid()),
    };
    if q.as_object().ok_or_else(invalid)?.keys().any(|k| k != "action" && !fields.contains(&k.as_str()))
        || (matches!(action,"send"|"update") && !q["revision"].as_i64().is_some_and(|n| n > 0))
    {
        return Err(invalid());
    }
    let data = host.with_recovery(&format!("owner-rooms:{bot}"), || {
        let status = host.bot_status(&super::owner(bot))?;
        if !status.enabled && action == "list" {
            return Ok(json!({"groups":[]}));
        }
        if action == "reorder" {
            let group = key(&q["groupId"])?;
            let order = q["sidebarOrder"].as_i64().filter(|n| (0..=9_007_199_254_740_991).contains(n))
                .ok_or_else(invalid)?;
            host.lifecycle(|t| {
                t.execute_batch(TABLES).map_err(db)?;
                current(t,bot,group,group)
            })?;
            host.set_room_sidebar_order(bot,group,&Owner,order)?;
            return Ok(json!({"ok":true}));
        }
        let order = if action == "list" { host.room_sidebar(bot,&Owner)? } else { vec![] };
        host.lifecycle(|t| apply(t,bot,action,q,&order))
    })?;
    Ok(json!({"panel":"rooms","data":data}))
}

/// Supplied from authenticated host session state. No panel request accepts
/// a grant, a dispatch result or an acknowledgement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Route {
    pub roster: String,
    pub anchor: String,
    pub group: String,
    pub room: String,
    pub message: String,
    pub sequence: i64,
    pub bot: String,
    pub session: String,
    pub generation: i64,
    pub epoch: i64,
    pub operation: String,
}

impl Route {
    fn digest(&self, text: &str) -> String {
        let input = json!(["owner-room",self.roster,self.anchor,self.group,self.room,self.message,
            self.sequence,self.bot,self.session,self.generation,self.epoch,self.operation,text]);
        format!("{:x}", Sha256::digest(waing_bots_wire::canonical(&input)))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Grant {
    pub route: Route,
    pub background: bool,
    pub approved: bool,
}

#[derive(Clone)]
pub(crate) struct Reservation {
    pub route: Route,
    pub digest: String,
    pub text: String,
}

pub(crate) enum Observation {
    Unknown,
    Absent,
    Failed { route: Route, digest: String, receipt: Option<String> },
    Confirmed { route: Route, digest: String, receipt: String, reply: Option<String> },
    Cancelled { route: Route, digest: String, receipt: String },
}

/// The trusted adapter checks the live principal and policy on every authorize.
/// Admission is only the short idempotent Core write. It must never wait for
/// model completion. A missing response cannot prove absence.
pub(crate) trait GroupDispatch {
    fn transactional_claim(&self)->bool {false}
    fn authorize(&self) -> Result<Grant>;
    fn lookup(&mut self, route: &Route) -> Result<Observation>;
    fn admit(&mut self, turn: &Reservation) -> Result<Observation>;
    fn cancel(&mut self, _route: &Route) -> Result<Observation> {
        Ok(Observation::Unknown)
    }
}

struct Pending {
    turn: Reservation,
    state: String,
    receipt: Option<String>,
    reply: Option<String>,
}

fn denied() -> waing_bots_wire::Fault { fault("access_denied") }
fn conflict() -> waing_bots_wire::Fault { fault("operation_conflict") }

fn reservation(t: &Connection, route: &Route) -> Result<Pending> {
    current(t, &route.anchor, &route.group, &route.room)?;
    let pending = t.query_row(
        "SELECT p.body,a.digest,a.state,a.receipt,a.reply FROM owner_group_turns a
         JOIN owner_group_messages m USING(message) JOIN posts p USING(room,seq)
         JOIN owner_group_members b ON b.room=m.room AND b.bot=a.bot
            AND b.session=a.session AND b.epoch=a.epoch
         WHERE a.operation=? AND m.message=? AND m.room=? AND m.seq=? AND a.bot=?
           AND a.session=? AND a.generation=? AND a.epoch=? AND b.active=1
           AND (b.stopped<m.seq OR a.state IN ('stopping','stopped','failed','cancelled'))
           AND a.state IN ('pending','uncertain','admitted','completed','stopping','failed','stopped','cancelled')
           AND (p.withdrawn=0 OR a.state IN ('completed','failed','stopped','cancelled'))
           AND (a.state='stopping' OR NOT EXISTS(SELECT 1 FROM bot_launch WHERE bot=a.bot AND agent!=?))",
        params![route.operation,route.message,route.room,route.sequence,route.bot,
                route.session,route.generation,route.epoch,EXECUTOR],
        |r| Ok(Pending {
            turn: Reservation {route:route.clone(),text:r.get(0)?,digest:r.get(1)?},
            state:r.get(2)?,receipt:r.get(3)?,reply:r.get(4)?,
        }),
    ).optional().map_err(db)?.ok_or_else(denied)?;
    // A stop can still be reconciled during Skip or after pause. That path
    // never admits an operation or exposes the body of a late reply.
    if pending.state != "stopping" {
        require_enabled(t, &route.bot)?;
    }
    if pending.turn.digest != route.digest(&pending.turn.text) {
        return Err(conflict());
    }
    Ok(pending)
}

fn recheck(dispatch: &dyn GroupDispatch, expected: &Grant) -> Result<()> {
    if &dispatch.authorize()? != expected { return Err(denied()); }
    Ok(())
}

impl Host {
    /// Claims use the reserved operation, even across host restart. A caller
    /// without provider approval cannot advance a reservation or read a reply.
    pub(crate) fn deliver_group(&self, dispatch: &mut dyn GroupDispatch) -> Result<Option<String>> {
        let grant = dispatch.authorize()?;
        let route = &grant.route;
        if grant.background || route.roster != self.roster_id {
            return Err(denied());
        }
        if !grant.approved { return Ok(None); }
        self.with_recovery(&format!("group-delivery:{}",route.operation), || {
            let saved = self.with_tables(TABLES, |t| reservation(t,route))?;
            if saved.state != "stopping" {
                self.check_bot_start(&route.bot)?;
            }
            if matches!(saved.state.as_str(),"failed"|"stopped"|"cancelled") {
                recheck(dispatch,&grant)?;
                return Ok(None);
            }
            if saved.state == "completed" {
                if dispatch.transactional_claim() {
                    let Observation::Confirmed { route:bound,digest,receipt,reply:Some(reply) } =
                        dispatch.lookup(route)? else {return Err(conflict());};
                    if bound!=*route || digest!=saved.turn.digest ||
                        !runner::same_completion(saved.receipt.as_deref(),saved.reply.as_deref(),&receipt,&reply) {
                        return Err(conflict());
                    }
                }
                recheck(dispatch,&grant)?;
                return self.with_tables(TABLES, |t| {
                    let latest = reservation(t,route)?;
                    if latest.receipt.is_none() || latest.reply.is_none() || latest.state!="completed"
                        || latest.receipt!=saved.receipt || latest.reply!=saved.reply { return Err(conflict()); }
                    Ok(latest.reply)
                });
            }
            let mut observed = dispatch.lookup(route)?;
            if matches!(observed, Observation::Absent) && saved.state == "pending" {
                observed = self.with_recovery(&format!("owner-rooms:{}",route.anchor), || {
                    let _gate = self.starts.read().map_err(|_| fault("host_busy"))?;
                    self.check_bot_start(&route.bot)?;
                    recheck(dispatch,&grant)?;
                    let turn = self.with_tables(TABLES, |t| {
                        let latest = reservation(t,route)?;
                        if latest.state != "pending" || latest.turn.digest != saved.turn.digest {
                            return Err(conflict());
                        }
                        let earlier: bool = t.query_row(
                            "SELECT EXISTS(SELECT 1 FROM owner_group_turns a JOIN owner_group_messages m
                             USING(message) WHERE a.session=? AND m.seq<?
                             AND a.state IN ('pending','uncertain','admitted','stopping'))",
                            params![route.session,route.sequence], |r| r.get(0),
                        ).map_err(db)?;
                        if earlier { return Err(fault("session_busy")); }
                        if !dispatch.transactional_claim() {
                            t.execute("UPDATE owner_group_turns SET state='uncertain' WHERE operation=?",
                                      [&route.operation]).map_err(db)?;
                        }
                        Ok(latest.turn)
                    })?;
                    // The runner takes its own start guard and revalidates this
                    // reservation in the dispatch transaction. Avoid nested
                    // reader acquisition behind a waiting policy writer.
                    drop(_gate);
                    dispatch.admit(&turn)
                })?;
            }
            if saved.state == "stopping"
                && let Observation::Confirmed { reply:None, route:r, digest, receipt } = &observed
            {
                if r != route || digest != &saved.turn.digest || receipt.is_empty() {
                    return Err(conflict());
                }
                recheck(dispatch,&grant)?;
                self.with_tables(TABLES, |t| {
                    let latest = reservation(t,route)?;
                    if latest.state != "stopping" || latest.receipt.as_ref().is_some_and(|prior| prior != receipt) {
                        return Err(conflict());
                    }
                    t.execute("UPDATE owner_group_turns SET receipt=? WHERE operation=?",
                              params![receipt,route.operation]).map_err(db)?;
                    Ok(())
                })?;
                observed = dispatch.cancel(route)?;
            }
            let (bound, digest, receipt, reply, cancelled) = match observed {
                Observation::Unknown | Observation::Absent => return Ok(None),
                Observation::Failed{route:bound,digest,receipt}=>{
                    if bound!=*route || digest!=saved.turn.digest {return Err(conflict());}
                    recheck(dispatch,&grant)?;
                    return self.with_tables(TABLES,|t|{
                        let latest=reservation(t,route)?;
                        if latest.receipt.is_some() && latest.receipt!=receipt {return Err(conflict());}
                        t.execute("UPDATE owner_group_turns SET state='failed',receipt=?,reply=NULL WHERE operation=?",
                            params![receipt,route.operation]).map_err(db)?;
                        t.execute("UPDATE posts SET withdrawn=1 WHERE room=? AND seq=?
                            AND NOT EXISTS(SELECT 1 FROM owner_group_turns WHERE message=?
                            AND state IN ('pending','uncertain','admitted','stopping'))
                            AND NOT EXISTS(SELECT 1 FROM remote_asks WHERE room=? AND seq=?)",
                            params![route.room,route.sequence,route.message,route.room,route.sequence]).map_err(db)?;
                        Ok(None)
                    });
                }
                Observation::Confirmed {route,digest,receipt,reply} => (route,digest,receipt,reply,false),
                Observation::Cancelled {route,digest,receipt} => (route,digest,receipt,None,true),
            };
            if bound != *route || digest != saved.turn.digest || receipt.is_empty()
                || reply.as_ref().is_some_and(|v| groups::secret_like(v) || v.len() > waing_bots_wire::MAX_BODY)
            {
                return Err(conflict());
            }
            recheck(dispatch,&grant)?;
            self.with_tables(TABLES, |t| {
                let latest = reservation(t,route)?;
                if latest.turn.digest != digest || latest.receipt.is_some_and(|prior| prior != receipt) {
                    return Err(conflict());
                }
                let state = match (cancelled, latest.state.as_str(), reply.is_some()) {
                    (true, _, _) => "cancelled",
                    (_, "stopping", true) => "stopped",
                    (_, "stopping", false) => "stopping",
                    (_, _, true) => "completed",
                    _ => "admitted",
                };
                let visible = reply.filter(|_| state == "completed");
                t.execute("UPDATE owner_group_turns SET state=?,receipt=?,reply=? WHERE operation=?",
                    params![state,receipt,visible,route.operation]).map_err(db)?;
                Ok(visible)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{GroupDispatch, Grant, Observation, Reservation, Route, runner};
    use crate::{Host, Result, ipc};
    use serde_json::{Value, json};

    fn bot(h: &Host, name: &str) -> String {
        let v = h.roster_change("local", json!({"action":"bots.create","target":"local",
            "operation_id":format!("create-{name}"),"name":name})).unwrap();
        v["bot"]["id"].as_str().unwrap().into()
    }

    fn request(h: &Host, bot: &str, request: Value) -> Result<Value> {
        let q = json!({"panel":"rooms","roster":h.roster_id,"bot":bot,"request":request});
        ipc::panel(h, &q, None, &ipc::telegram::State::default()).map(|v| v["data"].clone())
    }

    #[test]
    fn only_the_live_member_can_dispatch_the_exact_reserved_group_body() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let a = bot(&h, "Atlas");
        let b = bot(&h, "Iris");
        let group = request(&h,&a,json!({"action":"create","name":"Pair","botIds":[a,b]}))
            .unwrap()["group"]["id"].clone();
        let post = request(&h,&a,json!({"action":"send","groupId":group,"revision":1,
            "messageId":"00000000-0000-4000-8000-000000000023","text":"@Iris hello"})).unwrap();
        let target = &post["message"]["turns"][0];
        let session = target["sessionId"].as_str().unwrap();
        let op = target["operationId"].as_str().unwrap();
        let q = json!({"panel":"room-run","bot":b,"session":session,"op":op,"roster":h.roster_id});
        let check = |who:&str,body:&str| super::runner::check(&h.connection().unwrap(),session,1,who,op,body,"fixture");
        assert!(check(&b,"@Iris hello").is_err());
        let mut forged = q.clone();
        forged["bot"] = json!(a);
        assert!(super::runner::resolve(&h,&forged).is_err());
        assert!(super::runner::resolve(&h,&q).is_ok());
        assert!(ipc::panel(&h,&q,None,&ipc::telegram::State::default()).is_err());
        let later = request(&h,&a,json!({"action":"send","groupId":group,"revision":1,
            "messageId":"00000000-0000-4000-8000-000000000024","text":"@Iris again"})).unwrap();
        let mut second = q.clone();
        second["op"]=later["message"]["turns"][0]["operationId"].clone();
        assert_eq!(super::runner::resolve(&h,&second).unwrap_err().code,"session_busy");
        let route=super::runner::resolve(&h,&q).unwrap();
        let text=h.with_tables(super::TABLES,|t|super::runner::freeze(t,&route,"fixture")).unwrap();
        {
            let mut conn=h.connection().unwrap();
            let tx=conn.transaction().unwrap();
            tx.execute("INSERT OR REPLACE INTO bot_launch(bot,agent,model,skills,projects)
                VALUES(?,?,?,'[]','[]')",rusqlite::params![b,crate::session_adapter::EXECUTOR,"fixture"]).unwrap();
            assert!(super::runner::check(&tx,session,1,&b,op,&text,"changed").is_err());
            super::runner::check(&tx,session,1,&b,op,&text,"fixture").unwrap();
            // Interrupted admission must leave the pending reservation intact.
            tx.rollback().unwrap();
        }
        assert_eq!(super::reservation(&h.connection().unwrap(),&route).unwrap().state,"pending");
        assert!(check(&a,"@Iris hello").is_err());
        assert!(check(&b,"altered").is_err());
        check(&b,&text).unwrap();
        request(&h,&a,json!({"action":"stop","groupId":group,"targetBotId":b})).unwrap();
        assert!(check(&b,&text).is_err());
    }

    #[test]
    fn a_failed_provider_turn_does_not_keep_membership_busy() {
        let dir=crate::test_profile();
        let h=crate::open(dir.path()).unwrap();
        let a=bot(&h,"Atlas");
        let b=bot(&h,"Iris");
        let group=request(&h,&a,json!({"action":"create","name":"Pair","botIds":[a,b]}))
            .unwrap()["group"]["id"].clone();
        let sent=request(&h,&a,json!({"action":"send","groupId":group,"revision":1,
            "messageId":"00000000-0000-4000-8000-000000000031","text":"@Iris hello"})).unwrap();
        let turn=&sent["message"]["turns"][0];
        h.connection().unwrap().execute("UPDATE owner_group_turns SET state='failed' WHERE operation=?",
            [turn["operationId"].as_str().unwrap()]).unwrap();
        request(&h,&a,json!({"action":"update","groupId":group,"revision":1,"botIds":[a]})).unwrap();
        request(&h,&a,json!({"action":"delete","groupId":group})).unwrap();
    }

    #[test]
    fn stop_and_revoke() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let a = bot(&h, "Atlas");
        let b = bot(&h, "Iris");
        let call = |q| request(&h, &a, q).unwrap();
        let group = call(json!({"action":"create","name":"Work","botIds":[a,b]}))["group"].clone();
        let id = &group["id"];
        let send = |n, text: &str, revision| call(json!({"action":"send","groupId":id,
            "revision":revision,"messageId":format!("00000000-0000-4000-8000-{n:012}"),"text":text}));
        let first = send(1, "@Iris One", 1);
        send(2, "@Iris Two", 1);
        let stop = call(json!({"action":"stop","groupId":id,"targetBotId":b}));
        assert_eq!(stop["throughSequence"], 2);
        assert!(h.pending(id.as_str().unwrap(), &crate::turns::Audience::Owner).unwrap().is_empty());
        let later = send(3, "@Iris Three", 1);
        assert_eq!(later["message"]["turns"][0]["state"], "pending");
        let all = send(4, "@everyone Four", 1);
        assert_eq!(all["message"]["turns"].as_array().unwrap().len(), 2);
        let old = &first["message"]["turns"][0];
        call(json!({"action":"update","groupId":id,"revision":1,"botIds":[a]}));
        let rejoined = call(json!({"action":"update","groupId":id,"revision":2,"botIds":[a,b]}));
        let fresh = &rejoined["group"]["members"][1];
        assert_ne!(fresh["sessionId"], old["sessionId"]);
        assert!(fresh["epoch"].as_u64().unwrap() > old["epoch"].as_u64().unwrap());
        assert_eq!(runner::resolve(&h, &json!({
            "panel":"room-run","roster":h.roster_id,"bot":b,
            "session":old["sessionId"],"op":old["operationId"]
        })).unwrap_err().code, "access_denied");
        let page = call(json!({"action":"read","groupId":id}));
        let messages = page["messages"].as_array().unwrap();
        assert_eq!(messages[0]["turns"][0]["state"], "stopped");
        assert_eq!(messages[1]["turns"][0]["state"], "stopped");
        assert_eq!(messages[2]["turns"][0]["state"], "withdrawn");
        assert_eq!(messages[3]["turns"][0]["state"], "pending");
        assert_eq!(messages[3]["turns"][1]["state"], "withdrawn");
        assert_eq!(h.pending(id.as_str().unwrap(), &crate::turns::Audience::Owner).unwrap(),
                   vec![(4, "@everyone Four".into())]);
        let again = send(1, "@Iris One", 1);
        assert_eq!(again["message"]["turns"][0]["sessionId"], old["sessionId"]);
        assert_eq!(again["message"]["turns"][0]["state"], "stopped");
        let quoted = send(5, "`@Iris` and \"@Iris\"", 3);
        assert_eq!(quoted["message"]["turns"][0]["botId"], a);
        h.set_team_blocked(true).unwrap();
        assert_eq!(call(json!({"action":"list"})), json!({"groups":[]}));
        assert_eq!(call(json!({"action":"stop","groupId":id}))["throughSequence"], 5);
    }

    struct Driver {
        grant: Grant,
        saved: Option<Reservation>,
        admissions: usize,
        unknown: bool,
        wrong_thread: bool,
        running: bool,
        cancelled: bool,
    }

    impl GroupDispatch for Driver {
        fn authorize(&self) -> Result<Grant> { Ok(self.grant.clone()) }
        fn lookup(&mut self, _: &Route) -> Result<Observation> {
            if self.unknown { return Ok(Observation::Unknown); }
            let Some(turn) = &self.saved else { return Ok(Observation::Absent); };
            let mut route = turn.route.clone();
            if self.wrong_thread { route.room = "different".into(); }
            Ok(Observation::Confirmed {
                route, digest:turn.digest.clone(), receipt:"receipt-1".into(),
                reply:(!self.running).then(|| "answer".into()),
            })
        }
        fn admit(&mut self, turn: &Reservation) -> Result<Observation> {
            self.admissions += 1;
            self.saved = Some(turn.clone());
            Err(crate::fault("host_unavailable"))
        }
        fn cancel(&mut self, route: &Route) -> Result<Observation> {
            if !self.cancelled { return Ok(Observation::Unknown); }
            let turn = self.saved.as_ref().unwrap();
            assert_eq!(route,&turn.route);
            Ok(Observation::Cancelled {
                route:route.clone(),digest:turn.digest.clone(),receipt:"receipt-1".into(),
            })
        }
    }

    #[test]
    fn restart_after_admission_checks_the_original_member_thread_and_receipt() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let a = bot(&h,"Atlas");
        let b = bot(&h,"Iris");
        let group = request(&h,&a,json!({"action":"create","name":"Pair","botIds":[a,b]}))
            .unwrap()["group"]["id"].as_str().unwrap().to_owned();
        let room = request(&h,&a,json!({"action":"newThread","groupId":group}))
            .unwrap()["threadId"].as_str().unwrap().to_owned();
        let message = "00000000-0000-4000-8000-000000000001";
        let saved = request(&h,&a,json!({"action":"send","groupId":group,"threadId":room,
            "revision":1,"messageId":message,"text":"@Iris question"})).unwrap();
        let target = &saved["message"]["turns"][0];
        let route = Route {
            roster:h.roster_id.clone(), anchor:a.clone(), group:group.clone(), room:room.clone(),
            message:message.into(), bot:b.clone(), session:target["sessionId"].as_str().unwrap().into(),
            generation:1, epoch:1, sequence:1, operation:target["operationId"].as_str().unwrap().into(),
        };
        let mut driver = Driver {
            grant:Grant { route, background:true, approved:true },
            saved:None, admissions:0, unknown:false, wrong_thread:false,
            running:false, cancelled:false,
        };
        assert_eq!(h.deliver_group(&mut driver).unwrap_err().code, "access_denied");
        driver.grant.background = false;
        driver.grant.approved = false;
        assert_eq!(h.deliver_group(&mut driver).unwrap(), None);
        assert_eq!(driver.admissions, 0);
        driver.grant.approved = true;
        assert_eq!(h.deliver_group(&mut driver).unwrap_err().code, "host_unavailable");
        drop(h);
        let h = crate::open(dir.path()).unwrap();
        driver.unknown = true;
        assert_eq!(h.deliver_group(&mut driver).unwrap(), None);
        driver.unknown = false;
        driver.wrong_thread = true;
        assert_eq!(h.deliver_group(&mut driver).unwrap_err().code, "operation_conflict");
        driver.wrong_thread = false;
        assert_eq!(h.deliver_group(&mut driver).unwrap().as_deref(), Some("answer"));
        assert_eq!(h.deliver_group(&mut driver).unwrap().as_deref(), Some("answer"));
        assert_eq!(driver.admissions, 1);
        request(&h,&a,json!({"action":"update","groupId":group,"revision":1,"botIds":[a]})).unwrap();
        request(&h,&a,json!({"action":"update","groupId":group,"revision":2,"botIds":[a,b]})).unwrap();
        assert_eq!(h.deliver_group(&mut driver).unwrap_err().code, "access_denied");
        assert_eq!(driver.admissions, 1);
    }

    #[test]
    fn stopping_after_a_lost_response_needs_a_verified_outcome_even_during_skip() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let a = bot(&h, "Atlas");
        let group = request(&h,&a,json!({"action":"create","name":"Work","botIds":[a]}))
            .unwrap()["group"]["id"].as_str().unwrap().to_owned();
        let message = "00000000-0000-4000-8000-000000000001";
        let saved = request(&h,&a,json!({"action":"send","groupId":group,
            "revision":1,"messageId":message,"text":"question"})).unwrap();
        let target = &saved["message"]["turns"][0];
        let route = Route {
            roster:h.roster_id.clone(), anchor:a.clone(), group:group.clone(), room:group.clone(),
            message:message.into(), bot:a.clone(), session:target["sessionId"].as_str().unwrap().into(),
            generation:1, epoch:1, sequence:1, operation:target["operationId"].as_str().unwrap().into(),
        };
        let mut driver = Driver {
            grant:Grant {route, background:false, approved:true},
            saved:None, admissions:0, unknown:false, wrong_thread:false,
            running:true, cancelled:false,
        };
        assert_eq!(h.deliver_group(&mut driver).unwrap_err().code, "host_unavailable");
        h.set_team_blocked(true).unwrap();
        let stop = request(&h,&a,json!({"action":"stop","groupId":group})).unwrap();
        assert_eq!(stop["pendingStopped"], 0);
        assert_eq!(stop["stopPending"], 1);
        assert_eq!(h.deliver_group(&mut driver).unwrap(),None);
        driver.cancelled = true;
        assert_eq!(h.deliver_group(&mut driver).unwrap(),None);
        h.set_team_blocked(false).unwrap();
        let result = request(&h,&a,json!({"action":"turnRows","groupId":group,
            "operationId":target["operationId"]})).unwrap();
        assert_eq!(result["items"][0]["state"], "cancelled");
        assert_eq!(driver.admissions,1);
    }
}
