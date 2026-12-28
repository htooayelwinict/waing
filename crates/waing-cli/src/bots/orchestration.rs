//! One CLI grammar for the standard and personal launchers.
use super::owner;
use waing_bots_wire::orchestration::Request;
use serde_json::{Value, json};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_orca_commands_do_not_carry_authority() {
        let parsed = parse(&["send","--to","bot:Iris","--type","question","--subject",
            "Check totals","--body","Does the summary include refunds?"]).unwrap();
        assert_eq!(parsed.request.value()["to"], "bot:Iris");
        assert!(parse(&["inbox","--sender","bot:Atlas"]).is_err());
        assert!(parse(&["check","--board","bot:Iris"]).is_err());
        assert!(parse(&["reply","--id","q","--body","yes","--body","no"]).is_err());
        assert!(parse(&["item","reassign","42","--to","bot:Iris"]).is_err());
        let edit = parse(&["item","reassign","42","--to","bot:Iris","--expected-version","7"]).unwrap();
        assert_eq!(edit.request.value()["expectedVersion"],7);
        assert!(parse(&["item","show","42","--as","owner"]).is_err());
        assert!(parse(&["item","list","--limit","0"]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_lost_session_response_requires_reconciliation_and_never_replays() {
        use std::{io::{Read,Write},os::unix::net::UnixStream};
        let request = parse(&["reply","--id","q","--body","yes"]).unwrap().request;
        for (error,expected) in [
            (None,"recovery_required"),
            (Some("item_missing"),"item_missing"),
            (Some("ambiguous_recipient"),"ambiguous_recipient"),
            (Some("storage_error"),"storage_error"),
            (Some("private detail"),"access_denied"),
        ] {
            let (client,mut host)=UnixStream::pair().unwrap();
            let server=std::thread::spawn(move || {
                let mut prefix=[0;4];
                host.read_exact(&mut prefix).unwrap();
                let mut raw=vec![0;u32::from_be_bytes(prefix) as usize];
                host.read_exact(&mut raw).unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(),
                    json!({"action":"reply","id":"q","body":"yes"}));
                if let Some(code)=error {
                    let body=waing_bots_wire::canonical(&json!({"error":code}));
                    host.write_all(&(body.len() as u32).to_be_bytes()).unwrap();
                    host.write_all(body.as_bytes()).unwrap();
                }
                host.shutdown(std::net::Shutdown::Write).unwrap();
                assert_eq!(host.read(&mut prefix).unwrap(),0);
            });
            assert_eq!(exchange(client,&request).unwrap_err(),expected);
            server.join().unwrap();
        }
    }

}

struct Parsed {
    request: Request,
    board: Option<String>,
    operation: Option<String>,
}

fn parse(args: &[&str]) -> Result<Parsed, &'static str> {
    let invalid = "invalid_request";
    let (mut request, mut rest) = match args {
        ["item", action @ ("list" | "add"), tail @ ..] =>
            (json!({"action":format!("item.{action}")}), tail),
        ["item", action, id, tail @ ..] if !id.starts_with('-') =>
            (json!({"action":format!("item.{action}"),"itemId":id}), tail),
        [action @ ("send" | "reply" | "inbox" | "check"), tail @ ..] =>
            (json!({"action":action}), tail),
        _ => return Err(invalid),
    };
    let (mut board, mut operation) = (None, None);
    while let [key, value, tail @ ..] = rest {
        rest = tail;
        let (field, value) = match *key {
            "--board" | "--operation-id" => {
                let slot = if *key == "--board" { &mut board } else { &mut operation };
                if !owner::id(&json!(value)) || slot.replace((*value).to_owned()).is_some() {
                    return Err(invalid);
                }
                continue;
            }
            "--expected-version" | "--offset" | "--limit" => {
                let field = if *key == "--expected-version" { "expectedVersion" } else { &key[2..] };
                (field, json!(value.parse::<u64>().map_err(|_| invalid)?))
            }
            "--item" => ("itemId", json!(value)),
            "--to" | "--type" | "--subject" | "--body" | "--id" | "--text" | "--status" =>
                (&key[2..], json!(value)),
            _ => return Err(invalid),
        };
        if request.get(field).is_some() { return Err(invalid); }
        request[field] = value;
    }
    if !rest.is_empty() || (board.is_some() || operation.is_some())
        && matches!(request["action"].as_str(), Some("send" | "reply" | "check"))
    {
        return Err(invalid);
    }
    Ok(Parsed { request: Request::parse(&request).map_err(|e| e.code)?, board, operation })
}

/// A trusted host can bind a single tool invocation to a private duplex
/// channel. Neither the environment marker nor the payload grants authority.
#[cfg(unix)]
fn session(request: &Request) -> Result<Value, &'static str> {
    use std::os::{fd::AsFd, unix::net::UnixStream};
    let fd = std::io::stdin().as_fd().try_clone_to_owned().map_err(|_| owner::DOWN)?;
    exchange(UnixStream::from(fd), request)
}

#[cfg(unix)]
fn exchange(mut peer:std::os::unix::net::UnixStream, request:&Request)->Result<Value,&'static str>{
    use std::{io::{Read,Write},time::Duration};
    peer.peer_addr().map_err(|_| owner::DOWN)?;
    let timeout = Some(Duration::from_secs(30));
    peer.set_write_timeout(timeout).map_err(|_| owner::DOWN)?;
    peer.set_read_timeout(timeout).map_err(|_| owner::DOWN)?;
    let raw = waing_bots_wire::canonical(request.value());
    if raw.len()>waing_bots_wire::MAX_BODY {return Err("frame_too_large");}
    // Once the request leaves this process only the bound host can
    // reconcile its operation. Do not issue a replacement on lost reply.
    let unknown = "recovery_required";
    peer.write_all(&(raw.len() as u32).to_be_bytes()).and_then(|_| peer.write_all(raw.as_bytes()))
        .map_err(|_| unknown)?;
    let mut prefix = [0;4];
    peer.read_exact(&mut prefix).map_err(|_| unknown)?;
    let size = u32::from_be_bytes(prefix) as usize;
    if size > waing_bots_wire::MAX_BODY { return Err(unknown); }
    let mut raw = vec![0;size];
    peer.read_exact(&mut raw).map_err(|_| unknown)?;
    let response: Value = serde_json::from_slice(&raw).map_err(|_| unknown)?;
    if waing_bots_wire::canonical(&response).as_bytes() != raw || response.as_object().is_none_or(|m| m.len()!=1) {
        return Err(unknown);
    }
    if response["data"].is_object() { return Ok(response["data"].clone()); }
    Err(match response["error"].as_str() {
        Some("bot_ask_waiting") => "bot_ask_waiting",
        Some("item_changed") => "item_changed",
        Some("item_missing") => "item_missing",
        Some("item_closed") => "item_closed",
        Some("item_has_open_work") => "item_has_open_work",
        Some("not_owner") => "not_owner",
        Some("chat_missing") => "chat_missing",
        Some("bot_missing") => "bot_missing",
        Some("ambiguous_recipient") => "ambiguous_recipient",
        Some("invalid_request") => "invalid_request",
        Some("frame_too_large") => "frame_too_large",
        Some("stale_revision") => "stale_revision",
        Some("storage_error") => "storage_error",
        Some("recovery_required") => "recovery_required",
        Some("operation_conflict") => "operation_conflict",
        _ => "access_denied",
    })
}

pub(crate) fn run(args: &[&str]) -> Result<Value, &'static str> {
    let Parsed { request, board, operation } = parse(args)?;
    #[cfg(unix)]
    if std::env::var_os("WAING_BOT_CHANNEL").is_some() {
        if board.is_some() || operation.is_some() { return Err("invalid_request"); }
        return session(&request);
    }
    if matches!(request.value()["action"].as_str(), Some("send"|"reply"|"check")) {
        return Err("authenticated_session_required");
    }
    let mut client = owner::Client::default();
    let view = owner::list(&mut client,false)?;
    let bots = view["bots"].as_array().ok_or(owner::BAD)?;
    let bot = match board {
        Some(id) if bots.iter().any(|b| b["id"] == id) => id,
        Some(_) => return Err("bot_missing"),
        None if bots.len()==1 => bots[0]["id"].as_str().ok_or(owner::BAD)?.to_owned(),
        None => return Err("board_required"),
    };
    client.instance = view["host"]["instance"].as_str().map(str::to_owned);
    let op = match operation { Some(id) => id, None => owner::nonce()? };
    client.panel(&json!({"panel":"orchestration","bot":bot,"roster":view["roster_id"],
        "op":op,"request":request.value()}))
}
