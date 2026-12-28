//! Workspace account controls and scoped service responses. The personal
//! launcher does not handle OAuth files, grants or browser callbacks.
use super::owner;
use serde_json::{Value,json};

#[cfg(feature="google-bots")]
#[path = "google/download.rs"]
mod download;

#[cfg(test)]
#[path = "google/tests.rs"]
mod tests;

fn safe(v: &Value) -> bool {
    match v {
        Value::Array(a) => a.iter().all(safe),
        Value::Object(m) => m.iter().all(|(k,v)| {
            let name = k.replace(['-','_'],"").to_lowercase();
            !matches!(name.as_str(),"file"|"token"|"accesstoken"|"refreshtoken"|"bottoken"
                |"secret"|"clientsecret"|"credentials"|"authorization"|"address"|"callersessionid"
                |"accesskey"|"password"|"apikey"|"privatekey"|"roleoverride"|"grant") && safe(v)
        }),
        _ => true,
    }
}

fn fields(v: &Value, n: usize) -> bool {
    v.as_object().is_some_and(|m| m.len()==n)
}

fn address(v: &Value) -> bool {
    v.as_str().is_some_and(|s| s.len()<=320 && s.contains('@') && !s.contains(':')
        && !s.chars().any(|c| c.is_control() || c.is_whitespace()))
}

fn status_fields(r:&Value,data:&Value)->bool {
    if r["action"] != "google.status" || r["check"] != true {
        return fields(data,7) && data.get("readiness").is_none();
    }
    let report = &data["readiness"];
    let expected = ["gmail","calendar","drive","docs","sheets","contacts"];
    cfg!(feature="google-bots") && fields(data,8) && fields(report,3) &&
        report["revision"] == data["revision"] && address(&report["account"]) &&
        report["account"] == data["defaultAccount"] &&
        data["visible"].as_array().is_some_and(|rows|
            rows.iter().any(|v| v["email"] == report["account"])) &&
        report["services"].as_array().is_some_and(|rows| rows.len()==expected.len() &&
            rows.iter().zip(expected).all(|(row,service)| fields(row,2) &&
                row["service"] == service && matches!(row["state"].as_str(),
                    Some("ready"|"api-disabled"|"needs-permission"|"blocked-by-admin"|"error"))))
}

#[cfg(feature="google-bots")]
fn drive_file(file: &Value) -> bool {
    file["id"].is_string() && file["name"].is_string() && file["mimeType"].is_string()
        && file.as_object().is_some_and(|m| m.keys().all(|k| matches!(k.as_str(),
            "id"|"name"|"mimeType"|"size"|"modifiedAt"|"owner"|"link"|"version")))
        // Drive uses a decimal string. Do not round versions through a JSON number.
        && file.get("version").is_none_or(|v| v.as_str().is_some_and(|s|
            s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u64>().is_ok()))
}

fn valid(r: &Value, data: &Value) -> bool {
    if !safe(data) {
        #[cfg(not(feature="google-bots"))]
        return false;
        #[cfg(feature="google-bots")]
        {
            if data["state"]!="ready" || !r["action"].as_str().is_some_and(|s|s.starts_with("google.drive.")) {
                return false;
            }
            let mut rest=data.clone();
            let Some(file)=rest["result"].as_object_mut().and_then(|m|m.remove("file")) else { return false; };
            if !safe(&rest) || !safe(&file) || !drive_file(&file) {
                return false;
            }
        }
    }
    match r["action"].as_str() {
        #[cfg(feature="google-bots")]
        Some("google.bot.connected") => fields(data,2) &&
            matches!((data["queued"].as_bool(),data["sent"].as_bool()),(Some(true),Some(false))|(Some(false),Some(true))),
        #[cfg(feature="google-bots")]
        Some("google.download.chunk") => download::frame(data),
        Some("google.status"|"google.bot.set") =>
            status_fields(r,data) && owner::id(&data["botId"]) && data["on"].is_boolean()
            && data["revision"].is_u64() && data["askers"].as_array().is_some_and(|rows|
                rows.iter().all(|v| v.as_str().is_some_and(|s| s.len()==64 && s.bytes().all(|b| b.is_ascii_hexdigit()))))
            && data.get("accounts").is_some_and(|v| v.is_null() || v.as_array().is_some_and(|a| a.iter().all(address)))
            && data.get("defaultAccount").is_some_and(|v| v.is_null() || address(v))
            && data["visible"].as_array().is_some_and(|rows| {
                (data["on"]==true || rows.is_empty()) && rows.iter().all(|row| {
                    fields(row,2) && address(&row["email"]) && row["services"].as_array().is_some_and(|services|
                        services.iter().all(|v| matches!(v.as_str(),Some("gmail"|"calendar"|"drive"|"docs"|"sheets"|"contacts"))))
                })
            }),
        Some("google.default.set"|"google.disconnect") => {
            let key = if r["action"]=="google.default.set" { "defaultAccount" } else { "disconnected" };
            fields(data,1) && address(&data[key]) && r["account"].as_str().is_some_and(|s| data[key]==s.trim().to_lowercase())
        }
        #[cfg(feature="google-bots")]
        Some("google.signIn.wait"|"google.signIn.cancel") =>
            fields(data,2) && data["revision"].as_u64().is_some_and(|n| n>0)
            && matches!(data["state"].as_str(),Some("waiting"|"exchanging"|"connected"|"cancelled"|"expired"|"failed")),
        Some("google.signIn.start") => fields(data,2) && data["state"]=="transport_held"
            && data["scopes"].as_array().is_some_and(|a| !a.is_empty() && a.iter().all(|v|
                v.as_str().is_some_and(|s| matches!(s,"openid"|"email") ||
                    s.strip_prefix("https://www.googleapis.com/auth/").is_some_and(|scope|
                        !scope.is_empty() && scope.bytes().all(|b| b.is_ascii_lowercase() || b==b'.'))))),
        Some("bots.googleSetup.read"|"bots.googleSetup.write"|"bots.googleSetup.start"|"bots.googleSetup.answer") =>
            fields(data,1) && data.get("run").is_some_and(|run|
                (run.is_null() && r["action"]=="bots.googleSetup.read") ||
                owner::id(&run["id"]) && owner::id(&run["botId"])
                && matches!(run["state"].as_str(),Some("running"|"done"|"failed"|"cancelled"))
                && run["steps"].is_object() && run["answers"].is_object()),
        _ => ((fields(data,5) && data["state"]=="transport_held") ||
                (fields(data,6) && data["state"]=="ready" && workspace_result(r,data)))
            && data["action"]==r["action"]
            && owner::id(&data["operationId"]) && data["operationId"]==r["operationId"]
            && data["write"].is_boolean() && address(&data["account"])
            && r.get("account").is_none_or(|a| a.as_str().is_some_and(|s| data["account"]==s.trim().to_lowercase())),
    }
}

pub(super) fn run() -> Result<Value,&'static str> {
    let limit=if cfg!(feature="google-bots") { 5<<20 } else { waing_bots_wire::MAX_BODY };
    let mut r = owner::bounded_input(limit).ok_or("invalid_request")?;
    let bot = r.as_object_mut().and_then(|m| m.remove("botId")).filter(owner::id).ok_or("invalid_request")?;
    if matches!(r["action"].as_str(),Some("google.client.import"|"google.client.export"|
        "google.finishSignIn"|"bots.googleSetup.importHostKey")) {
        return Err("google_transport_held");
    }
    if !safe(&r) { return Err("invalid_request"); }
    let mut client = owner::Client::default();
    let (_,view) = owner::first_page(&mut client)?;
    client.instance = view["host"]["instance"].as_str().map(str::to_owned);
    let mut send=|request:&Value| {
        let mut panel=json!({"panel":"google","bot":bot,"roster":view["roster_id"],"request":request});
        // Only the dedicated client opts into dispatch. User input is nested under request.
        if cfg!(feature="google-bots") { panel["workspace"]=json!(true); }
        client.panel(&panel)
    };
    #[cfg(feature="google-bots")]
    let data=if matches!(r["action"].as_str(),Some("google.gmail.draft"|"google.drive.upload")) &&
        waing_bots_wire::canonical(&r).len()>waing_bots_wire::PANEL_CHUNK {
        upload(&r,&mut send)?
    } else { send(&r)? };
    #[cfg(not(feature="google-bots"))]
    let data=send(&r)?;
    if data.get("botId").or_else(|| data["run"].get("botId")).is_some_and(|id| id!=&bot) {
        return Err(owner::BAD);
    }
    if !valid(&r,&data) { return Err(owner::BAD); }
    #[cfg(feature="google-bots")]
    if matches!(r["action"].as_str(),Some("google.gmail.attachment"|"google.drive.download")) &&
        data["result"].get("transfer").is_some() {
        return download::assemble(data,|transfer,offset| {
            send(&json!({"action":"google.download.chunk","transfer":transfer,
                    "operationId":r["operationId"],"offset":offset}))
        });
    }
    Ok(data)
}

#[cfg(feature="google-bots")]
fn gmail_result(r: &Value, account: &Value, result: &Value) -> bool {
    let only = |v: &Value, names: &str| v.as_object().is_some_and(|m|
        m.keys().all(|k| names.split_whitespace().any(|s| s==k.as_str())));
    let reference = |v: &Value, prefix: &str| v["ref"].as_str()
        .and_then(|s| s.strip_prefix(prefix)).is_some_and(|s| !s.is_empty() &&
            s.bytes().all(|b| b.is_ascii_alphanumeric()));
    let file = |v: &Value| v["name"].is_string() &&
        v["ref"].as_str().is_some_and(|s| s.starts_with("gmail:att:")) &&
        v.get("size").is_none_or(Value::is_u64) && v.get("type").is_none_or(Value::is_string);
    match r["action"].as_str() {
        Some("google.gmail.search") =>
            only(result,"account threads estimate nextPageToken") && &result["account"]==account &&
            result.get("estimate").is_none_or(Value::is_u64) &&
            result.get("nextPageToken").is_none_or(Value::is_string) &&
            result["threads"].as_array().is_some_and(|a| a.len()<=50 && a.iter().all(|v|
                fields(v,7) && reference(v,"gmail:thread:") && v["subject"].is_string() &&
                v["from"].is_string() && v["at"].is_u64() && v["snippet"].is_string() &&
                v["messages"].is_u64() && v["unread"].is_boolean())),
        Some("google.gmail.read") =>
            only(result,"account ref subject messages nextOffset") && &result["account"]==account &&
            reference(result,"gmail:thread:") && result["subject"].is_string() &&
            result.get("nextOffset").is_none_or(Value::is_u64) &&
            result["messages"].as_array().is_some_and(|a| a.iter().all(|v|
                only(v,"ref from to cc at body part attachments") && reference(v,"gmail:msg:") &&
                v["from"].is_string() && v["to"].is_string() && v["at"].is_u64() &&
                v["body"].is_string() && v.get("cc").is_none_or(Value::is_string) &&
                v.get("part").is_none_or(|p| fields(p,3) && p["from"].is_u64() &&
                    p["to"].is_u64() && p["of"].is_u64()) &&
                v["attachments"].as_array().is_some_and(|files| files.iter().all(|f|
                    only(f,"ref name type size") && file(f))))),
        Some("google.gmail.attachment") =>
            only(result,"ref name type size data transfer total") && file(result) && download::initial(result) &&
            result["ref"].as_str()==r["params"]["ref"].as_str().map(str::trim),
        _ => false,
    }
}

#[cfg(not(feature="google-bots"))]
fn workspace_result(_: &Value, _: &Value) -> bool { false }

#[cfg(feature="google-bots")]
fn workspace_result(r: &Value, data: &Value) -> bool {
    let Some(action) = r["action"].as_str() else { return false; };
    let result = &data["result"];
    let account = &data["account"];
    let write = matches!(action,
        "google.gmail.send"|"google.gmail.modify"|"google.gmail.draft"|
        "google.calendar.create"|"google.calendar.update"|"google.calendar.delete"|"google.calendar.respond"|
        "google.drive.mkdir"|"google.drive.move"|"google.drive.upload"|"google.drive.share"|
        "google.docs.create"|"google.docs.append"|"google.docs.comment"|"google.docs.replace"|
        "google.sheets.create"|"google.sheets.write"|"google.sheets.append"|"google.sheets.upsert");
    if data["write"]!=write || (write && action!="google.gmail.draft" && r["approve"]!=true) ||
        !result.is_object() { return false; }
    if !matches!(action,"google.gmail.attachment"|"google.drive.download") && &result["account"]!=account {
        return false;
    }
    let strings = |key: &str| result[key].as_array().is_some_and(|a| a.iter().all(Value::is_string));
    let document = || result["id"].is_string() && result["title"].is_string() && result["link"].is_string();
    match action {
        "google.gmail.search"|"google.gmail.read"|"google.gmail.attachment" => gmail_result(r,account,result),
        "google.gmail.send"|"google.gmail.draft" => result["messageRef"].is_string() &&
            result["threadRef"].is_string() && strings("to") && strings("cc") && strings("bcc") &&
            result["subject"].is_string() && (if action=="google.gmail.send" { fields(result,7) }
                else { fields(result,12) && strings("attachments") && result["ref"].is_string() &&
                    result["link"].is_string() && result["updated"].is_boolean() &&
                    matches!(result["kind"].as_str(),Some("reply"|"new"|"forward")) }),
        "google.gmail.modify" => fields(result,5) && strings("refs") && strings("added") &&
            strings("removed") && strings("created"),
        "google.contacts.find" => fields(result,4) && result["query"].is_string() &&
            result["people"].is_array() && result["skipped"].is_array(),
        "google.calendar.calendars" => result["calendars"].is_array() && result["timeZone"].is_string(),
        "google.calendar.list" => result["events"].is_array() && result["calendar"].is_object(),
        "google.calendar.suggestTime" => result["slots"].is_array() && result["durationMinutes"].is_u64(),
        "google.calendar.get"|"google.calendar.create"|"google.calendar.update"|"google.calendar.delete"|
        "google.calendar.respond" => result["event"].is_object() && result["calendar"].is_object(),
        "google.drive.search"|"google.drive.list" =>
            result["files"].as_array().is_some_and(|files| files.iter().all(drive_file)),
        "google.drive.download" => result.as_object().is_some_and(|fields|fields.keys().all(|key|
            matches!(key.as_str(),"file"|"name"|"data"|"transfer"|"total"))) && result["file"].is_object()
            && result["name"].is_string() && download::initial(result),
        "google.drive.read" => result["file"].is_object() && result["text"].is_string(),
        "google.drive.upload"|"google.drive.mkdir"|"google.drive.move"|"google.drive.share" =>
            result["file"].is_object() && result["done"].is_string(),
        "google.docs.read" => document() && result["text"].is_string(),
        "google.docs.create"|"google.docs.append"|"google.docs.replace"|"google.docs.comment" =>
            document() && result["done"].is_string(),
        "google.sheets.read" => document() && result["range"].is_string() &&
            result["tabs"].is_array() && result["values"].is_array(),
        "google.sheets.create"|"google.sheets.write"|"google.sheets.append"|"google.sheets.upsert" =>
            document() && result["done"].is_string() && strings("ranges"),
        _ => false,
    }
}

#[cfg(feature="google-bots")]
fn upload(request:&Value,send:&mut impl FnMut(&Value)->Result<Value,&'static str>) -> Result<Value,&'static str> {
    use sha2::{Digest,Sha256};
    let body=waing_bots_wire::canonical(request);
    let mut start=json!({"action":"google.upload.begin","target":request["action"],
        "operationId":request["operationId"],"total":body.len(),
        "digest":format!("{:x}",Sha256::digest(body.as_bytes()))});
    if let Some(account)=request.get("account") { start["account"]=account.clone(); }
    let ready=send(&start)?;
    if !fields(&ready,2) || !owner::id(&ready["transfer"]) || ready["next"]!=0 { return Err(owner::BAD); }
    let mut offset=0;
    while offset<body.len() {
        let mut end=body.len().min(offset+waing_bots_wire::MAX_BODY/8);
        while !body.is_char_boundary(end) { end-=1; }
        let reply=send(&json!({"action":"google.upload.part","transfer":ready["transfer"],
            "operationId":request["operationId"],"offset":offset,"part":&body[offset..end]}))?;
        if end==body.len() { return Ok(reply); }
        if !fields(&reply,2) || reply["transfer"]!=ready["transfer"] || reply["next"]!=end {
            return Err(owner::BAD);
        }
        offset=end;
    }
    Err(owner::BAD)
}
