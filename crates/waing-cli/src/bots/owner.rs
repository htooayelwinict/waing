//! Local owner client. The sibling helper verifies the socket and profile before sending.
use super::{Bots, Exit, launch_binding, provider};
use waing_bots_wire::{Actor, Command as Wire, MAX_BODY};
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Value, json};
use std::{
    io::{IsTerminal, Read, Write},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(super) struct Unique(pub(super) Value);

#[test]
fn panel_nulls_are_distinct_from_invalid_owner_input_and_duplicate_keys() {
    let empty_picture = br#"{"data":{"png":null}}"#;
    assert!(serde_json::from_slice::<Unique>(empty_picture).is_err());
    assert!(serde_json::from_slice::<Parsed<true>>(empty_picture).unwrap().0["data"]["png"].is_null());
    assert!(serde_json::from_slice::<Parsed<true>>(br#"{"data":{"png":null,"png":"other"}}"#).is_err());
}

#[test]
fn identity_input_allows_only_the_two_explicit_look_clears() {
    let clear = br#"{"action":"look","outfit":null,"color":null}"#;
    assert_eq!(read_identity(clear.as_slice(),clear.len()),
               Some(json!({"action":"look","outfit":null,"color":null})));
    assert!(read_identity(clear.as_slice(),clear.len()-1).is_none());
    assert!(serde_json::from_slice::<Unique>(clear).is_err());
    for bad in [
        r#"{"action":"look","avatar":null}"#,
        r#"{"action":"look","color":null,"color":"red"}"#,
        r#"{"action":"look","outfit":{"color":null}}"#,
        r#"{"action":"look","outfit":[null]}"#,
        r#"{"action":"look","outfit":null,"lookAtRevision":null}"#,
        r#"{"action":"setup","model":null}"#,
        r#"{"action":"avatar.upload","png":null}"#,
    ] {
        assert!(read_identity(bad.as_bytes(),bad.len()).is_none());
    }
}

#[test]
fn discord_clears_only_the_selected_default() {
    let clear=br#"{"action":"setDefaultBot","defaultBotId":null}"#;
    let read=|b:&[u8]|read_panel_input(b,b.len(),"setDefaultBot",&["defaultBotId"]);
    assert_eq!(read(clear),Some(json!({"action":"setDefaultBot","defaultBotId":null})));
    assert!(read_identity(clear.as_slice(),clear.len()).is_none());
    assert!(serde_json::from_slice::<Unique>(clear).is_err());
    for bad in [
        r#"{"action":"setDefaultBot","defaultBotId":null,"defaultBotId":"bot"}"#,
        r#"{"action":"setDefaultBot","guildId":null}"#,
        r#"{"action":"setDefaultBot","defaultBotId":[null]}"#,
        r#"{"action":"join","defaultBotId":null}"#,
        r#"{"action":"look","color":null}"#,
    ] {assert!(read(bad.as_bytes()).is_none());}
}

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Unique(Parsed::<false>::deserialize(d)?.0))
    }
}

struct Parsed<const NULLS: bool, const NUMBERS: bool = false>(Value);
impl<'de, const NULLS: bool, const NUMBERS: bool> Deserialize<'de> for Parsed<NULLS, NUMBERS> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Parse<const ALLOW: bool, const FULL: bool>;
        impl<'de, const ALLOW: bool, const FULL: bool> Visitor<'de> for Parse<ALLOW, FULL> {
            type Value = Parsed<ALLOW, FULL>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("Bots data")
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                if ALLOW { Ok(Parsed(Value::Null)) } else { Err(E::custom("unexpected null")) }
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<Self::Value, E> {
                Ok(Parsed(json!(s)))
            }
            fn visit_bool<E: de::Error>(self, b: bool) -> Result<Self::Value, E> {
                Ok(Parsed(json!(b)))
            }
            fn visit_u64<E: de::Error>(self, n: u64) -> Result<Self::Value, E> {
                Ok(Parsed(json!(n)))
            }
            fn visit_i64<E: de::Error>(self, n:i64) -> Result<Self::Value,E> {
                if FULL { Ok(Parsed(json!(n))) } else { Err(E::custom("unexpected signed number")) }
            }
            fn visit_f64<E: de::Error>(self, n:f64) -> Result<Self::Value,E> {
                if FULL && n.is_finite() { Ok(Parsed(json!(n))) } else { Err(E::custom("unexpected fraction")) }
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut a = vec![];
                while let Some(Parsed(v)) = seq.next_element::<Parsed<ALLOW, FULL>>()? {
                    a.push(v)
                }
                Ok(Parsed(Value::Array(a)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut m = serde_json::Map::new();
                while let Some((k, Parsed(v))) = map.next_entry::<String, Parsed<ALLOW, FULL>>()? {
                    if m.insert(k, v).is_some() {
                        return Err(de::Error::custom("duplicate"));
                    }
                }
                Ok(Parsed(Value::Object(m)))
            }
        }
        d.deserialize_any(Parse::<NULLS, NUMBERS>)
    }
}
pub(super) fn id(s: &Value) -> bool {
    s.as_str().is_some_and(|s| {
        s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}
pub fn nonce() -> Result<String, &'static str> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| "host_unavailable")?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}
pub(super) fn valid_bot(b: &Value, rev: u64) -> bool {
    b.as_object().is_some_and(|o| o.len() == 4)
        && id(&b["id"])
        && b["paused"].is_boolean()
        && b["revision"].as_u64().is_some_and(|r| r <= rev)
        && b["name"].as_str().is_some_and(|s| {
            !s.trim().is_empty()
                && s.encode_utf16().count() <= 64
                && !s.chars().any(char::is_control)
        })
}
fn validated(w: &Wire, reply: &Value) -> Option<(u64, Value)> {
    let view = &reply["view"];
    let r = &reply["receipt"];
    let rev = r["revision"].as_u64()?;
    if reply.as_object()?.len() != 2
        || *r != serde_json::to_value(w.receipt("accepted", rev, rev).ok()?).ok()?
    {
        return None;
    }
    let q = &w.request;
    use waing_bots_wire::Action::*;
    let v = view.as_object()?;
    let ok =
        if q.action() == &List {
            v.len() == 4 + usize::from(v.contains_key("next"))
                && id(&view["roster_id"])
                && id(&view["host"]["instance"])
                && view["host"].as_object()?.len() == 1
                && view["enabled"].is_boolean()
                && view["bots"].as_array()?.iter().all(|b| valid_bot(b, rev))
                && q.after().is_none_or(|_| q.expected_revision() == rev)
                && v.get("next")
                    .is_none_or(|n| n.as_i64().is_some_and(|n| n > 0))
        } else {
            if rev != q.expected_revision().checked_add(1)? || v.len() != 1 {
                return None;
            }
            match q.action() {
                Create | Update => {
                    let b = &view["bot"];
                    valid_bot(b, rev)
                        && b["revision"] == rev
                        && q.name()
                            .is_none_or(|s| s.trim().is_empty() || b["name"] == s.trim())
                        && if q.action() == &Create {
                            b["paused"] == false
                                && (q.name()?.trim() != ""
                                    || b["name"] == "New bot"
                                    || b["name"].as_str()?.strip_prefix("New bot ").is_some_and(
                                        |s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
                                    ))
                        } else {
                            b["id"] == q.target() && q.paused().is_none_or(|p| b["paused"] == p)
                        }
                }
                Delete => view["deleted"] == true,
                Settings => view["enabled"] == q.enabled()?,
                List => false,
            }
        };
    ok.then(|| (rev, view.clone()))
}
fn wire(body: &Value) -> Result<(Wire, Vec<u8>), &'static str> {
    let bytes = serde_json::to_vec(body).map_err(|_| "invalid_request")?;
    if bytes.len() > MAX_BODY {
        return Err("invalid_request");
    }
    let mut frame = (bytes.len() as u32).to_be_bytes().to_vec();
    frame.extend(bytes);
    let request = waing_bots_wire::decode(&frame).map_err(|_| "invalid_request")?;
    let actor = Actor {
        bot: request.target().into(),
        grant_revision: 0,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 0,
        role: "owner".into(),
        tenant: "local".into(),
    };
    Ok((Wire { actor, request }, frame))
}
#[derive(Default)]
pub(super) struct Client {
    pub(super) roster: Option<String>,
    pub(super) instance: Option<String>,
    pub(super) committed: bool,
}
pub(super) const BAD: &str = "invalid_response";
pub(super) const DOWN: &str = "host_unavailable";
fn invoke(mut cmd: Command, frame: &[u8]) -> Result<(bool, Vec<u8>, Vec<u8>), &'static str> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| DOWN)?;
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    let mut errors = child.stderr.take().unwrap();
    thread::scope(|scope| {
        let send = scope.spawn(move || input.write_all(frame));
        let read = scope.spawn(move || {
            let mut bytes = vec![];
            output
                .take((MAX_BODY + 5) as u64)
                .read_to_end(&mut bytes)
                .map(|_| bytes)
        });
        let until = Instant::now() + Duration::from_secs(35);
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) if Instant::now() < until => thread::sleep(Duration::from_millis(4)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(DOWN);
                }
            }
        };
        let mut stderr = vec![];
        errors
            .by_ref()
            .take(128)
            .read_to_end(&mut stderr)
            .map_err(|_| DOWN)?;
        let written = send.join().map_err(|_| DOWN)?;
        if status.success() && written.is_err() {
            return Err(DOWN);
        }
        Ok((
            status.success(),
            read.join().map_err(|_| DOWN)?.map_err(|_| DOWN)?,
            stderr,
        ))
    })
}
// A process holds its lease across individual one-shot exchanges. The kernel
// releases it on normal exit and SIGKILL. Never lock a link or a shared file.
fn keep_alive(root: &std::path::Path) {
    use std::{
        fs::{File, OpenOptions},
        os::unix::fs::{MetadataExt, OpenOptionsExt},
        sync::OnceLock,
    };
    static LEASE: OnceLock<File> = OnceLock::new();
    if LEASE.get().is_some() {
        return;
    }
    let lease_name = if super::STANDARD_CLIENT {
        "apps.lock"
    } else {
        "personal-apps.lock"
    };
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("bots").join(lease_name))
    else {
        return;
    };
    let Ok(meta) = file.metadata() else { return };
    // SAFETY: geteuid has no arguments and no preconditions.
    if meta.is_file()
        && meta.uid() == unsafe { libc::geteuid() }
        && meta.nlink() == 1
        && meta.mode() & 0o077 == 0
        && file.try_lock_shared().is_ok()
    {
        let _ = LEASE.set(file);
    }
}

// A new host can lose the profile lock to a peer or reply with a fault.
// Reap on every return path without holding up a successful exchange.
#[derive(Default)]
struct Started(Option<std::process::Child>);
impl Drop for Started {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

impl Client {
    fn exchange(&mut self, body: &Value) -> Result<(u64, Value), &'static str> {
        let (w, frame) = wire(body)?;
        let data = self.transport(&frame, false, false)?;
        validated(&w, &data).ok_or(BAD)
    }

    pub(super) fn panel(&mut self, q: &Value) -> Result<Value, &'static str> {
        let needs_provider = matches!(q["panel"].as_str(), Some("send" | "resume" | "detail" | "kickoff" | "deliver" | "memory-run" | "room-run" | "schedule-run"));
        let client = if needs_provider {
            Some(provider().ok_or("provider_required")?)
        } else {
            None
        };
        self.panel_with(q, client)
    }

    pub(super) fn panel_with(&mut self, q: &Value, provider: Option<waing_host::openai::OpenAi>) -> Result<Value, &'static str> {
        if !id(&q["roster"]) || self.roster.as_deref() != q["roster"].as_str() {
            return Err("stale_revision");
        }
        let bytes = waing_bots_wire::canonical(q).into_bytes();
        if bytes.len() > MAX_BODY {
            return Err("frame_too_large");
        }
        let mut frame = vec![];
        if let Some(client) = &provider {
            client.bootstrap(&mut frame).map_err(|_| DOWN)?;
        }
        frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        frame.extend(bytes);
        let mut response = self.transport(&frame, provider.is_some(), true)?;
        if response.as_object().is_none_or(|m| m.len() != 2)
            || response["panel"] != q["panel"]
            || !response["data"].is_object()
        {
            return Err(BAD);
        }
        Ok(response["data"].take())
    }

    fn transport(&mut self, frame: &[u8], provider: bool, panel: bool) -> Result<Value, &'static str> {
        let bin = waing_bots_wire::native::sibling("waing-bots-host").map_err(|_| DOWN)?;
        let root = crate::agent_dir().ok_or(DOWN)?;
        let limit = Instant::now() + Duration::from_secs(5);
        let mut started = Started::default();
        let child = &mut started.0;
        loop {
            keep_alive(&root);
            let mut cmd = Command::new(&bin);
            cmd.env_clear();
            if super::STANDARD_CLIENT {
                cmd.arg("--standard-client");
            }
            if provider {
                cmd.arg("exchange-provider")
                    .arg(&root)
                    .arg(self.roster.as_deref().ok_or(BAD)?);
            } else if let Some(i) = &self.instance {
                cmd.arg("exchange").arg(&root).arg(i);
            } else if let Some(r) = &self.roster {
                cmd.arg("exchange-roster").arg(&root).arg(r);
            } else {
                cmd.arg("exchange").arg(&root);
            }
            let (ok, out, err) = invoke(cmd, frame)?;
            if !ok {
                match err.as_slice() {
                    b"personal_host_active\n" => return Err("host_busy"),
                    b"stale_revision\n" => return Err("stale_revision"),
                    b"storage_error\n" => return Err("storage_error"),
                    b"access_denied\n" => return Err("access_denied"),
                    b"host_offline\n" if self.instance.is_some() => return Err("stale_revision"),
                    b"host_offline\n" if Instant::now() < limit => {
                        if let Some(c) = child.as_mut()
                            && let Some(s) = c.try_wait().map_err(|_| DOWN)?
                        {
                            match s.code() {
                                Some(1) => *child = None,
                                Some(2) => return Err("access_denied"),
                                Some(3) => return Err("migration_failed"),
                                Some(4) => return Err("storage_error"),
                                _ => return Err(DOWN),
                            }
                        }
                        if child.is_none() {
                            use std::os::unix::process::CommandExt;
                            let (mode, binding) = launch_binding(&root);
                            let mut serve = Command::new(&bin);
                            serve
                                .env_clear()
                                .arg(mode)
                                .arg(&root)
                                .stdin(binding.map(Stdio::from).unwrap_or_else(Stdio::null))
                                .stdout(Stdio::null())
                                .stderr(Stdio::null());
                            // SAFETY: setsid is async-signal-safe. The child inherits no terminal streams.
                            unsafe {
                                serve.pre_exec(|| {
                                    if libc::setsid() < 0 {
                                        Err(std::io::Error::last_os_error())
                                    } else {
                                        Ok(())
                                    }
                                });
                            }
                            *child = Some(serve.spawn().map_err(|_| DOWN)?);
                        }
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    _ => return Err(DOWN),
                }
            }
            if out.len() < 4
                || out.len() > MAX_BODY + 4
                || u32::from_be_bytes(out[..4].try_into().unwrap()) as usize != out.len() - 4
            {
                return Err(BAD);
            }
            let data = if panel {
                serde_json::from_slice::<Parsed<true>>(&out[4..]).map_err(|_| BAD)?.0
            } else {
                serde_json::from_slice::<Unique>(&out[4..]).map_err(|_| BAD)?.0
            };
            if let Some(e) = data["error"].as_str() {
                let committed = data["committed"] == true;
                if data.as_object().ok_or(BAD)?.len() != 1 + usize::from(committed)
                    || committed
                        && !matches!(
                            e,
                            "home_conflict" | "access_denied" | "home_error" | "storage_error"
                        )
                {
                    return Err(BAD);
                }
                self.committed = committed;
                if e == "host_busy" && Instant::now() < limit {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
                return Err(owner_fault(e));
            }

            keep_alive(&root);
            return Ok(data);
        }
    }
}

fn listing() -> Result<Value, &'static str> {
    Ok(
        json!({"major":1,"action":"bots.list","target":"local","operation_id":nonce()?,"expected_revision":0}),
    )
}
/// Single-bot panels need the current roster and revision, even during Skip.
/// The host authorizes the target independently of which page contains it.
pub(super) fn first_page(c: &mut Client) -> Result<(u64, Value), &'static str> {
    let (rev, view) = c.exchange(&listing()?)?;
    c.roster = view["roster_id"].as_str().map(String::from);
    Ok((rev, view))
}
pub(super) fn list(c: &mut Client, home: bool) -> Result<Value, &'static str> {
    let (rev, mut view) = first_page(c)?;
    if home && view["enabled"] == false {
        return Ok(view);
    }
    let mut after = 0;
    while let Some(next) = view.as_object_mut().unwrap().shift_remove("next") {
        let n = next.as_u64().ok_or(BAD)?;
        if n <= after {
            return Err(BAD);
        }
        after = n;
        let mut q = listing()?;
        q["after"] = next;
        q["expected_revision"] = json!(rev);
        let (_, mut page) = c.exchange(&q)?;
        if page["host"] != view["host"] || page["roster_id"] != view["roster_id"] {
            return Err("stale_revision");
        }
        view["bots"]
            .as_array_mut()
            .unwrap()
            .append(page["bots"].as_array_mut().unwrap());
        if let Some(n) = page.get("next") {
            view["next"] = n.clone()
        }
    }
    view["revision"] = json!(rev);
    Ok(view)
}
pub(super) fn input() -> Option<Value> {
    bounded_input(MAX_BODY)
}

#[cfg(feature = "bots-only")]
pub(super) fn identity_input(limit: usize) -> Option<Value> {
    let input = std::io::stdin();
    if input.is_terminal() {
        return None;
    }
    read_identity(input.lock(), limit)
}

#[cfg(any(feature = "bots-only", test))]
fn read_identity(input: impl Read, limit: usize) -> Option<Value> {
    read_panel_input(input,limit,"look",&["color","outfit"])
}

#[cfg(feature = "bots-only")]
pub(super) fn discord_input()->Option<Value>{
    let input=std::io::stdin();
    if input.is_terminal(){return None;}
    read_panel_input(input.lock(),MAX_BODY,"setDefaultBot",&["defaultBotId"])
}

#[cfg(any(feature = "bots-only", test))]
fn read_panel_input(input:impl Read,limit:usize,action:&str,nullable:&[&str])->Option<Value>{
    fn contains_null(v: &Value) -> bool {
        match v {
            Value::Null => true,
            Value::Array(a) => a.iter().any(contains_null),
            Value::Object(o) => o.values().any(contains_null),
            _ => false,
        }
    }

    let mut data = Vec::new();
    input.take(limit.checked_add(1)? as u64).read_to_end(&mut data).ok()?;
    if data.len() > limit {
        return None;
    }
    let Parsed(value) = serde_json::from_slice::<Parsed<true>>(&data).ok()?;
    let can_clear = value["action"] == action;
    for (key, item) in value.as_object()? {
        if can_clear && nullable.contains(&key.as_str()) && item.is_null() {
            continue;
        }
        if contains_null(item) {
            return None;
        }
    }
    Some(value)
}

pub(super) fn bounded_input(limit:usize) -> Option<Value> {
    let mut data = vec![];
    if std::io::stdin().is_terminal() {
        return None;
    }
    std::io::stdin()
        .take((limit + 1) as u64)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() > limit {
        return None;
    }
    let Unique(value) = serde_json::from_slice(&data).ok()?;
    Some(value)
}

fn mutation(action: &Bots) -> Option<(Value, Option<String>)> {
    request(action, input()?)
}
/// The host request for an action object, as `--action` reads it on stdin.
pub(super) fn request(action: &Bots, mut value: Value) -> Option<(Value, Option<String>)> {
    let m = value.as_object_mut()?;
    let roster = m.remove("roster_id");
    let (op, rev, roster) = match (
        m.remove("operation_id"),
        m.remove("expected_revision"),
        roster,
    ) {
        (Some(o), Some(r), Some(s)) if id(&s) => (o, r, Some(s.as_str()?.to_owned())),
        (None, None, None) => (json!(nonce().ok()?), json!(0), None),
        _ => return None,
    };
    let mut q = json!({"target":"local","major":1,"operation_id":op,"expected_revision":rev});
    match action {
        Bots::Create => {
            q["action"] = json!("bots.create");
            q["name"] = m.remove("name")?;
        }
        Bots::Update => {
            q["action"] = json!("bots.update");
            q["target"] = m.remove("botId")?;
            for (k, v) in m.remove("updates")?.as_object()? {
                if !matches!(k.as_str(), "name" | "paused") {
                    return None;
                }
                q[k] = v.clone()
            }
        }
        Bots::Delete => {
            q["action"] = json!("bots.delete");
            q["target"] = m.remove("botId")?;
            q["delete_folder"] = m.remove("deleteFolder").unwrap_or(json!(false));
        }
        Bots::Settings => {
            q["action"] = json!("settings.update");
            q["enabled"] = m.remove("botsEnabled")?;
        }
        _ => return None,
    }
    if !m.is_empty() {
        return None;
    }
    wire(&q).ok()?;
    Some((q, roster))
}
/// Send one mutation. Without a roster the current revision is read first,
/// and `retry` says how to repeat the request exactly.
pub(super) fn send(
    c: &mut Client,
    mut q: Value,
    retry: &mut Option<Value>,
) -> Result<Value, &'static str> {
    if c.roster.is_none() {
        let (rev, v) = c.exchange(&listing()?)?;
        c.instance = v["host"]["instance"].as_str().map(String::from);
        q["expected_revision"] = json!(rev);
        *retry = Some(
            json!({"expected_revision":rev,"operation_id":q["operation_id"],"roster_id":v["roster_id"]}),
        );
    }
    c.exchange(&q).map(|(_, v)| v)
}
pub fn run(action: Bots, as_json: bool) -> Exit {
    let mut c = Client::default();
    let mut retry = None;
    let invalid = || Exit {
        code: 2,
        stdout: if as_json {
            "{\"error\":\"invalid_request\"}\n".into()
        } else {
            String::new()
        },
        stderr: "Expected a valid Bots action object on stdin\n".into(),
    };
    let result = if matches!(action, Bots::Home | Bots::List) {
        list(&mut c, action == Bots::Home)
    } else {
        let Some((q, roster)) = mutation(&action) else {
            return invalid();
        };
        c.roster = roster;
        send(&mut c, q, &mut retry)
    };
    match result {
        Ok(v) => {
            let stdout = if action == Bots::Home && v["enabled"] == false {
                "Bots disabled\n".into()
            } else if !as_json && v["bots"].is_array() {
                let mut s = "Bots\n".to_string();
                for b in v["bots"].as_array().unwrap() {
                    s.push_str(b["name"].as_str().unwrap());
                    s.push('\n')
                }
                s
            } else {
                format!("{v}\n")
            };
            Exit {
                code: 0,
                stdout,
                stderr: String::new(),
            }
        }
        Err(code) => {
            let mut body = json!({"error":code});
            let mut err = String::new();
            if c.committed {
                body["committed"] = json!(true);
                if !as_json {
                    err.push_str(
                        "The operation committed. Retry it to finish repairing the home.\n",
                    )
                }
            }
            if let Some(info) = retry
                && (c.committed
                    || matches!(
                        code,
                        DOWN | BAD | "host_error" | "storage_error" | "home_error" | "host_busy"
                    ))
            {
                if !as_json {
                    err.push_str(&format!("Retry the same input with {info}\n"))
                }
                body.as_object_mut()
                    .unwrap()
                    .extend(info.as_object().unwrap().clone());
            }
            err.push_str(if code == DOWN {
                "Bots host unavailable\n"
            } else {
                "Bots request failed\n"
            });
            Exit {
                code: 1,
                stdout: if as_json {
                    format!("{body}\n")
                } else {
                    String::new()
                },
                stderr: err,
            }
        }
    }
}

/// The private socket gets a single bootstrap frame, never the environment.
pub(super) fn openai(model: &str) -> Option<waing_host::openai::OpenAi> {
    use waing_host::openai::OpenAi;
    let client = match std::env::var_os("WAING_TEST_LOOPBACK_PORT") {
        Some(port) => OpenAi::loopback(model, port.to_str()?.parse().ok()?).ok()?,
        None => {
            let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
            let agent = crate::agent_dir()?;
            let store = waing_host::credentials::Store::at_agent(std::path::Path::new(&home), &agent);
            let fallback = std::env::var("OPENAI_API_KEY").ok();
            let grant = store.openai(None, fallback.as_deref()).ok()?;
            OpenAi::new(model, grant.secret()?.expose()).ok()?
        }
    };
    Some(client.with_max_retries(0))
}

#[test]
fn only_tool_call_arguments_accept_nested_json_numbers_and_nulls() {
    let input=br#"{"action":"call","request":{"operation":"tools.call","arguments":{"rows":[-1,0.25,null]}}}"#;
    let q=read_tools(&input[..],input.len()).unwrap();
    assert_eq!(q["request"]["arguments"]["rows"],json!([-1,0.25,null]));
    assert!(read_tools(&input[..],input.len()-1).is_none());
    assert!(serde_json::from_slice::<Unique>(input).is_err());
    for bad in [
        r#"{"action":"call","request":{"operation":"tools.call","arguments":{"n":1,"n":2}}}"#,
        r#"{"action":"call","request":{"operation":"tools.call","arguments":null}}"#,
        r#"{"action":"call","request":{"operation":"tools.call","arguments":{},"extra":-1}}"#,
        r#"{"action":"call","request":{"operation":"tools.call","arguments":{}},"id":0.5}"#,
        r#"{"action":"call","request":{"operation":"prompts.get","arguments":{"n":null}}}"#,
        r#"{"action":"receipt","operationId":null}"#,
    ] { assert!(read_tools(bad.as_bytes(),bad.len()).is_none()); }
    assert_eq!(owner_fault("operation_settled"),"operation_settled");
    assert_eq!(owner_fault("operation_settled private"),"host_error");
}


fn owner_fault(e:&str)->&'static str {
    [
        "access_denied",
        "invalid_request",
        "frame_too_large",
        "storage_error",
        "home_conflict",
        "home_error",
        "bots_disabled",
        "provider_required",
        "provider_error",
        "bot_paused",
        "chat_replaced",
        "chat_missing",
        "session_busy",
        "recovery_required",
        "bot_avatar_invalid",
        "bot_avatar_changed",
        "item_changed", "item_missing", "item_closed", "item_has_open_work",
        "not_owner", "invalid_argument", "ambiguous_recipient", "bot_ask_waiting",
        "admission_refused",
        "bot_suggestions_removed",
        "unsupported_agent",
        "sharing_off", "shares_full", "share_missing", "invalid_email",
        "offer_missing", "offer_reserved", "offer_cancelled", "offer_answered",
        "offer_expired", "proposal_changed", "package_required", "package_changed",
        "package_identity_mismatch", "package_invalid", "package_secret",
        "invalid_agent", "import_conflict", "package_size_limit",
        "stale_revision",
        "operation_conflict", "operation_settled",
        "invalid_name",
        "bot_name_taken",
        "bot_missing",
        "google_not_found", "google_unavailable", "google_outcome_unknown",
        "google_download_missing", "response_too_large",
        "google_off", "google_account_missing", "google_account_denied",
        "google_permission_required", "google_transport_held", "google_approval_required",
        "managed_account_required", "connector_unavailable", "name_taken",
        "webhook_not_found", "queue_full", "secret", "invalid_mcp_server",
        "work_active",
        "run_not_found", "run_already_sent", "work_unavailable", "coding_context_required",
        "memory_changed", "memory_limit", "bot_memory_no_fact", "not_found",
        "already_started", "already_dismissed", "no_longer_listed", "runner_required",
        "host_busy",
    ]
    .into_iter()
    .find(|code| *code == e)
    .unwrap_or("host_error")
}

#[cfg(feature="bots-only")]
pub(super) fn tools_input()->Option<Value>{
    let input=std::io::stdin();
    if input.is_terminal(){return None;}
    read_tools(input.lock(),MAX_BODY)
}

#[cfg(any(feature="bots-only",test))]
fn read_tools(input:impl Read,limit:usize)->Option<Value>{
    fn ordinary(v:&Value)->bool {
        match v {
            Value::Null=>false,
            Value::Number(n)=>n.is_u64(),
            Value::Array(a)=>a.iter().all(ordinary),
            Value::Object(o)=>o.values().all(ordinary),
            _=>true,
        }
    }
    let mut data=Vec::new();
    input.take(limit.checked_add(1)? as u64).read_to_end(&mut data).ok()?;
    if data.len()>limit{return None;}
    let Parsed(mut q)=serde_json::from_slice::<Parsed<true,true>>(&data).ok()?;
    q.as_object()?;
    if q["action"]=="call" && q["request"]["operation"]=="tools.call" {
        if !q["request"]["arguments"].is_object(){return None;}
        let args=std::mem::replace(&mut q["request"]["arguments"],json!({}));
        if !ordinary(&q){return None;}
        q["request"]["arguments"]=args;
    } else if !ordinary(&q){return None;}
    Some(q)
}
