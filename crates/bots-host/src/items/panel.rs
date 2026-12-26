//! Owner-only item creation and the pages missing from the active inbox.
//! Called after the profile handshake, roster, bot and exact frame checks.
use super::{Assignee, Close, Guard, Status, Writer, close_in, guard, schema};
use crate::{
    Host, Result, fault,
    groups::{db, secret_like},
    store::require_enabled,
};
use crate::{ipc::visible_text, turns::Audience};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(crate) mod owner;

pub(crate) fn create(host: &Host, bot: &str, session: &str, op: &str, text: &str) -> Result<Value> {
    let title = text.trim();
    if title.is_empty()
        || text.chars().any(char::is_control)
        || title.chars().count() > 200
        || secret_like(title)
        || op.len() != 32
        || !op
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return Err(fault("invalid_request"));
    }
    host.lifecycle(|t| {
        require_enabled(t, bot)?;
        // Never follow Home to a different conversation after the prompt opened.
        if crate::chats::owner_home(t, bot)?.as_deref() != Some(session) {
            return Err(fault("chat_replaced"));
        }
        let eligible: bool = t
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_chats WHERE bot=? AND id=? AND viewer='owner'
              AND visible AND NOT retired AND NOT background AND home)
              AND NOT EXISTS(SELECT 1 FROM rooms WHERE id=? AND bot IS NOT ?)",
                params![bot, session, session, bot],
                |r| r.get(0),
            )
            .map_err(db)?;
        if !eligible {
            return Err(fault("chat_replaced"));
        }
        // The request key is also the item id. The first creation, room
        // association and idempotence check all use the same writer transaction.
        let existing: Option<bool> = t
            .query_row(
                "SELECT room=? AND title=? FROM work_items WHERE id=?",
                params![session, title, op],
                |r| r.get(0),
            )
            .optional()
            .map_err(db)?;
        match existing {
            Some(false) => return Err(fault("operation_conflict")),
            Some(true) => {}
            None => {
                t.execute(
                    "INSERT INTO rooms(id,bot) VALUES(?,?) ON CONFLICT(id) DO NOTHING",
                    [session, bot],
                )
                .map_err(db)?;
                t.execute(
                    "INSERT INTO work_items(id,room,title,priority) VALUES(?,?,?,0)",
                    [op, session, title],
                )
                .map_err(db)?;
            }
        }
        Ok(json!({"id":op}))
    })
}

pub(crate) fn targets(host: &Host, bot: &str) -> Result<Value> {
    host.lifecycle(|t| {
        require_enabled(t, bot)?;
        crate::chats::owner_home(t, bot)?;
        let mut q = t
            .prepare(
                "SELECT c.id,c.title,c.home FROM bot_chats c
             WHERE c.bot=? AND c.viewer='owner' AND c.visible AND NOT c.retired AND NOT c.background
             ORDER BY c.home DESC,c.rowid DESC LIMIT 50",
            )
            .map_err(db)?;
        let chats = q
            .query_map([bot], |r| {
                let title = visible_text(&r.get::<_, String>(1)?);
                Ok(json!({"id":r.get::<_,String>(0)?,"title":title,"home":r.get::<_,bool>(2)?}))
            })
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        Ok(json!({"chats":chats}))
    })
}

const PAGE: usize = 10;

pub(crate) fn page(host: &Host, bot: &str, closed: bool, before: &str) -> Result<Value> {
    let cursor = if before.is_empty() {
        i64::MAX
    } else {
        before
            .parse::<i64>()
            .ok()
            .filter(|n| n.to_string() == before && *n != 0)
            .ok_or_else(|| fault("invalid_request"))?
    };
    host.lifecycle(|t|{
        require_enabled(t,bot)?;
        crate::chats::owner_home(t,bot)?;
        // The event sequence is shared across all rooms. A newer close does
        // not shift an older page. Old rows without events sort after them.
        let mut q=t.prepare(
            "WITH matching AS (
               SELECT i.id,i.title,i.status,i.body,i.rev,
                      coalesce((SELECT e.rowid FROM item_events e WHERE e.item=i.id AND e.rev=i.rev),-i.rowid) AS activity
               FROM work_items i JOIN rooms r ON i.room=r.id
               LEFT JOIN bot_chats c ON c.id=i.room
               WHERE r.bot=?1 AND (c.id IS NULL OR (c.bot=?1 AND c.viewer='owner' AND NOT c.background)) AND CASE WHEN ?2 THEN i.status IN (4,5)
                    ELSE i.status<4 AND i.snooze>CAST(unixepoch('subsec')*1000 AS INTEGER) END
            )
            SELECT id,title,status,body,rev,activity,total
              FROM (SELECT count(*) AS total FROM matching)
              LEFT JOIN (SELECT * FROM matching WHERE activity<?3 ORDER BY activity DESC LIMIT ?4)
              ON true ORDER BY activity DESC"
        ).map_err(db)?;
        let mut rows=q.query(params![bot,closed,cursor,PAGE as i64 + 1]).map_err(db)?;
        let mut items=Vec::new();
        let mut count=0_i64;
        let mut next=None;
        let mut last=0_i64;
        while let Some(r)=rows.next().map_err(db)? {
            if items.len()==PAGE {next=Some(last.to_string());break;}
            count=r.get(6).map_err(db)?;
            let Some(activity)=r.get::<_,Option<i64>>(5).map_err(db)? else {break;};
            last=activity;
            let status=match r.get::<_,i64>(2).map_err(db)? {
                4=>"done",
                5=>"canceled",
                0..=3=>"snoozed",
                _=>return Err(fault("storage_error")),
            };
            let title=visible_text(&r.get::<_,String>(1).map_err(db)?);
            let body=visible_text(&r.get::<_,String>(3).map_err(db)?);
            items.push(json!({"id":r.get::<_,String>(0).map_err(db)?, "title":title,
                "status":status,"body":body,"revision":r.get::<_,i64>(4).map_err(db)?}));
        }
        let mut page=json!({"count":count,"items":items});
        if let Some(cursor)=next {page["next"]=json!(cursor);}
        Ok(page)
    })
}

// A page carries only a digest of the checked links, never their raw contents.
// The check and write share the domain transaction so a stale menu cannot
// authorize a different ask, assignment or closure.
struct Snapshot {
    rev: i64,
    title: String,
    body: String,
    status: i64,
    question: Option<i64>,
    guard: Guard,
    stamp: String,
    snoozed: bool,
}

impl Snapshot {
    fn can_answer(&self) -> bool {
        self.question.is_some()
            && self.status == Status::NeedsYou as i64
            && !self.body.trim().is_empty()
            && !secret_like(&self.body)
            && visible_text(&self.body) == self.body
    }
}

fn snapshot(t: &rusqlite::Connection, bot: &str, item: &str) -> Result<Snapshot> {
    require_enabled(t, bot)?;
    crate::chats::owner_home(t, bot)?;
    schema(t)?;
    let (room,rev,title,body,status,question,snoozed):(String,i64,String,String,i64,Option<i64>,bool)=t.query_row(
        "SELECT i.room,i.rev,i.title,i.body,i.status,s.question,coalesce(i.snooze>unixepoch('subsec')*1000,0)
           FROM work_items i JOIN rooms r ON r.id=i.room LEFT JOIN item_state s ON i.id=s.item
           LEFT JOIN bot_chats c ON c.id=i.room
          WHERE r.bot=?1 AND i.id=?2 AND (c.id IS NULL OR (c.bot=?1 AND c.viewer='owner' AND NOT c.background))",
        [bot,item],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?)))
        .optional().map_err(db)?.ok_or_else(||fault("item_missing"))?;
    if !(0..4).contains(&status) {
        return Err(fault("item_closed"));
    }
    let guard = guard(t, item, &[])?;
    let matched = json!([
        bot,
        item,
        room,
        rev,
        title,
        body,
        status,
        question,
        snoozed,
        guard.checked,
        guard.blockers
    ]);
    let stamp = format!("{:x}", Sha256::digest(matched.to_string()));
    Ok(Snapshot {
        rev,
        title,
        body,
        status,
        question,
        guard,
        stamp,
        snoozed,
    })
}

pub(crate) fn show(host: &Host, bot: &str, item: &str) -> Result<Value> {
    host.lifecycle(|t| {
        let s = snapshot(t, bot, item)?;
        let blockers: Vec<_> = s.guard.blockers.iter().map(|b| visible_text(b)).collect();
        Ok(
            json!({"title":visible_text(&s.title),"body":visible_text(&s.body),"stamp":s.stamp,
            "asking":s.can_answer(),"commentable":s.question.is_none(),
            "snoozed":s.snoozed,"blockers":blockers}),
        )
    })
}

pub(crate) fn edit(
    host: &Host,
    bot: &str,
    item: &str,
    stamp: &str,
    change: &str,
    value: &str,
) -> Result<Value> {
    if secret_like(value) || value.chars().any(char::is_control) {
        return Err(fault("invalid_request"));
    }
    let owner = &Audience::Owner;
    host.lifecycle(|t|{
        let s=snapshot(t,bot,item)?;
        if stamp!=s.stamp {return Err(fault("item_changed"));}
        let now:i64=t.query_row("SELECT CAST(unixepoch('subsec')*1000 AS INTEGER)",[],|r|r.get(0)).map_err(db)?;
        match change {
            "mark" if value.is_empty()=>Host::mark_seen_in(t,item,owner,s.rev)?,
            "comment" | "answer"=>{
                if (change=="answer" && !s.can_answer()) || (change=="comment" && s.question.is_some()){return Err(fault("item_changed"));}
                Host::comment_in(t,item,owner,value,Some(stamp),s.question)?;
            }
            "done"|"cancel" if !value.trim().is_empty()=>{
                let done=change=="done";
                let close=Close{
                    to:if done{Status::Done}else{Status::Canceled},
                    note:done.then_some(value),reason:(!done).then_some(value),force:false
                };
                close_in(t,item,Writer::Owner,&close,&[],Some(&s.guard.checked),None)?;
            }
            "snooze"=>{
                let until=match value {
                    "hour"=>Some(now+3_600_000),
                    "day"=>Some(now+86_400_000),
                    "clear" if s.snoozed=>None,
                    _=>return Err(fault("invalid_request")),
                };
                Host::snooze_in(t,item,owner,s.rev,now,until)?;
            }
            "assign"=>{
                let target=if value=="owner" {Assignee::Owner} else {
                    let valid:bool=t.query_row(
                        "SELECT EXISTS(SELECT 1 FROM bot_chats WHERE bot=?1 AND id=?2 AND viewer='owner'
                         AND visible AND NOT retired AND NOT background)
                         AND NOT EXISTS(SELECT 1 FROM rooms WHERE id=?2 AND bot IS NOT ?1)",
                        [bot,value],|r|r.get(0)).map_err(db)?;
                    if !valid {return Err(fault("chat_replaced"));}
                    t.execute("INSERT INTO rooms(id,bot) VALUES(?,?) ON CONFLICT(id) DO NOTHING",[value,bot]).map_err(db)?;
                    Assignee::Chat(value)
                };
                if Host::reassign_in(t,item,owner,target)?.is_none() {
                    return Ok(json!({"unchanged":true}));
                }
            }
            _=>return Err(fault("invalid_request")),
        }
        Ok(json!({"saved":true}))
    })
}
