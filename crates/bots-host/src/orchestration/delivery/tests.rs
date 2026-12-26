use super::*;
use crate::{orchestration::{Actor, CardCall, Request, enqueue, mailbox}, turns::Audience};
use std::{os::unix::fs::PermissionsExt, process::Command};

#[path = "../../../tests/support/matched_runner.rs"]
mod matched_runner;
#[path = "../../../tests/support/observation.rs"]
mod observation;

thread_local! {
    pub(super) static EXIT_AFTER_ADMISSION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[test]
fn bedrock_board_is_separate_from_mail() {
    let (_root, host, _) = fixture();
    let model = waing_host::openai::Bedrock::new("us.amazon.nova-pro-v1:0", "us-east-1", "test-only").unwrap();
    let supervisor = Supervisor::bedrock(&host, model).unwrap();
    assert!(supervisor.can_bind_board());
    assert!(!supervisor.mail_tools(&format!("mail-{ID}")));
}

fn fixture() -> (tempfile::TempDir, Host, Actor) {
    let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = crate::open(root.path()).unwrap();
    let make = |name: &str| {
        let view = h.roster_change("local", json!({"action":"bots.create","target":"local",
            "operation_id":format!("make-{name}"),"name":name})).unwrap();
        let bot = view["bot"]["id"].as_str().unwrap().to_owned();
        let session = h.chats(&bot, Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap().id;
        Actor { bot, session, owner:false }
    };
    let sender = make("Atlas");
    let recipient = make("Iris");
    h.lifecycle(|t| {
        schema(t)?;
        enqueue(t, &sender, (&recipient.bot, &recipient.session),
            &json!({"type":"question","subject":"Totals","body":"Include refunds?"}), ID, None, 1)
    }).unwrap();
    (root, h, recipient)
}

#[test]
fn no_provider_or_an_already_checked_message_never_starts_a_turn() {
    let (_root, h, a) = fixture();
    let deliver = || h.deliver_mail(&a.bot, &a.session, ID, None);
    assert_eq!(deliver().unwrap()["delivery"], "pending");
    h.lifecycle(|t| mailbox(t, &a, &json!({"action":"check"}), 2)).unwrap();
    assert_eq!(deliver().unwrap()["delivery"], "checked");
    let s = Supervisor::offline_fixture(&h).unwrap();
    assert_eq!(deliver_with(&s, &a.bot, &a.session, ID, Path::new("/missing")).unwrap()["delivery"], "checked");
    assert!(h.chats(&a.bot, Audience::Owner).messages(&a.session).unwrap().is_empty());
    let attempts: i64 = h.connection().unwrap().query_row("SELECT count(*) FROM engine_attempts",
        [], |r| r.get(0)).unwrap();
    assert_eq!(attempts, 0);
}

#[test]
#[ignore = "requires an explicit native runner"]
fn interrupted_dispatch_does_not_boot_a_second_runner_or_check_mail() {
    let runner = matched_runner::runner();
    let (_root, h, a) = fixture();
    let s = Supervisor::offline_fixture(&h).unwrap();
    let (_, child) = s.launch_chat(&runner, &ipc::owner(&a.bot), &a.session).unwrap();
    drop(Runner(child));
    // The host lost its process after entering dispatch. No admission receipt
    // proves what happened. An unavailable executable must never be needed.
    h.connection().unwrap().execute(
        "UPDATE bot_mail_delivery SET state='dispatching' WHERE message=?", [ID]).unwrap();
    let result = deliver_with(&s,&a.bot,&a.session,ID,Path::new("/missing")).unwrap();
    assert_eq!(result["delivery"], "uncertain");
    let checked = h.lifecycle(|t| mailbox(t, &a, &json!({"action":"check"}), 2)).unwrap();
    assert_eq!(checked["messages"], json!([]));
    assert!(h.chats(&a.bot,Audience::Owner).messages(&a.session).unwrap().is_empty());
    let pending: bool = h.connection().unwrap().query_row(
        "SELECT m.checked IS NULL AND d.receipt IS NULL AND NOT EXISTS(SELECT 1 FROM engine_intents)
         FROM bot_mail m JOIN bot_mail_delivery d ON m.id=d.message WHERE m.id=?", [ID],
        |r| r.get(0)).unwrap();
    assert!(pending);
}

#[test]
#[ignore = "requires an explicit native runner"]
fn restart_after_admission() {
    let runner = matched_runner::runner();
    if let Some(root) = std::env::var_os("WAING_MAIL_CUT_PROFILE") {
        let h = crate::open(Path::new(&root)).unwrap();
        let s = Supervisor::offline_fixture(&h).unwrap();
        let (bot, session): (String, String) = h.connection().unwrap().query_row(
            "SELECT recipient,destination FROM bot_mail WHERE id=?", [ID],
            |r| Ok((r.get(0)?,r.get(1)?))).unwrap();
        EXIT_AFTER_ADMISSION.set(true);
        deliver_with(&s, &bot, &session, ID, &runner).unwrap();
        panic!("missed the admission cut");
    }
    let (root, h, a) = fixture();
    // The parent owns the live child. Only the host holding the admission
    // exits, leaving that same runner and its process-local counter intact.
    let s = Supervisor::offline_fixture(&h).unwrap();
    let (_, child) = s.launch_chat(&runner, &ipc::owner(&a.bot), &a.session).unwrap();
    let _live = Runner(child);
    drop(s);
    drop(h);
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored","--exact","orchestration::delivery::tests::restart_after_admission"])
        .env("WAING_MAIL_CUT_PROFILE", root.path())
        .status().unwrap();
    assert_eq!(status.code(), Some(73));
    let observe = || observation::fixture_observation(root.path(), &a.session);
    assert_eq!(observe()["fixture_calls"], 1);
    let h = crate::open(root.path()).unwrap();
    let s = Supervisor::offline_fixture(&h).unwrap();
    let at_cut: bool = h.connection().unwrap().query_row(
        "SELECT d.state='dispatching' AND d.receipt IS NULL AND i.receipt IS NOT NULL
         FROM bot_mail_delivery d JOIN engine_intents i ON i.session=d.destination
         AND i.generation=d.generation AND i.op=d.operation WHERE message=?", [ID],
        |r| r.get(0)).unwrap();
    assert!(at_cut);
    let attempt = s.attach(&a.session).unwrap();
    let actor = ipc::owner(&a.bot);
    let operation = format!("mail-{ID}");
    let call = |call_id: &'static str| CardCall {
        actor:&actor, attempt:&attempt, operation:&operation, call_id,
    };
    let invoke = |id, input: Value| s.orchestration(&call(id), &Request::parse(&input).unwrap());
    assert!(s.with_card_turn(&call("owner"), |_| Ok(())).is_err());
    let inbox = json!({"action":"inbox"});
    let reply = json!({"action":"reply","id":ID,"body":"Yes"});
    for request in [
        json!({"action":"item.list"}),
        json!({"action":"send","type":"question","to":"bot:Atlas","subject":"Another question"}),
        json!({"action":"reply","id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","body":"No"}),
    ] {
        assert_eq!(invoke("forbidden",request).unwrap_err().code,"access_denied");
    }
    // Even a real signed admission grants no tools on the default path.
    assert!(invoke("read",inbox.clone()).is_err());
    assert!(invoke("check",json!({"action":"check"})).is_err());
    assert!(invoke("reply",reply.clone()).is_err());
    let opted_in = Supervisor::openai_mail(&h,OpenAi::loopback("gpt-5.4",1).unwrap(),ID).unwrap();
    assert_eq!(deliver_with(&opted_in,&a.bot,&a.session,ID,Path::new("/missing"))
        .unwrap_err().code,"operation_conflict");
    let db = h.connection().unwrap();
    let body: String = db.query_row("SELECT body FROM bot_chat_messages WHERE id=?",
        [&operation], |r| r.get(0)).unwrap();
    db.execute("UPDATE bot_chat_messages SET body=json_set(body,'$.sender','owner','$.mail',json('false'))
        WHERE id=?", [&operation]).unwrap();
    assert!(s.with_card_turn(&call("owner"), |_| Ok(())).is_err());
    assert!(invoke("read",inbox.clone()).is_err());
    db.execute("UPDATE bot_chat_messages SET body=? WHERE id=?",params![body,operation]).unwrap();
    drop(db);
    let deliver = || deliver_with(&s,&a.bot,&a.session,ID,&runner);
    h.set_team_blocked(true).unwrap();
    assert_eq!(deliver().unwrap_err().code, "bots_disabled");
    assert!(invoke("read",inbox).is_err());
    h.set_team_blocked(false).unwrap();
    let recovered = deliver().unwrap();
    assert_eq!(recovered["delivery"], "settled");
    assert_eq!(recovered["reply"], "done");
    assert!(invoke("reply",reply).is_err());
    assert_eq!(deliver().unwrap(), recovered);
    assert_eq!(observe()["events"].as_array().unwrap().len(), 3);
    assert_eq!(observe()["fixture_calls"], 1);
    h.set_team_blocked(true).unwrap();
    assert_eq!(deliver().unwrap_err().code, "bots_disabled");
    h.set_team_blocked(false).unwrap();
    h.connection().unwrap().execute("UPDATE bot_mail SET body='Different' WHERE id=?", [ID]).unwrap();
    assert_eq!(deliver().unwrap_err().code, "operation_conflict");
    assert_eq!(observe()["fixture_calls"], 1);
}

#[test]
#[ignore = "requires the matched native runner and isolated OpenAI loopback"]
fn signed_mail_callback_is_scoped_and_a_lost_answer_does_not_repeat_the_reply() {
    use std::{io::{BufRead, BufReader, Read, Write}, net::TcpListener};
    let runner = matched_runner::runner();
    let (_root,h,a) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for output in [
            json!({"type":"function_call","call_id":"read","name":"bot_mail_inbox","arguments":"{}"}),
            json!({"type":"function_call","call_id":"check","name":"bot_mail_check","arguments":"{}"}),
            json!({"type":"function_call","call_id":"answer","name":"bot_mail_reply",
                "arguments":json!({"body":"Yes"}).to_string()}),
            json!({"type":"message","content":[{"type":"output_text","text":"done"}]}),
        ] {
            let (mut socket,_) = listener.accept().unwrap();
            let mut input = BufReader::new(&socket);
            let size = input.by_ref().lines().map(|line| line.unwrap())
                .take_while(|line| !line.is_empty()).filter_map(|line| {
                    line.to_ascii_lowercase().strip_prefix("content-length: ")?.parse::<usize>().ok()
                }).last().unwrap();
            let mut bytes = vec![0;size];
            input.read_exact(&mut bytes).unwrap();
            requests.push(serde_json::from_slice::<Value>(&bytes).unwrap());
            let done = json!({"type":"response.completed","response":{"status":"completed","output":[output]}});
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {done}\n\n").unwrap();
        }
        requests
    });
    let client = OpenAi::loopback("gpt-5.4",port).unwrap();
    let s = Supervisor::openai_mail(&h,client.clone(),ID).unwrap();
    DROP_FIRST_REPLY.set(true);
    let result = deliver_with(&s,&a.bot,&a.session,ID,&runner).unwrap();
    assert!(!DROP_FIRST_REPLY.get());
    assert_eq!(result["delivery"],"settled");
    assert_eq!(result["reply"],"done");
    let requests = server.join().unwrap();
    let names: Vec<_> = requests[0]["tools"].as_array().unwrap().iter()
        .map(|tool| tool["name"].as_str().unwrap()).collect();
    assert_eq!(names,["bot_mail_inbox","bot_mail_check","bot_mail_reply"]);
    for (index,id,needle) in [(1,"read","Include refunds?"),(2,"check","messages"),(3,"answer","pending")] {
        let output = requests[index]["input"].as_array().unwrap().iter()
            .find(|row| row["type"]=="function_call_output" && row["call_id"]==id).unwrap();
        assert!(output["output"].to_string().contains(needle));
    }
    assert_eq!(deliver_with(&s,&a.bot,&a.session,ID,&runner).unwrap(),result);
    let plain = Supervisor::openai(&h,client).unwrap();
    assert_eq!(deliver_with(&plain,&a.bot,&a.session,ID,&runner).unwrap_err().code,"operation_conflict");
    let count: i64 = h.connection().unwrap().query_row(
        "SELECT count(*) FROM bot_mail WHERE root=? AND kind='reply' AND sender=? AND origin=?",
        params![ID,a.bot,a.session], |r| r.get(0)).unwrap();
    assert_eq!(count,1);
}

thread_local! {
    pub(super) static DROP_FIRST_REPLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// Called only at the loopback cut, while the actual runner is still awaiting
// its answer and the message's signed admission and live claim both exist.
pub(super) fn inspect_live_reply(s: &Supervisor, call: &CardCall<'_>) {
    assert!(s.with_card_turn(call, |_| Ok(())).is_err());
    for input in [
        json!({"action":"item.list"}),
        json!({"action":"send","type":"question","subject":"Other","to":"bot:Atlas"}),
        json!({"action":"reply","id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","body":"Yes"}),
    ] {
        assert_eq!(s.orchestration(call,&Request::parse(&input).unwrap()).unwrap_err().code,
            "access_denied");
    }
    let changed = Request::parse(&json!({"action":"reply","id":ID,"body":"No"})).unwrap();
    assert_eq!(s.orchestration(call,&changed).unwrap_err().code,"operation_conflict");
    let plain = Supervisor::openai(&s.host,OpenAi::loopback("gpt-5.4",1).unwrap()).unwrap();
    let read = Request::parse(&json!({"action":"inbox"})).unwrap();
    assert_eq!(plain.orchestration(call,&read).unwrap_err().code,"access_denied");
}

#[test]
#[ignore = "requires the matched native runner and isolated OpenAI loopback"]
fn signed_board_turn_reads_only_its_assignment_and_replays_one_comment() {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
    };
    let runner = matched_runner::runner();
    let (_root, h, a) = fixture();
    let item = "11111111111111111111111111111111";
    let foreign = "22222222222222222222222222222222";
    let op = "33333333333333333333333333333333";
    let other = h
        .roster(&Audience::Owner)
        .unwrap()
        .into_iter()
        .find(|(bot, _)| bot != &a.bot)
        .unwrap()
        .0;
    let other_chat = h
        .chats(&other, Audience::Owner)
        .home(crate::session_adapter::EXECUTOR)
        .unwrap()
        .id;
    let add = |bot: &str, session: &str, id: &str, title: &str| {
        h.owner_orchestration(
            bot,
            session,
            id,
            &Request::parse(&json!({"action":"item.add","text":title})).unwrap(),
        )
        .unwrap()
    };
    let tickets = [
        h.assign_board_item(&a.bot, &a.session, item, "Backend evidence")
            .unwrap(),
        h.assign_board_item(&other, &other_chat, foreign, "Documentation evidence")
            .unwrap(),
    ];
    assert_eq!(tickets[0].receipt()["itemId"], item);
    assert_eq!(tickets[1].receipt()["itemId"], foreign);
    let mut completed = Vec::new();
    let b = Actor {
        bot: other,
        session: other_chat,
        owner: false,
    };
    assert_ne!(a.bot, b.bot);
    assert_ne!(a.session, b.session);
    let assignments = [
        (
            &a,
            item,
            foreign,
            op,
            "44444444444444444444444444444444",
            "Backend evidence",
            "Documentation evidence",
            "Retries stop at 3",
        ),
        (
            &b,
            foreign,
            item,
            "55555555555555555555555555555555",
            "66666666666666666666666666666666",
            "Documentation evidence",
            "Backend evidence",
            "Guide lists 5 retries",
        ),
    ];
    // Both assignments exist before either actor attempts a foreign read.
    for (&(a, item, foreign, op, second, title, hidden, finding), ticket) in
        assignments.iter().zip(&tickets)
    {
        let actor = ipc::owner(&a.bot);
        add(&a.bot, &a.session, second, "Different assignment");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let call = |id, name, args: Value| {
                json!({"type":"function_call","call_id":id,
            "name":name,"arguments":args.to_string()})
            };
            let mut requests = Vec::new();
            for output in [
                call("own", "bot_item_show", json!({"itemId":item})),
                call("other", "bot_item_show", json!({"itemId":foreign})),
                call(
                    "post",
                    "bot_item_comment",
                    json!({"itemId":item,"expectedVersion":0,"text":finding}),
                ),
                call(
                    "finish",
                    "bot_item_done",
                    json!({"itemId":item,"expectedVersion":1,"text":"Complete"}),
                ),
                json!({"type":"message","content":[{"type":"output_text","text":"done"}]}),
            ] {
                listener.set_nonblocking(true).unwrap();
                let deadline = Instant::now() + Duration::from_secs(15);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(10))
                        }
                        Err(e) => panic!("board test accept: {e}"),
                    }
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut input = BufReader::new(&socket);
                let size = input
                    .by_ref()
                    .lines()
                    .map(|line| line.unwrap())
                    .take_while(|line| !line.is_empty())
                    .filter_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")?
                            .parse::<usize>()
                            .ok()
                    })
                    .last()
                    .unwrap();
                let mut bytes = vec![0; size];
                input.read_exact(&mut bytes).unwrap();
                requests.push(serde_json::from_slice::<Value>(&bytes).unwrap());
                let done = json!({"type":"response.completed","response":{"status":"completed","output":[output]}});
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {done}\n\n").unwrap();
            }
            requests
        });
        let s = Supervisor::openai(&h, OpenAi::loopback("gpt-5.4", port).unwrap()).unwrap();
        let (attempt, child) = s.launch_chat(&runner, &actor, &a.session).unwrap();
        let _runner = Runner(child);
        assert!(s.poll_board(&attempt).is_err());
        let evidence = if item == "11111111111111111111111111111111" {
            "Backend config MAX_RETRIES=3"
        } else {
            "Guide section Recovery promises five retries"
        };
        let task = format!(
            "{evidence}. Inspect your item, confirm item {foreign} is unavailable, post one finding to your own item and close it."
        );
        let refused = "77777777777777777777777777777777";
        let reject = Supervisor::openai(&h, OpenAi::loopback("gpt-5.4", port).unwrap()).unwrap();
        assert!(
            reject
                .submit_with(&attempt, ticket, refused, &task, |_, _| Err(fault(
                    "access_denied"
                )))
                .is_err()
        );
        let cards = h
            .chats(&a.bot, Audience::Owner)
            .messages(&a.session)
            .unwrap();
        assert!(
            cards
                .iter()
                .any(|m| m.id == refused && m.state == "terminal")
        );
        let mut turn = if item == "11111111111111111111111111111111" {
            s.submit_with(&attempt, ticket, op, &task, |supervisor, req| {
                supervisor.admit(&attempt, &actor, req)?;
                Err(fault("recovery_required"))
            })
            .unwrap()
        } else {
            crate::recovery_cuts::HOLD_INTENT.set(true);
            let mut pending = s.submit_board_assignment(&attempt, ticket, op, &task).unwrap();
            assert!(pending.advance(&attempt).is_err());
            pending.resume_unsent(&attempt).unwrap();
            pending
        };
        assert!(turn.resume_unsent(&attempt).is_err());
        let s = &turn.supervisor;
        let wrong = Supervisor::openai(&h, OpenAi::loopback("gpt-5.4", port).unwrap())
            .unwrap()
            .with_board_item(&attempt, &a.bot, op, second)
            .unwrap();
        let other_call = CardCall {
            actor: &actor,
            attempt: &attempt,
            operation: op,
            call_id: "own",
        };
        let changed = Request::parse(&json!({"action":"item.show","itemId":second})).unwrap();
        for bound in [&wrong, s] {
            assert_eq!(
                bound.orchestration(&other_call, &changed).unwrap_err().code,
                "access_denied"
            );
        }
        let mail = Request::parse(&json!({"action":"inbox"})).unwrap();
        assert_eq!(
            s.orchestration(&other_call, &mail).unwrap_err().code,
            "access_denied"
        );
        let deadline = Instant::now() + Duration::from_secs(25);
        super::super::board_turn::DROP_COMMENT.set(true);
        let result = loop {
            assert!(Instant::now() < deadline);
            if let Some(result) = turn.advance(&attempt).unwrap() {
                break result;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(result.admission()["status"], "accepted");
        assert_eq!(result.admission()["operation_id"], op);
        assert!(turn.advance(&attempt).is_err());
        let raw = turn.supervisor.settlement(&attempt, op).unwrap().unwrap();
        assert_eq!(
            result.settlement_sha256(),
            super::super::sha256(raw.as_bytes())
        );
        let mut ids = Vec::new();
        for observation in result.observations() {
            if observation.call_id == "other" {
                assert_eq!(observation.item_id, foreign);
                assert_eq!(observation.error, Some("item_missing"));
            } else {
                assert_eq!(observation.item_id, item);
                assert_eq!(observation.error, None);
            }
            ids.push(observation.call_id.as_str());
        }
        assert!(!super::super::board_turn::DROP_COMMENT.get());
        assert_eq!(ids, ["own", "other", "post", "finish"]);
        completed.push(result);
        let requests = server.join().unwrap();
        assert!(requests[0]["input"].to_string().contains(evidence));
        assert_eq!(requests[0]["tools"].as_array().unwrap().len(), 3);
        for (idx, id, expected) in [(1, "own", title), (2, "other", "item_missing")] {
            assert!(requests[idx]["input"].as_array().unwrap().iter().any(|v| {
                v["type"] == "function_call_output"
                    && v["call_id"] == id
                    && v["output"]
                        .as_str()
                        .is_some_and(|text| text.contains(expected))
            }));
        }
        assert!(!requests.iter().any(|r| r.to_string().contains(hidden)));
    }
    // Collect after both turns. Each lookup is scoped to its own bot.
    let mut findings = Vec::new();
    for &(a, item, _, op, _, title, _, finding) in &assignments {
        let shown = h
            .owner_orchestration(
                &a.bot,
                &a.session,
                op,
                &Request::parse(&json!({"action":"item.show","itemId":item})).unwrap(),
            )
            .unwrap();
        assert_eq!(shown["botId"], a.bot);
        assert_eq!(shown["itemId"], item);
        assert_eq!(shown["title"], title);
        assert_eq!(shown["version"], 2);
        assert_eq!(shown["status"], "done");
        assert_eq!(shown["history"].as_array().unwrap().len(), 2);
        assert_eq!(shown["history"][0]["text"], finding);
        assert_eq!(shown["history"][0]["version"], 1);
        assert_eq!(shown["history"][1]["version"], 2);
        assert_eq!(shown["history"][1]["text"], "Complete");
        findings.push(shown["history"][0]["text"].as_str().unwrap().to_owned());
        assert!(
            shown["history"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["owner"] == false)
        );
    }
    assert_eq!(findings, ["Retries stop at 3", "Guide lists 5 retries"]);
    assert!(
        h.collect_board_findings(&tickets, [&completed[0], &completed[0]])
            .is_err()
    );
    assert!(
        h.collect_board_findings(&tickets, [&completed[1], &completed[0]])
            .is_err()
    );
    let answer = h
        .collect_board_findings(&tickets, [&completed[0], &completed[1]])
        .unwrap();
    assert_eq!(
        answer,
        "Backend evidence: Retries stop at 3\nDocumentation evidence: Guide lists 5 retries"
    );
}
