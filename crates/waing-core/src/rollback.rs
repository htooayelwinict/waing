//! Read-only verification for disposable, single-session SDK checkpoint copies.
//! A successful observation is neither a migration lease nor permission to switch.
use super::*;

/// Return the persistent checkpoint digest only for a drained session.
/// Compare the digest across a no-op reopen to detect changes to the transcript,
/// admission bindings, receipts, or owner. A new admission invalidates the sample.
pub fn settled_checkpoint(handle: &Handle) -> Result<String, Error> {
    let executor = handle.executor()?;
    let _idle = executor.try_lock().map_err(|_| Error::Fenced)?;
    let before = handle.checkpoint_digest()?;
    {
        let db = handle.owner.lock()?;
        db.authorize()?;
        if db.sessions.len() != 1 {
            return Err(Error::Unsupported);
        }
        let timeline = db.sessions.get(&handle.key).ok_or(Error::UnknownSession)?;
        timeline.active()?;
        if !drained(
            timeline.operations.values().map(|op| &op.state),
            !timeline.pending(db.now).is_empty(),
        ) {
            return Err(Error::Fenced);
        }
    }
    // The digest accessor takes its own store lock. Reject intervening commits.
    if handle.checkpoint_digest()? != before {
        return Err(Error::Fenced);
    }
    Ok(before)
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    Native,
    Platform,
    Fixture,
    Rollback,
    AuthorizedAgent,
    AuthorizedConnector,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Claim<'a> {
    pub artifact: [u8; 32],
    pub target: &'a str,
    pub edition: &'a str,
    pub action: &'a str,
    pub agent: &'a str,
    pub connector: &'a str,
}
#[derive(Clone, Copy)]
pub struct Evidence<'a> {
    pub claim: Claim<'a>,
    pub boundary: Boundary,
    pub passed: bool,
}
/// Check completeness of an already authenticated, combined parity report.
/// The caller supplies verified observations. This grants no release authority.
pub fn covers(claim: &Claim<'_>, rows: &[Evidence<'_>]) -> bool {
    use Boundary::*;
    if claim.artifact == [0; 32]
        || [
            claim.target,
            claim.edition,
            claim.action,
            claim.agent,
            claim.connector,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
    {
        return false;
    }
    let matching = rows.iter().filter(|r| &r.claim == claim);
    matching.clone().all(|r| r.passed)
        && [
            Native,
            Platform,
            Fixture,
            Rollback,
            AuthorizedAgent,
            AuthorizedConnector,
        ]
        .iter()
        .all(|required| matching.clone().any(|r| r.boundary == *required))
}

fn drained<'a>(mut states: impl Iterator<Item = &'a OperationState>, pending: bool) -> bool {
    !pending && states.all(|state| matches!(state, OperationState::Terminal { .. }))
}

#[test]
fn every_attempt_must_be_terminal_and_approvals_clear() {
    use OperationState::*;
    let done = Terminal {
        result: String::new(),
        cursor: Cursor(2),
    };
    let admitted = Admitted(Receipt {
        operation: OperationId::new("active").unwrap(),
        cursor: Cursor(1),
    });
    for state in [admitted, Running, Uncertain, Absent] {
        assert!(!drained([&done, &state].into_iter(), false), "{state:?}");
    }
    assert!(!drained([&done].into_iter(), true));
    assert!(drained([&done].into_iter(), false));
}
