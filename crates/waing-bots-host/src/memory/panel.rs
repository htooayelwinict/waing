//! Local owner actions. All authority, time and session state come from the host.
use super::*;
use serde_json::{Value, json};
use crate::store::require_enabled;

fn invalid() -> waing_bots_wire::Fault { fault("invalid_request") }

fn edit(t: &Connection, bot: &str, q: &Value, now: i64) -> Result<Value> {
    let (rev, body) = current(t,bot)?;
    if let Some(expected) = q.get("revision") {
        if expected.as_i64().ok_or_else(invalid)? != rev { return Err(fault("memory_changed")); }
    }
    let raw = q["text"].as_str().ok_or_else(invalid)?;
    let mut text = String::new();
    for (i, fragment) in raw.split('·').enumerate() {
        if i > 0 && fragment.trim_start().get(..5).is_some_and(|s| s.eq_ignore_ascii_case("from:")) {
            text.truncate(text.trim_end().len());
            text.push_str(" - ");
            text.push_str(fragment.trim_start());
        } else {
            if i > 0 { text.push('·'); }
            text.push_str(fragment);
        }
    }
    let text = collapse(&text);
    let (mut lines, eol) = split(&body);
    let keys = line_keys(&lines);
    if let Some(original) = q.get("fact") {
        let key = collapse(original.as_str().ok_or_else(invalid)?);
        let pos = keys.iter().position(|k| k.as_ref() == Some(&key))
            .ok_or_else(||fault("memory_changed"))?;
        if text.is_empty() {
            lines.remove(pos);
        } else {
            let old = lines[pos].trim_start();
            let words = old.strip_prefix("- ").or_else(||old.strip_prefix("* ")).unwrap_or(old).trim();
            let date = if undated(words) != words { &words[..10] } else { "" };
            let source = words.rfind(SOURCE_SEPARATOR).map_or("",|at| &words[at..]);
            let bullet = if old.starts_with("* ") { "* " } else { "- " };
            let line = format!("{bullet}{date}{}{text}{source}",if date.is_empty() {""} else {" "});
            if fact_key(&line).is_none_or(|s| s.is_empty()) { return Err(fault("bot_memory_no_fact")); }
            lines[pos] = line;
        }
    } else {
        let date: String = t.query_row("SELECT date(?/1000,'unixepoch','localtime')",[now],|r|r.get(0)).map_err(db)?;
        let line = format!("- {date} {text}");
        let key = fact_key(&line).filter(|s| !s.is_empty() && !text.is_empty())
            .ok_or_else(||fault("bot_memory_no_fact"))?;
        if keys.iter().any(|k| k.as_ref() == Some(&key)) {
            return Ok(json!({"revision":rev,"alreadyInMemory":true}));
        }
        let first = lines.iter().zip(&keys).position(|(l,k)| k.is_some()
            && (l.trim_start().starts_with("- ") || l.trim_start().starts_with("* ")));
        let open = fence_openers(&lines)[lines.len()];
        if let Some(at) = first.or_else(|| usize::try_from(open).ok()) {
            lines.insert(at,line);
        } else {
            lines = vec![body.trim_end().to_owned()];
            if !lines[0].is_empty() { lines.push(String::new()); } else { lines.clear(); }
            lines.extend([line,String::new()]);
        }
    }
    let next = lines.join(eol);
    if next != body {
        record(t,bot,rev,"owner",&next,now)?;
    }
    Ok(json!({"revision":current(t,bot)?.0,"alreadyInMemory":false}))
}

fn latest_tidy(t: &Connection, bot: &str) -> Result<Option<i64>> {
    t.query_row("SELECT h.id FROM memory_history h JOIN tidy_runs r ON h.bot=r.bot AND h.at=r.ended
        WHERE h.bot=? AND h.by='tidy' AND r.error IS NULL
        AND r.rowid=(SELECT max(rowid) FROM tidy_runs WHERE bot=h.bot)
        ORDER BY h.id DESC LIMIT 1",[bot],|r|r.get(0)).optional().map_err(db)
}

pub(crate) fn handle(h: &Host, panel: &Value) -> Result<Value> {
    let bot = panel["bot"].as_str().filter(|s| s.len()==32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(invalid)?;
    let q = &panel["request"];
    let action = q["action"].as_str().ok_or_else(invalid)?;
    let fields: &[&str] = match action {
        "read" | "tidyUp.get" | "tidyUp.now" | "lookAround.lookNow" | "upNext.unseen" => &[],
        "edit" => &["text","fact","revision"],
        "forget" => &["fact"],
        "history" => &["before"],
        "undo" => &["id"],
        "tidyUp.undo" => &["rowId"],
        "tidyUp.set" => &["enabled"],
        "lookAround.set" => &["enabled","schedule","weekdaysOnly","focus"],
        "suggestions.start" | "suggestions.dismiss" => &["suggestionId"],
        "upNext.seen" => &["through"],
        _ => return Err(invalid()),
    };
    if q.as_object().ok_or_else(invalid)?.keys().any(|k| k!="action" && !fields.contains(&k.as_str())) {
        return Err(invalid());
    }
    let id = |key:&str| q[key].as_i64().filter(|n| *n>0).ok_or_else(invalid);
    let now = crate::imports::now_ms();
    let data = h.lifecycle(|t| {
        require_enabled(t,bot)?;
        memory_schema(t)?;
        look_schema(t)?;
        tidy_schema(t)?;
        match action {
            "edit" => edit(t,bot,q,now),
            "forget" => {
                let fact = q["fact"].as_str().ok_or_else(invalid)?;
                let key = fact_key(&format!("- {fact}")).filter(|k| !k.is_empty()).ok_or_else(invalid)?;
                Ok(json!({"forgot":forget_memory_in(t,bot,key,now)?}))
            }
            "undo" | "tidyUp.undo" => {
                let row = if action=="undo" { id("id")? } else {
                    let row = id("rowId")?;
                    if latest_tidy(t,bot)? != Some(row) { return Err(fault("memory_changed")); }
                    row
                };
                Ok(json!({"undone":undo_memory_in(t,bot,row,now)?}))
            }
            "history" => {
                let before = if q.get("before").is_some() { id("before")? } else {i64::MAX};
                let mut rows = Vec::new();
                let mut more = false;
                for r in history(t,bot,now)?.into_iter().filter(|r| r.id<before) {
                    if rows.len()==8 { more=true; break; }
                    let words = |lines:Vec<Line>| lines.into_iter().map(|l|l.line).collect::<Vec<_>>();
                    rows.push(json!({"id":r.id,"at":r.at,"by":r.by,
                        "added":words(r.added),"removed":words(r.removed)}));
                }
                Ok(json!({"rows":rows,"more":more}))
            }
            "tidyUp.set" => {
                set_tidy_in(t,bot,q["enabled"].as_bool().ok_or_else(invalid)?,now)?;
                Ok(json!({"ok":true}))
            }
            "tidyUp.get" => Ok(json!({"tidyUp":{"enabled":tidy_setting(t,bot)?.0,
                "running":tidy_held(t,bot)?,"rowId":latest_tidy(t,bot)?}})),
            "lookAround.set" | "read" => {
                let (prior,_) = look_setting(t,bot)?;
                let focus:String = t.query_row("SELECT focus FROM look_settings WHERE bot=?",[bot],
                    |r|r.get(0)).optional().map_err(db)?.unwrap_or_default();
                if action=="read" {
                    let (revision,text) = current(t,bot)?;
                    return Ok(json!({"revision":revision,"text":text,"lookAround":{"focus":focus,
                        "enabled":prior.on,"schedule":prior.every.word(),"weekdaysOnly":prior.weekdays_only}}));
                }
                let bool_or = |key:&str,default| q.get(key).map_or(Ok(default),|v|v.as_bool().ok_or_else(invalid));
                let focus = q.get("focus").map_or(Ok(focus.as_str()),|v|v.as_str().ok_or_else(invalid))?;
                if focus.chars().count()>FOCUS_MAX || secret_like(focus) { return Err(invalid()); }
                let every = if let Some(v)=q.get("schedule") {
                    let word=v.as_str().ok_or_else(invalid)?;
                    let p=Preset::read(word);
                    if p.word()!=word {return Err(invalid());}
                    p
                } else {prior.every};
                set_look_around_in(t,bot,&LookSetting{on:bool_or("enabled",prior.on)?,every,
                    weekdays_only:bool_or("weekdaysOnly",prior.weekdays_only)?,focus},now)?;
                Ok(json!({"ok":true}))
            }
            "suggestions.start" | "suggestions.dismiss" => {
                let key = id("suggestionId")?;
                let start = action=="suggestions.start";
                resolve_suggestion_in(t,bot,key,start,now)?;
                let ask:Option<String> = if start {
                    Some(t.query_row("SELECT ask FROM look_suggestions WHERE id=? AND bot=?",
                        params![key,bot],|r|r.get(0)).map_err(db)?)
                } else { None };
                Ok(json!({"ok":true,"ask":ask}))
            }
            "upNext.unseen" | "upNext.seen" => {
                t.execute_batch("CREATE TABLE IF NOT EXISTS seen_suggestions(
                    bot TEXT,id INTEGER,created INTEGER,PRIMARY KEY(bot,id))").map_err(db)?;
                let mut stmt=t.prepare("SELECT s.id,s.title,s.why,s.link,v.id IS NULL FROM look_suggestions s
                    LEFT JOIN seen_suggestions v ON v.bot=s.bot AND v.id=s.id AND v.created=s.created
                    WHERE s.bot=? AND s.status='open' AND s.created>=? ORDER BY s.created,s.id LIMIT 50").map_err(db)?;
                let rows = stmt.query_map(params![bot,now-OPEN_FOR_MS],|r|Ok(json!({"id":r.get::<_,i64>(0)?,
                    "title":r.get::<_,String>(1)?,"why":r.get::<_,String>(2)?,"link":r.get::<_,Option<String>>(3)?,
                    "unseen":r.get::<_,bool>(4)?}))).map_err(db)?
                    .collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
                if action=="upNext.unseen" {
                    return Ok(json!({"unseen":rows.iter().any(|r|r["unseen"]==true),"suggestions":rows}));
                }
                let through=id("through")?;
                let last=rows.iter().position(|r|r["id"]==through).ok_or_else(invalid)?;
                for row in &rows[..=last] {
                    t.execute("INSERT OR REPLACE INTO seen_suggestions SELECT bot,id,created
                        FROM look_suggestions WHERE bot=? AND id=?",params![bot,row["id"].as_i64()]).map_err(db)?;
                }
                Ok(json!({"ok":true}))
            }
            "lookAround.lookNow" | "tidyUp.now" => Err(fault("runner_required")),
            _ => Err(invalid()),
        }
    })?;
    Ok(json!({"panel":"memory","data":data}))
}
