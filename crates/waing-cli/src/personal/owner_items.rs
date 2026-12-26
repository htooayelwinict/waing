//! Local owner board and inbox through the profile-bound helper.
use super::owner;
use serde_json::{Value, json};

pub(super) fn run() -> Result<Value, &'static str> {
    let mut request = owner::input().ok_or("invalid_request")?;
    let bot = request.as_object_mut().and_then(|m| m.remove("botId"))
        .filter(owner::id).ok_or("invalid_request")?;
    if !allowed(&request) {
        return Err("invalid_request");
    }
    let mut client = owner::Client::default();
    let (_, view) = owner::first_page(&mut client)?;
    client.instance = Some(view["host"]["instance"].as_str().ok_or(owner::BAD)?.to_owned());
    let data = client.panel(&json!({"panel":"items","bot":bot,"roster":view["roster_id"],"request":request}))?;
    valid(&request, &data).then_some(data).ok_or(owner::BAD)
}

const STATES: [&str; 6] = ["planned", "working", "waiting", "needs_you", "done", "canceled"];
const FILE_BYTES: usize = 262_144;

// Names are display labels. File contents cross the panel only as inline hex.
fn file_name(value: &Value) -> bool {
    let Some(name) = value.as_str() else { return false };
    if !(1..=128).contains(&name.len()) || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._- ".contains(&b))
        || name.ends_with([' ', '.']) || name.contains("..")
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !matches!(stem.as_bytes(), [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9'])
}

fn byte_count(hex: &Value) -> Option<usize> {
    let s = hex.as_str()?;
    (!s.is_empty() && s.len() <= FILE_BYTES * 2 && s.len() % 2 == 0
        && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())).then_some(s.len()/2)
}

fn files(value: &Value) -> bool {
    let Some(rows) = value.as_array().filter(|a| (1..=10).contains(&a.len())) else { return false };
    let mut total = 0;
    rows.iter().all(|file| {
        let Some(size) = byte_count(&file["bytesHex"]) else { return false };
        total += size;
        total <= FILE_BYTES && fields(file, 2) && file_name(&file["name"])
    })
}

fn attachment(file: &Value, revision: &Value, content: bool) -> bool {
    let Some(size) = file["size"].as_u64().filter(|n| (1..=FILE_BYTES as u64).contains(n)) else {
        return false;
    };
    fields(file, 4 + usize::from(content)) && owner::id(&file["id"]) && file_name(&file["name"])
        && file["commentRevision"].as_u64().is_some_and(|n| n > 0 && n <= revision.as_u64().unwrap_or(0))
        && (!content || byte_count(&file["bytesHex"]) == Some(size as usize))
}

fn pull_request(reference: &str) -> bool {
    if reference.len() > 2048 { return false; }
    let Some((project, number)) = reference.split_once('#') else { return false };
    let Some((owner, repo)) = project.split_once('/') else { return false };
    [owner, repo].iter().all(|s| !s.trim_matches('.').is_empty()
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)))
        && number.bytes().all(|b| b.is_ascii_digit()) && number.parse::<u64>().is_ok_and(|n| n > 0)
}

fn https(reference: &str) -> bool {
    let Some(rest) = reference.strip_prefix("https://") else { return false };
    let mut parts = rest.split('/');
    let host = parts.next().unwrap_or_default();
    reference.len() <= 2048 && host.len() <= 253
        && host.rsplit_once('.').is_some_and(|(_,suffix)| suffix.bytes().any(|b| b.is_ascii_alphabetic()))
        && host.split('.').all(|s| (1..=63).contains(&s.len())
            && !s.starts_with('-') && !s.ends_with('-')
            && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
        && parts.all(|segment| !matches!(segment, "." | "..")
            && segment.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b)))
}

fn allowed(q: &Value) -> bool {
    let Some(action) = q["action"].as_str() else { return false };
    let keys: &[&str] = match action {
        "list" | "inbox" => &["chatId","offset","limit"],
        "show" => &["item","after","limit"],
        "targets" => &[],
        "add" => &["chatId","requestId","title"],
        "opened" => &["seenEventId"],
        "mark" => &["item","revision","unread"],
        "comment" => &["item","revision","text","requestId","questionId","files"],
        "link" => &["item","revision","refs","check","requestId"],
        "links" | "attachments" => &["item","offset","limit"],
        "attachment" => &["item","revision","attachmentId"],
        "snooze" => &["item","revision","until"],
        "reassign" => &["item","revision","assignee"],
        "status" => &["item","revision","status","note","reason"],
        _ => return false,
    };
    if q.as_object().is_none_or(|m| m.keys().any(|k| k != "action" && !keys.contains(&k.as_str()))) {
        return false;
    }
    let text = |key: &str| q[key].as_str().is_some_and(|s| !s.trim().is_empty());
    let item = || text("item");
    let page = |offset: &str, limit: &str| {
        q.get(offset).is_none_or(Value::is_u64)
            && q.get(limit).is_none_or(|v| v.as_u64().is_some_and(|n| (1..=20).contains(&n)))
    };
    match action {
        "list" | "inbox" => q.get("chatId").is_none_or(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
            && page("offset", "limit"),
        "show" => item() && page("after", "limit"),
        "targets" => true,
        "add" => text("chatId") && text("requestId") && text("title"),
        "opened" => event_id(&q["seenEventId"]),
        "mark" => item() && q["revision"].is_u64()
            && q.get("unread").is_none_or(Value::is_boolean),
        "link" => item() && q["revision"].is_u64()
            && q.get("check").is_none_or(Value::is_boolean)
            && q.get("requestId").is_none_or(|v| v.as_str().is_some_and(|s| !s.trim().is_empty() && s.len() <= 128))
            && q["refs"].as_array().is_some_and(|refs| (1..=20).contains(&refs.len())
                && refs.iter().all(|r| r.as_str().is_some_and(|s| {
                    let s = s.trim();
                    s.len() <= 2048 && (https(s) || pull_request(s.strip_prefix("pr:").unwrap_or(s)))
                }))),
        "links" | "attachments" => item() && page("offset", "limit"),
        "attachment" => item() && q["revision"].is_u64() && owner::id(&q["attachmentId"]),
        "comment" => item() && q["revision"].is_u64() && q.get("files").is_none_or(files)
            && q.get("requestId").is_none_or(|v| v.as_str().is_some_and(|s| !s.trim().is_empty() && s.len() <= 128))
            && q.get("questionId").is_none_or(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
            && (q.get("files").is_some() || q["text"].as_str().is_some_and(|s| !s.trim().is_empty())),
        "snooze" => item() && q["revision"].is_u64()
            && (q["until"] == "clear" || q["until"].as_i64().is_some()),
        "reassign" => item() && q["revision"].is_u64() && text("assignee"),
        "status" => {
            let status = q["status"].as_str();
            let note = q.get("note").is_some();
            let reason = q.get("reason").is_some();
            item() && q["revision"].is_u64() && status.is_some_and(|s| STATES.contains(&s))
                && q.get("note").is_none_or(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
                && q.get("reason").is_none_or(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
                && reason == (status == Some("canceled")) && !(reason && note)
                && (status != Some("waiting") || note)
        }
        _ => false,
    }
}

fn linked(q: &Value, data: &Value) -> bool {
    let Some(revision) = q["revision"].as_u64() else { return false };
    let Some(added) = data["added"].as_u64() else { return false };
    let checked = q["check"] == true;
    fields(data, 3) && data["checked"] == checked && (!checked || added == 0)
        && q["refs"].as_array().is_some_and(|refs| added <= refs.len() as u64)
        && revision.checked_add(u64::from(added > 0)).is_some_and(|rev| data["revision"] == rev)
}

fn fields(value: &Value, n: usize) -> bool {
    value.as_object().is_some_and(|m| m.len() == n)
}

fn event_id(value: &Value) -> bool {
    value.as_str().and_then(|s| s.strip_prefix('e')).is_some_and(|id| {
        id.parse::<u64>().is_ok_and(|n| n.to_string() == id)
    })
}

fn item(i: &Value, detail: bool) -> bool {
    let closed = matches!(i["status"].as_str(), Some("done" | "canceled"));
    let question = i.get("questionId");
    let extra = if detail { 1 + usize::from(!closed) + usize::from(question.is_some()) } else { 0 };
    fields(i, 8 + extra)
        && ["id", "chatId", "title"].iter().all(|k| i[*k].is_string())
        && i["revision"].is_u64() && i["unread"].is_boolean() && i["snoozed"].is_boolean()
        && matches!(i["assignee"].as_str(), Some("owner" | "chat"))
        && i["status"].as_str().is_some_and(|s| STATES.contains(&s))
        && (!detail || i["body"].is_string() && (closed || i["blockers"].is_u64()))
        && question.is_none_or(|q| detail && i["status"] == "needs_you" && q.is_string())
}

fn valid(request: &Value, data: &Value) -> bool {
    let limit = request["limit"].as_u64().unwrap_or(20).min(20) as usize;
    match request["action"].as_str() {
        Some("add") => fields(data, 1) && owner::id(&data["id"]) && data["id"] == request["requestId"],
        Some("opened") => fields(data, 1) && event_id(&data["seenEventId"]),
        Some("comment") => fields(data, 1) && request["revision"].as_u64()
            .and_then(|rev| rev.checked_add(1)).is_some_and(|rev| data["commentRevision"] == rev),
        Some("link") => linked(request, data),
        Some("links") => fields(data, 3) && data["revision"].is_u64() && data["more"].is_boolean()
            && data["links"].as_array().is_some_and(|rows| rows.len() <= limit && rows.iter().all(|row|
                fields(row, 2) && row["ref"].as_str().is_some_and(|s| match row["kind"].as_str() {
                    Some("pr") => pull_request(s),
                    Some("url") => https(s),
                    _ => false,
                }))),
        Some("attachments") => fields(data, 3) && data["revision"].is_u64() && data["more"].is_boolean()
            && data["attachments"].as_array().is_some_and(|rows| rows.len() <= limit && rows.iter()
                .all(|file| attachment(file, &data["revision"], false))),
        Some("attachment") => data["id"] == request["attachmentId"]
            && attachment(data, &request["revision"], true),
        Some("reassign") if data == &json!({"unchanged":true}) => true,
        Some("mark" | "status" | "snooze" | "reassign") => data == &json!({"saved":true}),
        Some("targets") => fields(data, 1) && data["chats"].as_array().is_some_and(|rows|
            rows.len() <= 50 && rows.iter().all(|c| fields(c, 3) && owner::id(&c["id"])
                && c["title"].is_string() && c["home"].is_boolean())),
        Some("list" | "inbox") => fields(data, 4) && data["more"].is_u64()
            && event_id(&data["latestEventId"]) && fields(&data["counts"], STATES.len())
            && STATES.iter().all(|s| data["counts"][*s].is_u64())
            && data["items"].as_array().is_some_and(|rows| rows.len() <= limit && rows.iter().all(|i|
                item(i, false)
                && request.get("chatId").is_none_or(|chat| chat == &i["chatId"])
                && (request["action"] != "inbox" || (i["snoozed"] == false
                    && !matches!(i["status"].as_str(), Some("done" | "canceled")))))),
        Some("show") => fields(data, 3) && item(&data["item"], true)
            && data["item"]["id"] == request["item"] && data["more"].is_boolean()
            && data["events"].as_array().is_some_and(|rows| {
                let mut after = request["after"].as_u64().unwrap_or(0);
                rows.len() <= limit && rows.iter().all(|e| {
                    let Some(rev) = e["revision"].as_u64() else { return false };
                    let ordered = rev > after && rev <= data["item"]["revision"].as_u64().unwrap_or(0);
                    after = rev;
                    ordered && fields(e, 3) && e["kind"].is_string() && e["text"].is_string()
                })
            }),
        _ => false,
    }
}

#[cfg(test)]
#[path = "owner_items/tests.rs"]
mod tests;
