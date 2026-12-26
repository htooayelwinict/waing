//! Tool-level controls compared with the Python process service.
#![cfg(unix)]
use serde_json::json;
use std::{path::Path, sync::atomic::AtomicBool};
use waing_host::processes::{State, managed::Service};
const ID: &str = "proc_0123456789abcdef0123456789abcdef";
static RUN: AtomicBool = AtomicBool::new(false);

fn session() -> (tempfile::TempDir, Service) {
    let dir = tempfile::tempdir().unwrap();
    let svc = Service::new(dir.path(), Path::new("/bin/bash")).unwrap();
    (dir, svc)
}

#[test]
fn reference_handoff_and_wait_replay_the_complete_result() {
    let (_dir, svc) = session();
    let s=svc.launch("app",ID,&json!({"command":"read line; printf 'got %s' \"$line\"","stdin":"open","yield_time_ms":0}),&RUN).unwrap();
    assert_eq!((s.state, s.next), (State::Detached, 0));
    assert_eq!(svc.list("app").unwrap()[0].0, ID);
    assert!(svc.list("another").unwrap().is_empty());
    assert_eq!(svc.completed_output("app", ID), None);
    let write = json!({"action":"write","session_id":ID,"input":"snow"});
    assert!(svc.control("another", &write, &RUN).is_err());
    let written = svc.control("app", &write, &RUN).unwrap();
    let result = svc
        .control(
            "app",
            &json!({"action":"wait","session_id":ID,"cursor":written.next}),
            &RUN,
        )
        .unwrap();
    assert_eq!(
        (
            result.state,
            result.output.as_str(),
            result.next,
            result.size
        ),
        (State::Exited(0), "got snow", 8, 8)
    );
    assert_eq!(svc.completed_output("another", ID), None);
    assert_eq!(svc.completed_output("app", ID).as_deref(), Some("got snow"));
    let recovered = svc
        .control(
            "app",
            &json!({"action":"poll","session_id":ID,"cursor":1234}),
            &RUN,
        )
        .unwrap();
    assert_eq!(recovered.recovered, Some(1234));
    assert_eq!(recovered.output, "got snow");
    assert!(svc.list("app").unwrap().is_empty());
}

#[test]
fn detached_job_observes_its_deadline_between_calls() {
    let (_dir, svc) = session();
    svc.launch(
        "app",
        ID,
        &json!({"command":"sleep 20","timeout":0.15,"yield_time_ms":0}),
        &RUN,
    )
    .unwrap();
    let wait = json!({"action":"wait","session_id":ID,"cursor":0});
    assert!(svc.control("app", &wait, &AtomicBool::new(true)).is_err());
    std::thread::sleep(std::time::Duration::from_millis(400));
    let result = svc.control("app", &wait, &RUN).unwrap();
    assert_eq!(result.state, State::TimedOut);
}

#[test]
fn foreground_pipe_gets_eof_and_detached_pty_can_resize_but_refuses_eof() {
    let (_dir, svc) = session();
    let s = svc
        .launch(
            "app",
            ID,
            &json!({"command":"read line || printf EOF"}),
            &RUN,
        )
        .unwrap();
    assert_eq!((s.state, s.output.as_str()), (State::Exited(0), "EOF"));
    let id = "proc_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    svc.launch(
        "app",
        id,
        &json!({"command":"read line; stty size","tty":true,"yield_time_ms":0}),
        &RUN,
    )
    .unwrap();
    svc.control(
        "app",
        &json!({"action":"resize","session_id":id,"rows":33,"cols":72}),
        &RUN,
    )
    .unwrap();
    let mut write = json!({"action":"write_raw","session_id":id,"input":"line\n","eof":true});
    assert!(svc.control("app", &write, &RUN).is_err());
    write["eof"] = json!(false);
    svc.control("app", &write, &RUN).unwrap();
    let result = svc
        .control(
            "app",
            &json!({"action":"wait","session_id":id,"cursor":0,"wait_time_ms":3000}),
            &RUN,
        )
        .unwrap();
    assert_eq!(result.state, State::Exited(0));
    assert!(result.output.contains("33 72"), "{result:?}");
}

#[test]
fn detached_capacity_and_stop_are_owner_scoped() {
    let (_dir, svc) = session();
    let args = json!({"command":"read x","stdin":"open","yield_time_ms":0});
    let key = |n| format!("proc_{n:032x}");
    for n in 0..4 {
        let s = svc.launch("app", &key(n), &args, &RUN).unwrap();
        assert_eq!(s.state, State::Detached);
    }
    assert!(svc.launch("app", &key(4), &args, &RUN).is_err());
    assert_eq!(svc.list("app").unwrap().len(), 4);
    let terminate = json!({"action":"terminate","session_id":key(0)});
    assert!(svc.control("other", &terminate, &RUN).is_err());
    svc.control("app", &terminate, &RUN).unwrap();
    for n in 0..4 {
        if n != 0 {
            svc.control("app", &json!({"action":"kill","session_id":key(n)}), &RUN)
                .unwrap();
        }
        let s = svc
            .control(
                "app",
                &json!({"action":"wait","session_id":key(n),"cursor":0,"wait_time_ms":4000}),
                &RUN,
            )
            .unwrap();
        assert_eq!(s.state, State::Terminated);
    }
    assert!(svc.list("app").unwrap().is_empty());
}

#[test]
fn foreground_limit_is_display_only_and_poll_uses_utf8_byte_offsets() {
    let (_dir, svc) = session();
    let s = svc
        .launch(
            "app",
            ID,
            &json!({"command":"printf '雪'; printf '%060000d' 0"}),
            &RUN,
        )
        .unwrap();
    assert_eq!(
        (s.state, s.size, s.next, s.output.len()),
        (State::Exited(0), 60003, 60003, 51200)
    );
    let page = svc
        .control(
            "app",
            &json!({"action":"poll","session_id":ID,"cursor":0,"max_bytes":1024}),
            &RUN,
        )
        .unwrap();
    assert!(page.output.starts_with('雪'));
    assert_eq!(page.next, 1024);
}

#[test]
fn a_known_broken_pipe_is_not_a_successful_write() {
    let (_dir, svc) = session();
    svc.launch(
        "app",
        ID,
        &json!({"command":"exec 0<&-; printf ready; sleep 3","stdin":"open","yield_time_ms":0}),
        &RUN,
    )
    .unwrap();
    let ready = svc
        .control(
            "app",
            &json!({"action":"poll","session_id":ID,"cursor":0,"yield_time_ms":1500}),
            &RUN,
        )
        .unwrap();
    assert_eq!(ready.output, "ready");
    let sent = svc.control(
        "app",
        &json!({"action":"write","session_id":ID,"input":"test","yield_time_ms":100}),
        &RUN,
    );
    assert!(sent.unwrap_err().contains("stdin write failed"));
}

#[test]
fn reference_tail_preserves_exactly_two_thousand_terminated_lines() {
    let (_dir, svc) = session();
    let result = svc
        .launch(
            "app",
            ID,
            &json!({"command":"printf 'x\\n%.0s' {1..2000}"}),
            &RUN,
        )
        .unwrap();
    assert_eq!(result.size, 4000);
    assert_eq!(result.output.len(), 4000);
    assert_eq!(result.output, "x\n".repeat(2000));
}

#[test]
fn reference_tail_discards_a_partial_first_line_at_the_byte_boundary() {
    let (_dir, svc) = session();
    let result = svc
        .launch(
            "app",
            ID,
            &json!({"command":"printf '%051199d\\nlast\\n' 0"}),
            &RUN,
        )
        .unwrap();
    assert_eq!(result.size, 51205);
    assert_eq!(result.output.len(), 4);
    assert_eq!(result.output, "last");
}
