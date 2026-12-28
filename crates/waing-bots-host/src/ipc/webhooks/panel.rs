use super::*;

fn card(t:&Transaction<'_>,id:&str,h:&Hook) -> Result<Value> {
    let state = match owner::webhook_rule(t,&h.bot,&h.rule) {
        Ok(true) if !h.paused => "live",
        Ok(_) => "paused",
        Err(e) if e.code=="not_found" => "orphaned",
        Err(e) => return Err(e),
    };
    let pending:i64 = t.query_row("SELECT count(*) FROM bot_webhook_calls WHERE hook=? AND state='queued'",
        [id],|r| r.get(0)).map_err(db)?;
    Ok(json!({"hookId":id,"botId":h.bot,"automationId":h.rule,"state":state,
        "adapter":h.signer.is_some().then_some("standard"),"pendingCalls":pending,
        "keyGeneration":h.generation,"previousKeyExpiresAt":h.expires.filter(|v| *v>now_ms())}))
}

fn calls(t:&Transaction<'_>,hook:&str) -> Result<Value> {
    let mut q = t.prepare("SELECT id,received,state,sample,run FROM bot_webhook_calls
        WHERE hook=? ORDER BY received DESC,rowid DESC LIMIT 100").map_err(db)?;
    let rows = q.query_map([hook],|r| Ok(json!({"callId":r.get::<_,String>(0)?,
        "receivedAt":r.get::<_,i64>(1)?,"state":r.get::<_,String>(2)?,
        "sample":r.get::<_,bool>(3)?,"runId":r.get::<_,Option<i64>>(4)?})))
        .map_err(db)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
    Ok(json!({"calls":rows}))
}

fn inspect(t:&Transaction<'_>, hook:&str, id:&str, h:&Hook) -> Result<Value> {
    let raw:Option<String> = t.query_row("SELECT view FROM bot_webhook_calls WHERE hook=? AND id=?",
        [hook,id],|r| r.get(0)).optional().map_err(db)?.ok_or_else(missing)?;
    let text = match raw {
        Some(raw) if safe(&raw) => {
            let view:Value = serde_json::from_str(&raw).map_err(|_| denied())?;
            let picked = filters::picked(&h.filters,&view)?;
            format!("Untrusted webhook data\n{}",waing_bots_wire::canonical(&picked))
        }
        _ => "Webhook body not retained".to_owned(),
    };
    Ok(json!({"callId":id,"text":text}))
}

fn check(t:&Transaction<'_>, hook:&str, h:&Hook, filters:Option<&Value>) -> Result<Value> {
    let f = filters.unwrap_or(&h.filters);
    filters::validate(f)?;
    if !safe(&f.to_string()) { return Err(invalid()); }
    let mut stmt = t.prepare("SELECT view,matched FROM bot_webhook_calls WHERE hook=? AND NOT sample
        ORDER BY received DESC,rowid DESC LIMIT 100").map_err(db)?;
    let mut rows = stmt.query([hook]).map_err(db)?;
    let (mut matched,mut unmatched,mut unknown,mut ignored) = (0,0,0,0);
    while let Some(r) = rows.next().map_err(db)? {
        let Some(raw) = r.get::<_,Option<String>>(0).map_err(db)? else {
            unknown+=1;
            if !r.get::<_,bool>(1).map_err(db)? { ignored+=1; }
            continue;
        };
        let view:Value = serde_json::from_str(&raw).map_err(|_| denied())?;
        if filters::matches(f,&view) { matched+=1; } else { unmatched+=1; }
    }
    Ok(json!({"matched":matched,"unmatched":unmatched,"unknown":unknown,"ignored":ignored}))
}

pub(crate) fn handle(host:&Host,q:&Value) -> Result<Value> {
    let bot = q["bot"].as_str().ok_or_else(invalid)?;
    let r = &q["request"];
    let fields = r.as_object().ok_or_else(invalid)?.len();
    let action = r["action"].as_str().ok_or_else(invalid)?;
    let data = host.lifecycle(|t| {
        require_enabled(t,bot)?;
        schema(t)?;
        if action=="list" && fields==1 {
            let mut query = t.prepare("SELECT hook FROM bot_webhooks WHERE bot=? AND deleted=0 ORDER BY hook")
                .map_err(db)?;
            let ids = query.query_map([bot],|r| r.get::<_,String>(0)).map_err(db)?
                .collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
            let mut hooks = Vec::new();
            for id in ids { hooks.push(card(t,&id,&load(t,Some(bot),&id)?)?); }
            return Ok(json!({"hooks":hooks}));
        }
        let hook = r["hookId"].as_str().ok_or_else(invalid)?;
        let h = load(t,Some(bot),hook)?;
        match action {
            "card" if fields==2 => card(t,hook,&h),
            "calls" if fields==2 => calls(t,hook),
            "call" if fields==3 => inspect(t,hook,r["callId"].as_str().ok_or_else(invalid)?,&h),
            "check" if fields==2+usize::from(r.get("filters").is_some()) => check(t,hook,&h,r.get("filters")),
            "sample" if fields==3 => calls::sample(t,&h,hook,r["operationId"].as_str().ok_or_else(invalid)?),
            "pause" if fields==3 => {
                let paused = r["paused"].as_bool().ok_or_else(invalid)?;
                t.execute("UPDATE bot_webhooks SET paused=? WHERE hook=?",params![paused,hook]).map_err(db)?;
                Ok(json!({"paused":paused,"pending":false}))
            }
            "delete" if fields==2 => {
                t.execute("UPDATE bot_webhooks SET deleted=1,paused=1,access='',previous=NULL,
                    signer=NULL,expires=NULL WHERE hook=?",[hook]).map_err(db)?;
                t.execute("UPDATE bot_webhook_calls SET view=NULL,
                    state=CASE WHEN state='queued' THEN 'cancelled' ELSE state END WHERE hook=?",[hook])
                    .map_err(db)?;
                Ok(json!({"removed":true,"pending":false}))
            }
            _ => Err(invalid()),
        }
    })?;
    Ok(json!({"panel":"webhooks","data":data}))
}
