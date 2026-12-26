//! The six subagent tools as a parent model calls them, with simulated child
//! sessions. Wording is the Python reference's (`session_subagents.py`,
//! `subagent_trace.py`, `subagents.py`).
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use waing_host::{
    delegation::tools::{Backend, BackendError, CHILD_TOOLS, Entry, Finished, Job, NAMES, Role, Subagents, definitions},
    r#loop::ToolResult,
};

fn parent() -> Vec<(String, Vec<String>)> {
    [
        ("read", vec!["read"]),
        ("bash", vec!["execute", "network"]),
        ("spawn_subagent", vec!["read"]),
        ("wait_subagent", vec!["read"]),
        ("noop", vec![]),
    ]
    .into_iter()
    .map(|(name, effects)| {
        (
            name.to_owned(),
            effects.into_iter().map(String::from).collect(),
        )
    })
    .collect()
}

fn backend(
    run: impl Fn(&Job, &(dyn Fn() -> bool + Sync + 'static)) -> Result<Finished, BackendError> + Send + Sync + 'static,
) -> Arc<dyn Backend> {
    Arc::new(run)
}

fn answers(text: &'static str) -> Arc<dyn Backend> {
    backend(move |_, _| {
        Ok(Finished {
            text: text.into(),
            trace: vec![],
        })
    })
}

/// A child that runs until told to stop or until the test releases it.
///
/// The last counter is the number of child sessions that began. A child
/// cancelled before its session begins never runs, as in the reference, so a
/// test that expects a child to see a stop waits for it to begin first.
type Held = (
    Arc<dyn Backend>,
    mpsc::Sender<()>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
);
fn held() -> Held {
    let (release, released) = mpsc::channel::<()>();
    let released = Mutex::new(released);
    let stopped = Arc::new(AtomicUsize::new(0));
    let seen = stopped.clone();
    let begun = Arc::new(AtomicUsize::new(0));
    let entered = begun.clone();
    let run = backend(move |_, stop| {
        entered.fetch_add(1, Ordering::SeqCst);
        loop {
            if stop() {
                seen.fetch_add(1, Ordering::SeqCst);
                return Ok(Finished {
                    text: "stopped late".into(),
                    trace: vec![],
                });
            }
            if released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_millis(5))
                .is_ok()
            {
                return Ok(Finished {
                    text: "held answer".into(),
                    trace: vec![],
                });
            }
        }
    });
    (run, release, stopped, begun)
}

fn call(tools: &Subagents, run: &Arc<dyn Backend>, name: &str, arguments: Value) -> ToolResult {
    tools.execute(
        &json!({"name": name, "arguments": arguments}),
        run,
        &AtomicBool::new(false),
    )
}

fn text(result: ToolResult) -> String {
    match result {
        ToolResult::Success { text, terminate } | ToolResult::Detailed { text, terminate, .. } => {
            assert!(!terminate);
            text
        }
        ToolResult::Error(why) => panic!("tool error: {why}"),
        ToolResult::Content { content, .. } => panic!("tool sent blocks: {content:?}"),
    }
}

fn error(result: ToolResult) -> String {
    match result {
        ToolResult::Error(why) => why,
        ToolResult::Success { text, .. } | ToolResult::Detailed { text, .. } => panic!("tool answered: {text}"),
        ToolResult::Content { content, .. } => panic!("tool sent blocks: {content:?}"),
    }
}

fn spawn(tools: &Subagents, run: &Arc<dyn Backend>, goal: &str, wait: bool) -> String {
    text(call(
        tools,
        run,
        "spawn_subagent",
        json!({"role": "reviewer", "goal": goal, "wait": wait}),
    ))
}

fn until(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_disabled_parent_starts_no_child() {
    let ran = Arc::new(AtomicUsize::new(0));
    let seen = ran.clone();
    let run = backend(move |_, _| {
        seen.fetch_add(1, Ordering::SeqCst);
        Ok(Finished::default())
    });
    let tools = Subagents::new(false, parent());
    let refused = call(
        &tools,
        &run,
        "spawn_subagent",
        json!({"role": "reviewer", "goal": "look"}),
    );
    assert_eq!(error(refused), "Subagents are disabled for this turn");
    assert_eq!(
        text(call(&tools, &run, "list_subagents", json!({}))),
        "No subagents have been spawned in this session."
    );
    assert_eq!((ran.load(Ordering::SeqCst), tools.active()), (0, 0));
}

#[test]
fn bad_arguments_are_refused_in_the_reference_words() {
    let run = answers("unused");
    let tools = Subagents::new(true, parent());
    for (name, arguments, expected) in [
        ("spawn_subagent", json!([]), "tool arguments must be an object"),
        ("spawn_subagent", json!({"goal": "g"}), "role is required"),
        ("spawn_subagent", json!({"role": " ", "goal": "g"}), "role is required"),
        ("spawn_subagent", json!({"role": "r"}), "goal is required"),
        (
            "spawn_subagent",
            json!({"role": "r", "goal": "g", "zeta": 1, "alpha": 2}),
            "Unsupported argument(s): alpha, zeta",
        ),
        (
            "spawn_subagent",
            json!({"role": "r", "goal": "g", "wait": "yes"}),
            "wait must be a boolean",
        ),
        (
            "spawn_subagent",
            json!({"role": "r", "goal": "g", "timeoutSeconds": 1.5}),
            "timeoutSeconds must be a positive integer",
        ),
        (
            "spawn_subagent",
            json!({"role": "r", "goal": "g", "timeoutSeconds": true}),
            "timeoutSeconds must be a positive integer",
        ),
        (
            "spawn_subagent",
            json!({"role": "r", "goal": "g", "timeoutSeconds": 0}),
            "timeoutSeconds must be positive",
        ),
        (
            "spawn_subagent",
            json!({"role": "r", "goal": "g", "timeoutSeconds": 301}),
            "timeoutSeconds must be <= 300",
        ),
        (
            "spawn_subagent",
            json!({"role": "r", "goal": "g", "backend": "codex"}),
            "No subagent backend registered for 'codex'",
        ),
        (
            "spawn_subagent",
            json!({"role": "bad/role", "goal": "g"}),
            "Unsupported subagent role: bad/role",
        ),
        ("wait_subagent", json!({}), "taskId is required"),
        (
            "wait_subagent",
            json!({"taskId": "a b"}),
            "Unsupported subagent task id: a b",
        ),
        (
            "wait_subagent",
            json!({"taskId": "t", "timeoutSeconds": "1"}),
            "timeoutSeconds must be a number",
        ),
        (
            "wait_subagent",
            json!({"taskId": "t", "timeoutSeconds": -1}),
            "timeout must be non-negative and finite",
        ),
        ("wait_subagent", json!({"taskId": "t"}), "'Unknown subagent task: t'"),
        ("cancel_subagent", json!({"taskId": "t"}), "'Unknown subagent task: t'"),
        (
            "spawn_subagent",
            json!({"role": "r", "goal": "g", "backend": "foo bar"}),
            "Unsupported subagent backend: foo bar",
        ),
        (
            "spawn_subagent",
            json!({"role": "r", "goal": "g", "backend": 5}),
            "No subagent backend registered for '5'",
        ),
        (
            "spawn_subagent",
            json!({"role": "-_-", "goal": "g"}),
            "Subagent role is required",
        ),
        (
            "spawn_subagent",
            json!({"role": "bad role/x", "goal": "g"}),
            "Unsupported subagent role: bad-role/x",
        ),
        (
            "cancel_subagent",
            json!({"taskId": "t", "reason": 3}),
            "reason must be a string",
        ),
        (
            "expand_subagent_result",
            json!({"taskId": "t", "section": "secrets"}),
            "Unsupported subagent expansion section: secrets",
        ),
        (
            "expand_subagent_result",
            json!({"taskId": "t", "budget": "huge"}),
            "Unsupported subagent expansion budget: huge",
        ),
        (
            "expand_subagent_result",
            json!({"taskId": "t", "offset": -1}),
            "offset must be a non-negative integer",
        ),
        (
            "expand_subagent_result",
            json!({"taskId": "t", "extra": 1}),
            "Unsupported argument(s): extra",
        ),
    ] {
        let shown = format!("{name} {arguments}");
        let checked = Subagents::check(&json!({"name": name, "arguments": arguments}));
        let refused = error(call(&tools, &run, name, arguments));
        assert_eq!(refused, expected, "{shown}");
        // An unknown task or backend is only found by the session.
        if !["'Unknown", "No subagent backend"]
            .iter()
            .any(|start| expected.starts_with(start))
        {
            assert_eq!(checked, Err(expected.to_owned()), "{shown}");
        }
    }
    assert_eq!(tools.active(), 0);
    assert_eq!(
        text(call(&tools, &run, "get_subagent_result", json!({"taskId": "t"}))),
        "No result is available for subagent t."
    );
}

#[test]
fn a_waited_child_answers_within_the_call_with_narrowed_tools() {
    let jobs = Arc::new(Mutex::new(Vec::new()));
    let seen = jobs.clone();
    let run = backend(move |job, _| {
        seen.lock().unwrap().push((
            job.id.clone(),
            job.role.clone(),
            job.goal.clone(),
            job.context.clone(),
            job.tools.clone(),
            job.seconds,
        ));
        Ok(Finished {
            text: "  Found two issues.  ".into(),
            trace: vec![],
        })
    });
    let tools = Subagents::new(true, parent());
    let answer = text(call(
        &tools,
        &run,
        "spawn_subagent",
        json!({"role": " code  reviewer_two ", "goal": " Review src ", "contextPack": "ctx", "timeoutSeconds": 20}),
    ));
    assert_eq!(
        answer,
        "Subagent subagent-1\nrole: code-reviewer-two\nbackend: internal\nstatus: completed\nsummary: Found two issues."
    );
    // The child gets the parent's effectful tools, never the subagent tools.
    assert_eq!(
        *jobs.lock().unwrap(),
        [(
            "subagent-1".to_owned(),
            "code-reviewer-two".to_owned(),
            "Review src".to_owned(),
            "ctx".to_owned(),
            vec!["read".to_owned(), "bash".to_owned()],
            20
        )]
    );
    until("the slot is free", || tools.active() == 0);
    assert_eq!(
        text(call(&tools, &run, "list_subagents", json!({}))),
        "Subagents:\n- subagent-1 [internal] code-reviewer-two: completed - Review src"
    );
    assert_eq!(
        text(call(&tools, &run, "get_subagent_result", json!({"task_id": "subagent-1"}))),
        answer
    );
}

#[test]
fn a_background_child_is_observed_without_being_cancelled() {
    let (run, release, stopped, _begun) = held();
    let tools = Subagents::new(true, parent());
    assert_eq!(
        spawn(&tools, &run, "look around", false),
        "Spawned subagent subagent-1\nrole: reviewer\nstatus: queued\nsummary: waiting for result"
    );
    assert_eq!(
        text(call(&tools, &run, "list_subagents", json!({}))),
        "Subagents:\n- subagent-1 [internal] reviewer: running - look around"
    );
    assert_eq!(
        text(call(&tools, &run, "get_subagent_result", json!({"taskId": "subagent-1"}))),
        "No result is available for subagent subagent-1."
    );
    assert_eq!(
        text(call(&tools, &run, "expand_subagent_result", json!({"taskId": "subagent-1"}))),
        "No result is available for subagent subagent-1."
    );
    let waiting = Instant::now();
    assert_eq!(
        text(call(
            &tools,
            &run,
            "wait_subagent",
            json!({"taskId": "subagent-1", "timeoutSeconds": 0.05})
        )),
        "Subagent subagent-1\nstatus: running\nterminal: false\nsummary: still running"
    );
    assert!(waiting.elapsed() < Duration::from_secs(5));
    assert_eq!((stopped.load(Ordering::SeqCst), tools.active()), (0, 1));
    release.send(()).unwrap();
    assert_eq!(
        text(call(&tools, &run, "wait_subagent", json!({"taskId": "subagent-1"}))),
        "Subagent subagent-1\nrole: reviewer\nbackend: internal\nstatus: completed\nsummary: held answer"
    );
    assert_eq!(stopped.load(Ordering::SeqCst), 0);
}

#[test]
fn a_turn_starts_three_different_children_at_most() {
    let run = answers("done");
    let tools = Subagents::new(true, parent());
    spawn(&tools, &run, "first goal", true);
    assert_eq!(
        text(call(
            &tools,
            &run,
            "spawn_subagent",
            json!({"role": "Reviewer", "goal": "  FIRST   goal "})
        )),
        "Subagent spawn blocked: this same role and goal already ran in this turn. Use the existing child result, summarize the blocker, or ask the user before retrying."
    );
    spawn(&tools, &run, "second goal", true);
    spawn(&tools, &run, "third goal", true);
    assert_eq!(
        spawn(&tools, &run, "fourth goal", true),
        "Subagent spawn blocked: already spawned 3 subagents in this turn. Summarize the existing child results and ask the user before launching another wave."
    );
    tools.begin_turn(true);
    assert!(spawn(&tools, &run, "first goal", true).starts_with("Subagent subagent-4\n"));
    tools.begin_turn(false);
    assert_eq!(
        error(call(
            &tools,
            &run,
            "spawn_subagent",
            json!({"role": "reviewer", "goal": "fifth goal"})
        )),
        "Subagents are disabled for this turn"
    );
}

#[test]
fn three_running_children_fill_the_parent() {
    let (run, release, _, _begun) = held();
    let tools = Subagents::new(true, parent());
    for goal in ["a", "b", "c"] {
        spawn(&tools, &run, goal, false);
    }
    tools.begin_turn(true);
    assert_eq!(
        error(call(
            &tools,
            &run,
            "spawn_subagent",
            json!({"role": "reviewer", "goal": "d"})
        )),
        "Subagent thread limit reached (3)"
    );
    assert_eq!(tools.active(), 3);
    release.send(()).unwrap();
    until("one slot is free", || tools.active() == 2);
    assert!(spawn(&tools, &run, "d", false).starts_with("Spawned subagent subagent-4\n"));
    for _ in 0..3 {
        release.send(()).unwrap();
    }
    until("all returned", || tools.active() == 0);
}

#[test]
fn a_cancelled_child_is_told_to_stop_and_keeps_its_slot_until_it_does() {
    let (run, _release, stopped, begun) = held();
    let tools = Subagents::new(true, parent());
    spawn(&tools, &run, "long work", false);
    until("the child began", || begun.load(Ordering::SeqCst) == 1);
    let cancelled = "Subagent subagent-1\nrole: reviewer\nbackend: internal\nstatus: cancelled\nsummary: Subagent cancelled.\nerror: No longer needed";
    assert_eq!(
        text(call(
            &tools,
            &run,
            "cancel_subagent",
            json!({"taskId": "subagent-1", "reason": "No longer needed"})
        )),
        cancelled
    );
    until("the child saw the stop", || stopped.load(Ordering::SeqCst) == 1);
    until("the slot is free", || tools.active() == 0);
    // The late answer of a cancelled child never replaces the cancellation.
    assert_eq!(
        text(call(&tools, &run, "wait_subagent", json!({"taskId": "subagent-1"}))),
        cancelled
    );
    assert_eq!(
        text(call(&tools, &run, "cancel_subagent", json!({"taskId": "subagent-1"}))),
        "Cancel skipped: subagent subagent-1 is already cancelled. No cancellation is needed. Use the existing subagent result and do not retry cancel_subagent for this task."
    );
    spawn(&tools, &run, "other work", false);
    assert_eq!(
        text(call(
            &tools,
            &run,
            "cancel_subagent",
            json!({"taskId": "subagent-2", "reason": ""})
        )),
        "Subagent subagent-2\nrole: reviewer\nbackend: internal\nstatus: cancelled\nsummary: Subagent cancelled.\nerror: Cancelled by user."
    );
}

#[test]
fn the_parents_abort_cancels_the_child_it_waits_for() {
    let (run, _release, stopped, begun) = held();
    let tools = Arc::new(Subagents::new(true, parent()));
    let abort = Arc::new(AtomicBool::new(false));
    let waiter = {
        let (tools, run, abort) = (tools.clone(), run.clone(), abort.clone());
        std::thread::spawn(move || {
            tools.execute(
                &json!({"name": "spawn_subagent", "arguments": {"role": "reviewer", "goal": "wait for me"}}),
                &run,
                &abort,
            )
        })
    };
    until("the child began", || begun.load(Ordering::SeqCst) == 1);
    abort.store(true, Ordering::SeqCst);
    assert_eq!(
        text(waiter.join().unwrap()),
        "Subagent subagent-1\nrole: reviewer\nbackend: internal\nstatus: cancelled\nsummary: Subagent cancelled.\nerror: Cancelled by parent abort."
    );
    until("the child saw the stop", || stopped.load(Ordering::SeqCst) == 1);
}

#[test]
fn a_child_past_its_deadline_times_out_and_is_told_to_stop() {
    let (run, _release, stopped, _begun) = held();
    let tools = Subagents::new(true, parent());
    let started = Instant::now();
    assert_eq!(
        text(call(
            &tools,
            &run,
            "spawn_subagent",
            json!({"role": "reviewer", "goal": "never ends", "timeoutSeconds": 1})
        )),
        "Subagent subagent-1\nrole: reviewer\nbackend: internal\nstatus: timeout\nsummary: Subagent timed out.\nerror: Execution deadline reached after 1s"
    );
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(1) && took < Duration::from_secs(2), "{took:?}");
    until("the child saw the stop", || stopped.load(Ordering::SeqCst) == 1);
    until("the slot is free", || tools.active() == 0);
    assert_eq!(
        text(call(
            &tools,
            &run,
            "expand_subagent_result",
            json!({"taskId": "subagent-1", "section": "errors"})
        )),
        "Subagent subagent-1 expansion\nrole: reviewer\nbackend: internal\nstatus: timeout\nsection: errors\noffset: 0\n\nExecution deadline reached after 1s"
    );
}

#[test]
fn a_failing_or_crashing_child_is_a_failed_result_not_a_parent_error() {
    let tools = Subagents::new(true, parent());
    let failing = backend(|_, _| Err(BackendError::Session("model role unavailable: worker".into())));
    assert_eq!(
        spawn(&tools, &failing, "fails", true),
        "Subagent subagent-1\nrole: reviewer\nbackend: internal\nstatus: failed\nsummary: Subagent backend failed: model role unavailable: worker\nerror: Subagent backend failed: model role unavailable: worker"
    );
    let crashing = backend(|_, _| panic!("child crashed"));
    assert_eq!(
        spawn(&tools, &crashing, "crashes", true),
        "Subagent subagent-2\nrole: reviewer\nbackend: internal\nstatus: failed\nsummary: Subagent backend failed: the child session stopped unexpectedly\nerror: Subagent backend failed: the child session stopped unexpectedly"
    );
    until("both slots are free", || tools.active() == 0);
}

#[test]
fn an_oversized_result_is_cut_for_the_parent_and_paged_on_request() {
    let long: String = (0..1500).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
    let body = format!("é{long}");
    let answer = body.clone();
    let run = backend(move |_, _| {
        Ok(Finished {
            text: answer.clone(),
            trace: vec![
                Entry {
                    call_id: "read-1".into(),
                    tool: "read".into(),
                    status: "ok".into(),
                    args: "path=src/lib.rs".into(),
                    result: "x".repeat(200),
                },
                Entry::default(),
            ],
        })
    });
    let tools = Subagents::new(true, parent());
    let shown = spawn(&tools, &run, "write a lot", true);
    let kept: String = body.chars().take(302).collect();
    assert_eq!(
        shown,
        format!(
            "Subagent subagent-1\nrole: reviewer\nbackend: internal\nstatus: completed\nsummary: {kept}\n... [truncated]"
        )
    );
    let head = "Subagent subagent-1 expansion\nrole: reviewer\nbackend: internal\nstatus: completed\n";
    let expand = |arguments: Value| text(call(&tools, &run, "expand_subagent_result", arguments));
    let first: String = body.chars().take(1200).collect();
    assert_eq!(
        expand(json!({"taskId": "subagent-1", "budget": "SHORT"})),
        format!(
            "{head}section: summary\noffset: 0\n\n{first}\n\n... [truncated; call expand_subagent_result with offset=1200]"
        )
    );
    let rest: String = body.chars().skip(1200).collect();
    assert_eq!(
        expand(json!({"taskId": "subagent-1", "section": "final-response", "budget": "short", "offset": 1200})),
        format!("{head}section: final_response\noffset: 1200\n\n{rest}")
    );
    assert_eq!(
        expand(json!({"taskId": "subagent-1", "offset": 5000})),
        format!("{head}section: summary\noffset: 5000\n\n(empty)")
    );
    let cut = format!("{}...", "x".repeat(117));
    assert_eq!(
        expand(json!({"taskId": "subagent-1", "section": "tool_trace"})),
        format!(
            "{head}section: tool_trace\noffset: 0\n\nread ok path=src/lib.rs => {cut}\ntool unknown"
        )
    );
    assert_eq!(
        expand(json!({"taskId": "subagent-1", "section": "files"})),
        format!("{head}section: files\noffset: 0\n\nNo child file or artifact metadata is available.")
    );
    assert_eq!(
        expand(json!({"taskId": "subagent-1", "section": "errors"})),
        format!("{head}section: errors\noffset: 0\n\nNo child errors are available.")
    );
    assert_eq!(
        expand(json!({"taskId": "subagent-1", "section": "output"})),
        format!("{head}section: output\noffset: 0\n\nnull")
    );
    assert_eq!(
        expand(json!({"taskId": "subagent-1", "section": "all", "budget": "long"})),
        format!(
            "{head}section: all\noffset: 0\n\ntaskId: subagent-1\nrole: reviewer\nbackend: internal\nstatus: completed\n\nsummary:\n{body}\n\ntoolTrace:\nread ok path=src/lib.rs => {cut}\ntool unknown"
        )
    );
}

#[test]
fn closing_the_parent_cancels_its_children_and_refuses_new_ones() {
    let (run, _release, stopped, begun) = held();
    let tools = Subagents::new(true, parent());
    spawn(&tools, &run, "left running", false);
    until("the child began", || begun.load(Ordering::SeqCst) == 1);
    tools.shutdown();
    until("the child saw the stop", || stopped.load(Ordering::SeqCst) == 1);
    assert_eq!(
        text(call(&tools, &run, "get_subagent_result", json!({"taskId": "subagent-1"}))),
        "Subagent subagent-1\nrole: reviewer\nbackend: internal\nstatus: cancelled\nsummary: Subagent cancelled.\nerror: Supervisor shutdown."
    );
    assert_eq!(
        error(call(
            &tools,
            &run,
            "spawn_subagent",
            json!({"role": "reviewer", "goal": "too late"})
        )),
        "Subagent supervisor has been shut down"
    );
    let (run, _release, stopped, begun) = held();
    let tools = Subagents::new(true, parent());
    spawn(&tools, &run, "dropped", false);
    until("the child began", || begun.load(Ordering::SeqCst) == 1);
    drop(tools);
    until("a dropped parent stops its child", || {
        stopped.load(Ordering::SeqCst) == 1
    });
}

#[test]
fn the_model_is_offered_the_six_reference_definitions() {
    let offered = definitions();
    let names: Vec<&str> = offered
        .iter()
        .map(|(definition, _, _)| definition["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, NAMES);
    for (definition, snippet, _) in &offered {
        assert_eq!(definition["parameters"]["type"], "object");
        assert_eq!(definition["parameters"]["additionalProperties"], false);
        assert!(!definition["description"].as_str().unwrap().is_empty() && !snippet.is_empty());
    }
    let spawn = &offered[0].0["parameters"];
    assert_eq!(spawn["required"], json!(["role", "goal"]));
    let keys: Vec<&String> = spawn["properties"].as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        ["role", "goal", "backend", "wait", "timeoutSeconds", "contextPack"]
    );
    assert_eq!(offered[0].2.len(), 2);
    assert_eq!(offered[4].2.len(), 3);
}

/// Round 1 review findings 5, 6, 7, 11 and 12.
#[test]
fn empty_and_null_arguments_fall_back_as_in_the_reference() {
    let run = answers("done");
    let tools = Subagents::new(true, parent());
    for (index, arguments) in [
        json!({"role": "r", "goal": "a", "contextPack": null}),
        json!({"role": "r", "goal": "b", "backend": ""}),
        json!({"role": "r", "goal": "c", "backend": null, "timeoutSeconds": null}),
    ]
    .into_iter()
    .enumerate()
    {
        let answer = text(call(&tools, &run, "spawn_subagent", arguments));
        assert_eq!(
            answer,
            format!(
                "Subagent subagent-{}\nrole: r\nbackend: internal\nstatus: completed\nsummary: done",
                index + 1
            )
        );
    }
    assert_eq!(
        text(call(
            &tools,
            &run,
            "expand_subagent_result",
            json!({"taskId": "subagent-1", "section": false, "budget": 0})
        )),
        "Subagent subagent-1 expansion\nrole: r\nbackend: internal\nstatus: completed\nsection: summary\noffset: 0\n\ndone"
    );
    tools.begin_turn(true);
    let (run, _release, _stopped, begun) = held();
    spawn(&tools, &run, "blank reason", false);
    until("the child began", || begun.load(Ordering::SeqCst) == 1);
    call(
        &tools,
        &run,
        "cancel_subagent",
        json!({"taskId": "subagent-4", "reason": "  "}),
    );
    assert_eq!(
        text(call(
            &tools,
            &run,
            "expand_subagent_result",
            json!({"taskId": "subagent-4", "section": "errors"})
        )),
        "Subagent subagent-4 expansion\nrole: reviewer\nbackend: internal\nstatus: cancelled\nsection: errors\noffset: 0\n\nNo child errors are available."
    );
}

/// Round 1 review finding 7: a deadline is seen by every tool, not only a wait.
#[test]
fn an_overdue_child_is_listed_and_closed_as_timed_out() {
    let (run, _release, _stopped, begun) = held();
    let tools = Subagents::new(true, parent());
    text(call(
        &tools,
        &run,
        "spawn_subagent",
        json!({"role": "reviewer", "goal": "slow", "wait": false, "timeoutSeconds": 1}),
    ));
    text(call(
        &tools,
        &run,
        "spawn_subagent",
        json!({"role": "reviewer", "goal": "slower", "wait": false, "timeoutSeconds": 1}),
    ));
    until("both began", || begun.load(Ordering::SeqCst) == 2);
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(
        text(call(&tools, &run, "list_subagents", json!({}))),
        "Subagents:\n- subagent-1 [internal] reviewer: timeout - slow\n- subagent-2 [internal] reviewer: timeout - slower"
    );
    let (run, _release, _stopped, begun) = held();
    let tools = Subagents::new(true, parent());
    text(call(
        &tools,
        &run,
        "spawn_subagent",
        json!({"role": "reviewer", "goal": "slow", "wait": false, "timeoutSeconds": 1}),
    ));
    until("it began", || begun.load(Ordering::SeqCst) == 1);
    std::thread::sleep(Duration::from_millis(1100));
    tools.shutdown();
    assert_eq!(
        text(call(&tools, &run, "get_subagent_result", json!({"taskId": "subagent-1"}))),
        "Subagent subagent-1\nrole: reviewer\nbackend: internal\nstatus: timeout\nsummary: Subagent timed out.\nerror: Execution deadline reached after 1s"
    );
}

/// The parent of a chat: every tool a child may be given in this build.
fn full() -> Vec<(String, Vec<String>)> {
    ["read", "grep", "find", "ls", "bash", "edit", "write"]
        .into_iter()
        .map(|name| (name.to_owned(), vec!["read".to_owned()]))
        .collect()
}

/// Spawn as `role` and give back the tools the child session was handed.
fn tools_of(known: fn(&str) -> Role, role: &str) -> Vec<String> {
    tools_from(full(), known, role)
}

fn tools_from(parent: Vec<(String, Vec<String>)>, known: fn(&str) -> Role, role: &str) -> Vec<String> {
    let seen = Arc::new(Mutex::new(None));
    let kept = seen.clone();
    let run = backend(move |job, _| {
        *kept.lock().unwrap() = Some(job.tools.clone());
        Ok(Finished { text: "done".into(), trace: vec![] })
    });
    let tools = Subagents::new(true, parent);
    let result = tools.execute_as(
        &json!({"name": "spawn_subagent", "arguments": {"role": role, "goal": "g"}}),
        &run,
        &AtomicBool::new(false),
        &known,
    );
    assert!(text(result).contains("status: completed"));
    let seen = seen.lock().unwrap().take();
    seen.unwrap()
}

/// A role that names a skill gives the child that skill's tools, in the
/// skill's order; a list that is empty or names anything but a child tool
/// is ignored (`session_subagents.py:79-92`).
#[test]
fn a_role_that_names_a_skill_gives_the_child_the_skills_tools() {
    let all = ["read", "grep", "find", "ls", "bash", "edit", "write"];
    assert_eq!(CHILD_TOOLS, ["read", "grep", "find", "ls", "bash", "process", "edit", "write", "tmux"]);
    assert_eq!(tools_of(|_| Role::Plain, "reviewer"), all);
    let skill = |role: &str| {
        // The application is asked with the normalised role.
        assert_eq!(role, "code-review");
        Role::Skill(vec!["write".into(), "read".into()])
    };
    assert_eq!(tools_of(skill, " code  review_"), ["write", "read"]);
    // `process` and `tmux` are child tools; this parent cannot give them.
    assert_eq!(
        tools_of(|_| Role::Skill(vec!["tmux".into(), "grep".into(), "process".into()]), "r"),
        ["grep"]
    );
    assert_eq!(tools_of(|_| Role::Skill(vec![]), "r"), all);
    assert_eq!(tools_of(|_| Role::Skill(vec!["read".into(), "spawn_subagent".into()]), "r"), all);
    assert_eq!(tools_of(|_| Role::Skill(vec!["read".into(), "Read".into()]), "r"), all);
}

/// A role that names a role definition is refused: a typed child is not in
/// this build, and running it untyped would give it the wrong tools. The
/// refusal comes after the turn's own limits and uses none of them, as a
/// task that cannot be built in the reference (`session_subagents.py:343-373`).
#[test]
fn a_role_that_names_a_role_definition_is_refused_and_uses_no_turn_budget() {
    let run = answers("done");
    let tools = Subagents::new(true, full());
    let known = |role: &str| if role == "typed-role" { Role::Definition } else { Role::Plain };
    let spawn = |role: &str, goal: &str| {
        tools.execute_as(
            &json!({"name": "spawn_subagent", "arguments": {"role": role, "goal": goal}}),
            &run,
            &AtomicBool::new(false),
            &known,
        )
    };
    for _ in 0..2 {
        assert_eq!(
            error(spawn("typed_role", "g")),
            "Unsupported agent role definition: \"typed-role\""
        );
    }
    assert_eq!(text(call(&tools, &run, "list_subagents", json!({}))), "No subagents have been spawned in this session.");
    // The three spawns of the turn are still there.
    for goal in ["a", "b", "c"] {
        assert!(text(spawn("reviewer", goal)).starts_with("Subagent subagent-"));
    }
    // Once the turn is used up, the limit answers first.
    assert!(text(spawn("typed_role", "g")).starts_with("Subagent spawn blocked: already spawned 3"));
}

/// Review of the role rule: the default list is the reference's child tools
/// in the reference's order, of which this parent has some; the parent's
/// own order and its other tools do not come into it (`subagents.py:50-60`,
/// `session_subagents.py:143-149`).
#[test]
fn the_default_child_tools_are_the_references_in_its_order_whatever_the_parent_has() {
    let shuffled = || -> Vec<(String, Vec<String>)> {
        ["ls", "memory", "write", "read", "spawn_subagent", "bash"]
            .into_iter()
            .map(|name| (name.to_owned(), vec!["read".to_owned()]))
            .collect()
    };
    assert_eq!(tools_from(shuffled(), |_| Role::Plain, "reviewer"), ["read", "ls", "bash", "write"]);
    // A list that is not valid falls back to the same default.
    assert_eq!(tools_from(shuffled(), |_| Role::Skill(vec!["Read".into()]), "r"), ["read", "ls", "bash", "write"]);
    assert_eq!(tools_from(shuffled(), |_| Role::Skill(vec!["memory".into()]), "r"), ["read", "ls", "bash", "write"]);
    // A valid list keeps its order and loses its repeats.
    assert_eq!(
        tools_of(|_| Role::Skill(vec!["grep".into(), "read".into(), "grep".into()]), "r"),
        ["grep", "read"]
    );
    // A valid list of which this parent has nothing stays empty.
    assert_eq!(tools_of(|_| Role::Skill(vec!["process".into()]), "r"), Vec::<String>::new());
    assert_eq!(tools_from(shuffled(), |_| Role::Skill(vec!["grep".into(), "tmux".into()]), "r"), Vec::<String>::new());
}

#[test]
fn duplicate_and_turn_limit_precede_role_resolution() {
    let tools = Subagents::new(true, full());
    let run = answers("done");
    let count = std::cell::Cell::new(0);
    let spawn = |goal: &str| text(tools.execute_as(
        &json!({"name":"spawn_subagent","arguments":{"role":"reader","goal":goal}}),
        &run, &AtomicBool::new(false), &|_| {
            count.set(count.get()+1);
            Role::Plain
        },
    ));
    for goal in ["one", "two", "three"] {
        assert!(spawn(goal).starts_with("Subagent subagent-"));
    }
    assert!(spawn("one").contains("same role and goal"));
    assert!(spawn("four").contains("already spawned 3"));
    assert_eq!(count.get(), 3);
}

#[test]
fn a_role_is_frozen_with_the_active_parent_order_context_and_policy() {
    use waing_host::delegation::tools::{Artifacts, ResultMode, RolePolicy};
    let tools = Subagents::new(true, full());
    let run = backend(|job, _| {
        assert_eq!(job.tools, ["grep", "read"]);
        assert_eq!(job.seconds, 12);
        assert_eq!(job.context, "role context\n\ntask context");
        let policy = job.policy.as_ref().unwrap();
        assert!(policy.reviewer);
        assert_eq!(policy.artifacts, Artifacts::None);
        assert_eq!(policy.result, ResultMode::Final(None));
        Ok(Finished { text: "done".into(), trace: vec![] })
    });
    let spawn = || tools.execute_as(
        &json!({"name":"spawn_subagent","arguments":{"role":"auditor","goal":"inspect","contextPack":" task context "}}),
        &run, &AtomicBool::new(false), &|_| Role::Validated(Box::new(RolePolicy {
            active: vec!["grep".into(),"read".into(),"grep".into()],
            tools: Some(vec!["read".into(),"ls".into(),"grep".into()]),
            effects: Some(vec!["read".into()]),
            seconds: 12,
            context: " role context ".into(),
            reviewer: true,
            artifacts: Artifacts::None,
            result: ResultMode::Final(None),
        })),
    );
    assert!(text(spawn()).contains("status: completed"));
}

#[test]
fn an_omitted_effect_ceiling_never_grants_unknown_effects() {
    use waing_host::delegation::tools::{Artifacts, ResultMode, RolePolicy};
    let parent = || vec![
        ("read".into(), vec!["read".into()]),
        ("mixed".into(), vec!["read".into(), "unknown".into()]),
    ];
    let policy = |effects| Role::Validated(Box::new(RolePolicy {
        active: vec!["mixed".into(), "read".into()],
        tools: None,
        effects,
        seconds: 10,
        context: String::new(),
        reviewer: false,
        artifacts: Artifacts::None,
        result: ResultMode::Final(None),
    }));
    for (effects, expected) in [(None, vec!["read"]), (Some(vec![]), vec![])] {
        let run = backend(move |job, _| {
            assert_eq!(job.tools, expected);
            Ok(Finished::default())
        });
        let result = Subagents::new(true, parent()).execute_as(
            &json!({"name":"spawn_subagent","arguments":{"role":"auditor","goal":"inspect"}}),
            &run, &AtomicBool::new(false), &|_| policy(effects.clone()),
        );
        assert!(text(result).contains("status: completed"));
    }
}

fn typed_role(tool: bool) -> Role {
    use waing_host::{delegation::tools::{Artifacts, ResultMode, RolePolicy}, validation::ResultSchema};
    let schema = ResultSchema::new(&json!({
        "type":"object", "required":["count"], "properties":{"count":{"type":"integer"}}
    })).unwrap();
    Role::Validated(Box::new(RolePolicy {
        active: vec![], tools: None, effects: None, seconds: 30,
        context: String::new(), reviewer: false, artifacts: Artifacts::None,
        result: if tool { ResultMode::Tool(schema) } else { ResultMode::Final(Some(schema)) },
    }))
}

fn typed_spawn(tools: &Subagents, run: &Arc<dyn Backend>, tool: bool) -> String {
    text(tools.execute_as(
        &json!({"name":"spawn_subagent","arguments":{"role":"auditor","goal":"inspect"}}),
        run, &AtomicBool::new(false), &|_| typed_role(tool),
    ))
}

#[test]
fn typed_final_response_exposes_validated_output_and_discards_forbidden_artifacts() {
    let tools = Subagents::new(true, parent());
    let run = answers(r#"{"summary":"Checked","output":{"count":7},"artifacts":["hidden"]}"#);
    let answer = typed_spawn(&tools, &run, false);
    assert!(answer.contains("status: completed") && answer.contains("summary: Checked"), "{answer}");
    let expand = |section| text(call(&tools, &run, "expand_subagent_result",
        json!({"taskId":"subagent-1","section":section})));
    assert!(expand("output").ends_with(r#"{"count": 7}"#));
    assert!(!expand("files").contains("hidden"));
}

#[test]
fn typed_final_response_rejects_coercion_and_malformed_envelopes() {
    for value in [
        r#"{"summary":"bad","output":{"count":"7"}}"#,
        r#"{"summary":"bad","output":{"count":1},"extra":true}"#,
        r#"{"summary":"bad","artifacts":[]}"#,
        "not json",
    ] {
        let answer = typed_spawn(&Subagents::new(true, parent()), &answers(value), false);
        assert!(answer.contains("status: failed"), "{answer}");
    }
}

#[test]
fn typed_tool_cannot_be_satisfied_by_assistant_text() {
    let run = answers(r#"{"summary":"forged","output":{"count":7},"artifacts":[]}"#);
    let answer = typed_spawn(&Subagents::new(true, parent()), &run, true);
    assert!(answer.contains("status: failed") && answer.contains("typed result submission missing"), "{answer}");
}

#[test]
fn typed_submission_is_strict_task_scoped_and_terminal() {
    let run = backend(|job, _| {
        let capture = job.submission.as_ref().unwrap();
        assert_eq!(capture.name(), "submit_typed_result_8e8560771fbf15d2");
        let data = json!({"summary":"Checked","output":{"count":7},"artifacts":[]});
        assert_eq!(capture.definition()["parameters"]["properties"]["artifacts"]["maxItems"], 0);
        for bad in [
            json!({"summary":"bad","output":{"count":"7"},"artifacts":[]}),
            json!({"summary":"bad","output":{"count":7},"artifacts":["secret"]}),
            json!({"summary":"bad","output":{"count":7}}),
            json!({"summary":" ","output":{"count":7},"artifacts":[]}),
        ] {
            assert!(capture.submit("bad", &bad, &|| false).is_err());
        }
        assert!(capture.submit("stopped", &data, &|| true).is_err());
        capture.submit("good", &data, &|| false).unwrap();
        assert!(capture.submit("duplicate", &data, &|| false).is_err());
        capture.confirm(&[json!({"role":"assistant","content":[
            {"type":"toolCall","id":"good","name":capture.name()}
        ]})]).unwrap();
        Ok(Finished::default())
    });
    let tools = Subagents::new(true, parent());
    let answer = typed_spawn(&tools, &run, true);
    assert!(answer.contains("status: completed") && answer.contains("summary: Checked"), "{answer}");
    let output = text(call(&tools, &run, "expand_subagent_result", json!({"taskId":"subagent-1","section":"output"})));
    assert!(output.ends_with(r#"{"count": 7}"#), "{output}");
}

#[test]
fn typed_submission_must_be_the_only_terminal_call() {
    let run = backend(|job, _| {
        let capture = job.submission.as_ref().unwrap();
        capture.submit("a", &json!({"summary":"ok","output":{"count":1},"artifacts":[]}), &|| false).unwrap();
        let call = json!({"type":"toolCall","id":"a","name":capture.name()});
        let extra = json!({"type":"toolCall","id":"b","name":"read"});
        assert!(capture.confirm(&[json!({"role":"assistant","content":[call,extra]})]).is_err());
        assert!(capture.confirm(&[
            json!({"role":"assistant","content":[call]}),
            json!({"role":"assistant","content":[extra]}),
        ]).is_err());
        Ok(Finished::default())
    });
    assert!(typed_spawn(&Subagents::new(true, parent()), &run, true).contains("status: failed"));
}

#[test]
fn a_later_call_invalidates_a_previously_confirmed_submission() {
    let run = backend(|job, _| {
        let c = job.submission.as_ref().unwrap();
        c.submit("x", &json!({"summary":"first","output":{"count":1},"artifacts":[]}), &|| false).unwrap();
        let message = json!({"role":"assistant","content":[{"type":"toolCall","name":c.name(),"id":"x"}]});
        c.confirm(std::slice::from_ref(&message)).unwrap();
        assert!(c.confirm(&[message, json!({"role":"assistant","content":[{"type":"toolCall","name":"read","id":"z"}]})]).is_err());
        Ok(Finished { text:"ignored".into(), trace:vec![] })
    });
    let tools = Subagents::new(true, parent());
    let answer = typed_spawn(&tools, &run, true);
    assert!(answer.contains("status: failed") && answer.contains("summary: Typed subagent result validation failed."), "{answer}");
}

#[test]
fn invalid_typed_final_response_retains_summary_response_and_trace_only() {
    let run = backend(|_, _| Ok(Finished {
        text: r#"{"output":{"count":"7"},"summary":"Observed","artifacts":["note"]}"#.into(),
        trace: vec![Entry { tool:"read".into(), status:"completed".into(), ..Entry::default() }],
    }));
    let tools = Subagents::new(true, parent());
    let answer = typed_spawn(&tools, &run, false);
    assert!(answer.contains("summary: Observed") && answer.contains("status: failed"), "{answer}");
    let expand = |section| text(call(&tools, &run, "expand_subagent_result",
        json!({"taskId":"subagent-1","section":section})));
    assert!(expand("final_response").contains(r#""count":"7""#));
    assert!(expand("tool_trace").contains("read"));
    assert!(expand("output").ends_with("null"));
    assert!(!expand("files").contains("note"));
    assert!(expand("errors").contains("schema mismatch"));
    assert!(!expand("errors").contains("backend failed"));
}

#[test]
fn typed_envelope_byte_limit_and_declared_artifact_deduplication() {
    use waing_host::delegation::tools::Artifacts;
    for bytes in [262144,262145] {
        let tools = Subagents::new(true, parent());
        let run = backend(move |_,_| {
            let mut text = r#"{"output":{"count":1},"summary":"ok","artifacts":["a","a","b"]}"#.to_owned();
            text.push_str(&" ".repeat(bytes-text.len()));
            Ok(Finished { text, trace: vec![] })
        });
        let answer = text(tools.execute_as(
            &json!({"name":"spawn_subagent","arguments":{"role":"auditor","goal":"inspect"}}),
            &run, &AtomicBool::new(false), &|_| {
                let Role::Validated(mut policy) = typed_role(false) else { unreachable!() };
                policy.artifacts = Artifacts::Declared;
                Role::Validated(policy)
            },
        ));
        if bytes == 262144 {
            assert!(answer.contains("status: completed"));
            assert!(text(call(&tools,&run,"expand_subagent_result",json!({"taskId":"subagent-1","section":"files"}))).ends_with("artifacts:\n- a\n- b"));
        } else {
            assert!(answer.contains("status: failed") && answer.contains("exceeds 256 KiB"));
        }
    }
}

/// session_subagents.py:575-587 distinguishes failed model selection from
/// a child that ran and encountered an ordinary backend exception.
#[test]
fn unavailable_reviewer_preserves_model_resolution_error_and_releases_slot() {
    let tools = Subagents::new(true, parent());
    let unavailable = backend(|_, _| Err(BackendError::ModelUnavailable));
    assert_eq!(
        spawn(&tools, &unavailable, "review", true),
        "Subagent subagent-1\nrole: reviewer\nbackend: internal\nstatus: failed\nsummary: No text-capable model is available for the reviewer role.\nerror: model role unavailable: reviewer"
    );
    assert_eq!(tools.active(), 0);
    let errors = text(call(&tools, &unavailable, "expand_subagent_result",
        json!({"taskId":"subagent-1","section":"errors"})));
    assert!(errors.ends_with("\n\nmodel role unavailable: reviewer"), "{errors}");
    let worker = typed_spawn(&tools, &unavailable, true);
    assert!(worker.contains("role: auditor"));
    assert!(worker.ends_with("summary: No text-capable model is available for the worker role.\nerror: model role unavailable: worker"), "{worker}");
}

// test_subagent_result_transport.py:246-262
#[test]
fn typed_role_dialect_is_runtime_only_and_the_provider_keeps_the_constraints() {
    use waing_host::{delegation::tools::ResultMode, validation::ResultSchema};
    let schema = json!({"$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object","required":["approved"],"properties":{"approved":{"type":"boolean"}}});
    let contract = ResultSchema::new(&schema).unwrap();
    let run = backend(move |job, _| {
        let capture = job.submission.as_ref().unwrap();
        let output = &capture.definition()["parameters"]["properties"]["output"];
        assert_eq!(
            output,
            &json!({"type":"object","required":["approved"],
            "properties":{"approved":{"type":"boolean"}}})
        );
        let ResultMode::Tool(runtime) = &job.policy.as_ref().unwrap().result else {
            unreachable!()
        };
        assert_eq!(runtime.schema(), &schema);
        assert!(
            capture
                .submit(
                    "bad",
                    &json!({"summary":"no","output":{},"artifacts":[]}),
                    &|| false
                )
                .is_err()
        );
        capture
            .submit(
                "good",
                &json!({"summary":"checked","output":{"approved":true},"artifacts":[]}),
                &|| false,
            )
            .unwrap();
        capture
            .confirm(&[json!({"role":"assistant","content":[
                {"type":"toolCall","id":"good","name":capture.name()}
            ]})])
            .unwrap();
        Ok(Finished::default())
    });
    let tools = Subagents::new(true, parent());
    let answer = text(tools.execute_as(
        &json!({"name":"spawn_subagent","arguments":{"role":"auditor","goal":"inspect"}}),
        &run,
        &AtomicBool::new(false),
        &|_| {
            let Role::Validated(mut policy) = typed_role(true) else {
                unreachable!()
            };
            policy.result = ResultMode::Tool(contract.clone());
            Role::Validated(policy)
        },
    ));
    assert!(
        answer.contains("status: completed") && answer.contains("summary: checked"),
        "{answer}"
    );
}
