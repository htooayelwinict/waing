use super::*;
fn refused(status:u16,retry_after:Option<Duration>)->Verdict {
    Verdict::Refused{status,retry_after}
}
#[test]
fn a_header_the_provider_sets_replaces_the_shared_one() {
    let own = |lines: &[&str]| lines.iter().map(|l| (*l).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        header_lines(&own(&["x-api-key: k"]), &SHARED),
        ["x-api-key: k", "Content-Type: application/json", "Accept: text/event-stream", "Expect:"]
    );
    // Whatever the case of the name, and only that one.
    assert_eq!(
        header_lines(&own(&["Authorization: Bearer t", "accept: application/json"]), &SHARED),
        ["Authorization: Bearer t", "accept: application/json", "Content-Type: application/json", "Expect:"]
    );
    assert_eq!(
        header_lines(&own(&["ACCEPT: a/b", "content-type: c/d"]), &SHARED),
        ["ACCEPT: a/b", "content-type: c/d", "Expect:"]
    );
    // A longer name is another header.
    assert_eq!(header_lines(&own(&["Accept-Language: en"]), &SHARED).len(), 4);
}

#[test]
fn the_header_step_never_reads_as_a_stopped_receiver() {
    let abort = AtomicBool::new(false);
    let mut call = Call {
        abort: &abort,
        receive: &mut |_, _| -> bool { panic!() },
        head: Head::default(),
        lines: None,
        refusal: REFUSAL,
        refusing: None,
        said: vec![],
        kept: KEPT,
        arrived: 0,
        stopped: false,
        cancelled: false,
        read_idle: None,
    };
    // A failure while reading a header ends the transfer, and is not a stop.
    assert!(!call.header(|_| panic!("expected by this test")));
    assert!(!call.stopped && !call.cancelled);
    let cut = Facts {
        performed: true,
        code: 23,
        pretransfer_us: 1,
        head: call.head,
        stopped: call.stopped,
        cancelled: call.cancelled,
    };
    assert_eq!(classify(&cut), Verdict::Incomplete { at: Stage::BeforeStatus });
    // An empty line through the C entry point reads nothing, from no pointer.
    // SAFETY: `ctx` is a live `Call`; a zero size makes the pointer unused.
    let taken = unsafe { on_header((&raw mut call).cast(), 429, std::ptr::null(), 0) };
    assert_eq!(taken, 0);
    assert_eq!((call.head.began, call.head.status, call.head.ended), (false, None, false));
    // A whole refusal head through the same entry point starts the refusal wait.
    for line in ["HTTP/1.1 429 Slow\r\n", "\r\n"] {
        // SAFETY: as above, with `line.len()` readable bytes.
        let taken = unsafe { on_header((&raw mut call).cast(), 429, line.as_ptr(), line.len()) };
        assert_eq!(taken, line.len());
    }
    assert_eq!((call.head.status, call.head.ended), (Some(429), true));
    assert!(call.refusing.is_some());
}
/// The classifier, row by row, from facts alone.
mod table {
    use super::*;
    fn head(status: Option<u16>, ended: bool) -> Head {
        Head {
            began: status.is_some(),
            status,
            ended,
            ..Head::default()
        }
    }
    fn facts(code: c_int, head: Head) -> Facts {
        Facts {
            performed: true,
            code,
            pretransfer_us: 1,
            head,
            ..Facts::default()
        }
    }
    #[test]
    fn rows() {
        let none = Head::default();
        let unsent = |code| Facts {
            pretransfer_us: 0,
            ..facts(code, none)
        };
        let rows = [
            (Facts::default(), Verdict::NotSent),
            (unsent(CURLE_COULDNT_RESOLVE_HOST), Verdict::NotSent),
            (unsent(CURLE_COULDNT_CONNECT), Verdict::NotSent),
            (unsent(CURLE_SSL_CONNECT_ERROR), Verdict::NotSent),
            (unsent(CURLE_PEER_FAILED_VERIFICATION), Verdict::NotSent),
            // The timer was stamped, so the request may have been written.
            (facts(CURLE_COULDNT_CONNECT, none), Verdict::Incomplete { at: Stage::BeforeStatus }),
            // Any other code is never proof that nothing was sent.
            (unsent(28), Verdict::Incomplete { at: Stage::BeforeStatus }),
            (unsent(52), Verdict::Incomplete { at: Stage::BeforeStatus }),
            (facts(CURLE_OK, head(Some(429), false)), Verdict::Incomplete { at: Stage::InHeaders }),
            (facts(18, head(Some(429), true)), Verdict::Incomplete { at: Stage::InBody }),
            (facts(CURLE_OK, head(Some(200), true)), Verdict::Answered),
            (facts(CURLE_OK, head(Some(429), true)), refused(429, None)),
            (facts(CURLE_OK, head(None, true)), Verdict::Incomplete { at: Stage::InHeaders }),
            // A pre-request code after a response began proves nothing.
            (
                Facts {
                    pretransfer_us: 0,
                    ..facts(CURLE_COULDNT_CONNECT, head(Some(429), false))
                },
                Verdict::Incomplete { at: Stage::InHeaders },
            ),
            (facts(CURLE_OK, head(Some(600), true)), refused(600, None)),
            (
                Facts {
                    cancelled: true,
                    ..facts(CURLE_OK, head(Some(200), true))
                },
                Verdict::Cancelled,
            ),
            (
                Facts {
                    stopped: true,
                    ..facts(23, head(Some(200), true))
                },
                Verdict::Stopped,
            ),
            (
                Facts {
                    cancelled: true,
                    ..facts(42, head(Some(200), true))
                },
                Verdict::Cancelled,
            ),
        ];
        for (facts, verdict) in rows {
            assert_eq!(classify(&facts), verdict, "{facts:?}");
        }
    }
    #[test]
    fn header_lines() {
        // Each line arrives with the status libcurl read; the text of a status line
        // is never consulted.
        let mut h = Head::default();
        for line in ["HTTP/1.1 100 Continue\r\n", "\r\n"] {
            h.line(100, line.as_bytes());
        }
        assert_eq!((h.began, h.status, h.ended), (false, None, false));
        for line in [
            "HTTP/1.1 429 Too Many Requests\r\n",
            "Retry-After:  7 \r\n",
            "\r\n",
        ] {
            h.line(429, line.as_bytes());
        }
        // Trailers never change the answer, whatever status comes with them.
        h.line(200, b"Retry-After: 99\r\n");
        assert_eq!((h.status, h.ended), (Some(429), true));
        assert_eq!(h.retry_after(), Some(Duration::from_secs(7)));
        // The status is libcurl's, whatever the line says.
        let mut h = Head::default();
        for line in ["http/1.1 200 OK\r\n", "HTTP/1.1 429 x: y\r\n", "Retry-After: 1\r\n", "\n"] {
            h.line(200, line.as_bytes());
        }
        assert_eq!((h.began, h.status, h.ended), (true, Some(200), true));
        // A 101 is final to libcurl. Every other 1xx is interim.
        for (code, ended) in [(101, true), (102, false), (103, false), (199, false)] {
            let mut h = Head::default();
            for line in ["HTTP/1.1 1xx Whatever\r\n", "\r\n"] {
                h.line(code, line.as_bytes());
            }
            let status = ended.then_some(101);
            assert_eq!((h.began, h.status, h.ended), (ended, status, ended), "{code}");
        }
        // No status from libcurl is no status: never an answer, never a refusal.
        for code in [0, -1, 70_000] {
            let mut h = Head::default();
            for line in ["HTTP/1.1 429 Too Many Requests\r\n", "\r\n"] {
                h.line(code, line.as_bytes());
            }
            assert_eq!((h.began, h.status, h.ended), (true, None, true), "{code}");
            let facts = facts(CURLE_OK, h);
            assert_eq!(classify(&facts), Verdict::Incomplete { at: Stage::InHeaders });
        }
    }
}
