use rusqlite::Connection;
use waing_host::coordination::*;

const OWNER: Owner = Owner {
    session: "parent",
    epoch: 1,
};

fn database() -> Connection {
    let mut db = Connection::open_in_memory().unwrap();
    create(&mut db, "run", "parent").unwrap();
    db
}

#[test]

fn authority() {
    let mut db = database();
    for intent in [
        Intent {
            user: false,
            ..USER
        },
        Intent {
            planning: true,
            ..USER
        },
        Intent {
            message: "",
            ..USER
        },
        Intent {
            delegation: false,
            ..USER
        },
        Intent {
            supervise: false,
            ..USER
        },
    ] {
        assert_eq!(
            apply(&mut db, "run", OWNER, Action::Approve(intent)),
            Err(Error::Denied)
        );
    }
    assert_eq!(
        apply(&mut db, "run", OWNER, Action::Approve(USER)),
        Ok(Effect::Saved)
    );
}

const USER: Intent = Intent {
    user: true,
    planning: false,
    message: "u",
    delegation: true,
    supervise: true,
};

fn act(db: &mut Connection, a: Action) -> Result<Effect, Error> {
    apply(db, "run", OWNER, a)
}

fn approved() -> Connection {
    let mut db = database();
    act(&mut db, Action::Approve(USER)).unwrap();
    db
}

const START: Action = Action::Dispatch {
    request: "start",
    digest: "sha",
    worker: "child",
    path: "trees/a",
};

const CHILD: Owner = Owner {
    session: "child",
    epoch: 1,
};

fn active() -> Connection {
    let mut db = approved();
    assert_eq!(act(&mut db, START), Ok(Effect::Launch));
    db
}

#[test]

fn lease() {
    let mut db = approved();
    let renew = Action::Renew {
        now: 60,
        locked: true,
    };
    assert_eq!(apply(&mut db, "run", CHILD, renew), Err(Error::Denied));
    assert_eq!(
        act(
            &mut db,
            Action::Renew {
                now: 60,
                locked: false
            }
        ),
        Err(Error::Denied)
    );
    act(&mut db, renew).unwrap();
    assert_eq!(read(&db, "run").unwrap().until, 120);
    assert_eq!(
        act(
            &mut db,
            Action::Transfer {
                now: 61,
                stopped: false
            }
        ),
        Err(Error::Denied)
    );
    act(
        &mut db,
        Action::Transfer {
            now: 61,
            stopped: true,
        },
    )
    .unwrap();
    assert_eq!(act(&mut db, renew), Err(Error::Denied));
    apply(&mut db, "run", Owner { epoch: 2, ..OWNER }, renew).unwrap();
}

#[test]

fn dispatch() {
    let mut db = active();
    assert_eq!(act(&mut db, START), Ok(Effect::Duplicate));
    assert_eq!(
        act(
            &mut db,
            Action::Dispatch {
                request: "start",
                digest: "other",
                worker: "child",
                path: "trees/a"
            }
        ),
        Err(Error::Conflict)
    );
    assert_eq!(act(&mut database(), START), Err(Error::Denied));
}

#[test]

fn recovery() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut db = Connection::open(file.path()).unwrap();
    create(&mut db, "run", "parent").unwrap();
    act(&mut db, Action::Approve(USER)).unwrap();
    assert_eq!(act(&mut db, START), Ok(Effect::Launch));
    drop(db);
    let mut db = Connection::open(file.path()).unwrap();
    act(&mut db, Action::Lost).unwrap();
    act(&mut db, Action::Lost).unwrap();
    assert_eq!(read(&db, "run").unwrap().notices.len(), 1);
    assert_eq!(act(&mut db, START), Err(Error::Unknown));
    assert_eq!(act(&mut db, RELEASE), Err(Error::Unknown));
    assert_eq!(read(&db, "run").unwrap().phase, Phase::Unknown);
}

const RELEASE: Action = Action::Release {
    explicit: true,
    exited: true,
};

#[test]

fn ownership() {
    let mut db = active();
    create(&mut db, "second", "parent").unwrap();
    apply(&mut db, "second", OWNER, Action::Approve(USER)).unwrap();
    assert_eq!(apply(&mut db, "second", OWNER, START), Err(Error::Conflict));
    assert_eq!(act(&mut db, RELEASE), Err(Error::Denied));
    settle(&mut db);
    assert_eq!(
        act(
            &mut db,
            Action::Release {
                explicit: false,
                exited: true
            }
        ),
        Err(Error::Denied)
    );
    assert_eq!(
        act(
            &mut db,
            Action::Release {
                explicit: true,
                exited: false
            }
        ),
        Err(Error::Denied)
    );
    act(&mut db, RELEASE).unwrap();
    assert_eq!(apply(&mut db, "second", OWNER, START), Ok(Effect::Launch));
}

#[test]

fn takeover() {
    let mut db = active();
    act(&mut db, Action::Takeover).unwrap();
    assert_eq!(act(&mut db, RELEASE), Err(Error::Denied));
    assert_eq!(
        apply(&mut db, "run", CHILD, Action::Report("out")),
        Err(Error::Denied)
    );
    assert_eq!(read(&db, "run").unwrap().phase, Phase::TakenOver);
}

#[test]

fn messaging() {
    let mut db = active();
    for body in ["first", "second"] {
        act(&mut db, Action::Send(body)).unwrap();
    }
    assert_eq!(act(&mut db, Action::Ack(0)), Err(Error::Denied));
    for _ in 0..2 {
        assert_eq!(read(&db, "run").unwrap().inbox, ["first", "second"]);
    }
    assert_eq!(
        apply(&mut db, "run", CHILD, Action::Ack(0)),
        Err(Error::Conflict)
    );
    apply(&mut db, "run", CHILD, Action::Process(0)).unwrap();
    apply(&mut db, "run", CHILD, Action::Ack(0)).unwrap();
    assert_eq!(read(&db, "run").unwrap().acked, 1);
}

const FINAL: Action = Action::Finalize { quiet: true };

fn settle(db: &mut Connection) {
    apply(db, "run", CHILD, Action::Report("out")).unwrap();
    act(db, FINAL).unwrap();
    act(db, Action::Accept("out")).unwrap();
}

#[test]

fn reporting() {
    let mut db = active();
    apply(&mut db, "run", CHILD, Action::Report("out")).unwrap();
    assert_eq!(
        act(&mut db, Action::Finalize { quiet: false }),
        Err(Error::Conflict)
    );
    act(&mut db, FINAL).unwrap();
    assert_eq!(read(&db, "run").unwrap().phase, Phase::Review);
    assert_eq!(
        act(&mut db, Action::Accept("changed")),
        Err(Error::Conflict)
    );
    act(&mut db, Action::Accept("out")).unwrap();
    assert_eq!(read(&db, "run").unwrap().phase, Phase::Succeeded);
}

#[test]

fn late_guidance() {
    let mut db = active();
    apply(&mut db, "run", CHILD, Action::Report("out")).unwrap();
    act(&mut db, Action::Send("check")).unwrap();
    assert_eq!(act(&mut db, FINAL), Err(Error::Conflict));
}

#[test]

fn stale_after_transfer() {
    let mut db = approved();
    act(
        &mut db,
        Action::Transfer {
            now: 20,
            stopped: true,
        },
    )
    .unwrap();
    assert_eq!(act(&mut db, START), Err(Error::Denied));
}

#[test]

fn expired_lock() {
    let mut db = approved();
    assert_eq!(
        act(
            &mut db,
            Action::Renew {
                now: 60,
                locked: false
            }
        ),
        Err(Error::Denied)
    );
}

#[test]

fn no_live_transfer() {
    assert_eq!(
        act(
            &mut approved(),
            Action::Transfer {
                now: 1,
                stopped: false
            }
        ),
        Err(Error::Denied)
    );
}

#[test]

fn planning_cannot_dispatch() {
    assert_eq!(act(&mut database(), START), Err(Error::Denied));
}

#[test]

fn changed_request() {
    assert_eq!(
        act(
            &mut active(),
            Action::Dispatch {
                request: "start",
                digest: "different",
                worker: "child",
                path: "trees/a"
            }
        ),
        Err(Error::Conflict)
    );
}

#[test]

fn no_retry_after_loss() {
    let mut db = active();
    act(&mut db, Action::Lost).unwrap();
    assert_eq!(act(&mut db, START), Err(Error::Unknown));
}

#[test]

fn release_needs_exit() {
    let mut db = active();
    settle(&mut db);
    assert_eq!(
        act(
            &mut db,
            Action::Release {
                explicit: true,
                exited: false
            }
        ),
        Err(Error::Denied)
    );
}

#[test]

fn explicit_release() {
    let mut db = active();
    settle(&mut db);
    assert_eq!(
        act(
            &mut db,
            Action::Release {
                explicit: false,
                exited: true
            }
        ),
        Err(Error::Denied)
    );
}

#[test]

fn matching_decision() {
    let mut db = active();
    act(&mut db, Action::Send("check")).unwrap();
    assert_eq!(
        apply(&mut db, "run", CHILD, Action::Ack(0)),
        Err(Error::Conflict)
    );
}

#[test]

fn output_digest() {
    let mut db = active();
    apply(&mut db, "run", CHILD, Action::Report("out")).unwrap();
    act(&mut db, FINAL).unwrap();
    assert_eq!(act(&mut db, Action::Accept("other")), Err(Error::Conflict));
}

const ASK: Action = Action::Ask("q", "which?");

const REPLY: Action = Action::Reply("q", "r", "current");

#[test]

fn question_retry() {
    let mut db = active();
    apply(&mut db, "run", CHILD, ASK).unwrap();
    assert_eq!(apply(&mut db, "run", CHILD, ASK), Ok(Effect::Duplicate));
    assert_eq!(read(&db, "run").unwrap().questions.len(), 1);
    act(&mut db, REPLY).unwrap();
    assert_eq!(act(&mut db, REPLY), Ok(Effect::Duplicate));
    assert_eq!(read(&db, "run").unwrap().inbox, ["current"]);
}

#[test]

fn conflicting_reply() {
    let mut db = active();
    apply(&mut db, "run", CHILD, ASK).unwrap();
    act(&mut db, REPLY).unwrap();
    assert_eq!(
        act(&mut db, Action::Reply("q", "r", "different")),
        Err(Error::Conflict)
    );
}

#[test]

fn pending_question() {
    let mut db = active();
    apply(&mut db, "run", CHILD, ASK).unwrap();
    assert_eq!(
        apply(&mut db, "run", CHILD, Action::Report("out")),
        Err(Error::Conflict)
    );
}

#[test]

fn release_retry() {
    let mut db = active();
    settle(&mut db);
    act(&mut db, RELEASE).unwrap();
    assert_eq!(act(&mut db, RELEASE), Ok(Effect::Duplicate));
}

#[test]

fn report_retry() {
    let mut db = active();
    apply(&mut db, "run", CHILD, Action::Report("out")).unwrap();
    assert_eq!(
        apply(&mut db, "run", CHILD, Action::Report("out")),
        Ok(Effect::Duplicate)
    );
}

#[test]

fn exclusive_worker() {
    let mut db = active();
    act(&mut db, Action::Takeover).unwrap();
    create(&mut db, "other", "parent").unwrap();
    apply(&mut db, "other", OWNER, Action::Approve(USER)).unwrap();
    for (worker, path) in [("child", "trees/b"), ("other-child", "trees/a")] {
        assert_eq!(
            apply(
                &mut db,
                "other",
                OWNER,
                Action::Dispatch {
                    request: "next",
                    digest: "other",
                    worker,
                    path
                }
            ),
            Err(Error::Conflict)
        );
    }
    assert_eq!(read(&db, "other").unwrap().phase, Phase::Planned);
}
