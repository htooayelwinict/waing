//! Run attribution from observed journal evidence. No scheduler or worker execution.
#[derive(Clone, Copy)]
pub enum Restoration {
    Idle,
    Cut,
    Continued,
    GoneCut,
    Unknown,
}
impl Restoration {
    pub fn wake(self, enabled: bool, paused: bool, own: bool) -> bool {
        enabled && !paused && own && matches!(self, Self::Idle)
    }
}
/// Evidence for a later turn in Orca. This is never an instruction to dispatch.
pub fn wakes(agent: &str) -> bool {
    matches!(
        agent,
        "claude" | "antigravity" | "qwen-code" | "codebuddy" | "grok"
    )
}
#[derive(Clone, Copy, PartialEq)]
pub enum Dispatch {
    Accepted,
    Rejected,
    Pending,
    Recovered,
    Other,
    OtherRejected,
}
/// Submissions are classified against the kickoff fingerprint in journal order.
pub fn retry(s: &[Dispatch], ended: usize, running: bool, spoke: bool, asked: bool) -> bool {
    use Dispatch::*;
    if (!asked && s.len() != 1) || s.contains(&Other) || s.contains(&Pending) || spoke {
        return false;
    }
    let mut kicks = s.iter().filter(|x| **x != OtherRejected);
    let Some(last) = kicks.next_back() else {
        return false;
    };
    let accepted = s.iter().filter(|x| **x == Accepted).count();
    *last == Rejected || (!running && (*last == Recovered || (ended > 0 && ended >= accepted)))
}
#[derive(Debug, PartialEq)]
pub enum Hook {
    Unread,
    NoteReply,
    EndFirst,
    Settle,
    CloseTask,
}
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum End<'a> {
    TimedOut(&'a str),
    Success(&'a str),
    Failure(&'a str),
    Interrupted,
    Edited,
    Shared,
    Removed,
    Unread,
    Refused(Option<&'a str>),
    Unattributed,
}
/// Per-bot lifecycle. The turn key is the journal item sequence within its session.
#[derive(Default)]
pub struct Hooks<'a> {
    replied: std::collections::HashSet<(&'a str, u64)>,
    first_done: bool,
    pub failures: Vec<(&'a str, &'a str, Option<&'a str>)>,
    pub records: Vec<(&'a str, u64, End<'a>)>,
}
impl<'a> Hooks<'a> {
    pub fn reply(&mut self, id: &'a str, turn: u64, home: &str, owner: bool) -> Vec<Hook> {
        if !self.replied.insert((id, turn)) {
            return vec![];
        }
        let mut hooks = vec![Hook::Unread, Hook::NoteReply];
        if owner && home == id && !self.first_done {
            hooks.push(Hook::EndFirst);
            self.first_done = true
        }
        hooks
    }
    pub fn end(&mut self, id: &'a str, turn: u64, end: End<'a>) -> Vec<Hook> {
        if self.records.iter().any(|r| r.0 == id && r.1 == turn) {
            return vec![];
        }
        self.records.push((id, turn, end));
        vec![Hook::Settle, Hook::CloseTask]
    }
}
#[derive(Default, Clone, Copy, PartialEq)]
pub enum State {
    #[default]
    Queued,
    Pending,
    Running,
    Success,
    Failure,
    Interrupted,
    Removed,
    Unread,
    Refused,
    Unattributed,
}
#[derive(Default, Clone, Copy)]
pub struct Observation<'a> {
    pub session: &'a str,
    pub message: &'a str,
    pub fingerprint: &'a str,
    pub turn: u64,
    pub state: State,
    pub prose: &'a str,
    pub shared: bool,
    pub asking: bool,
    pub rejection: Option<&'a str>,
}
pub struct Watch<'a> {
    session: &'a str,
    message: &'a str,
    fingerprint: &'a str,
    done: bool,
}
impl<'a> Watch<'a> {
    pub fn new(session: &'a str, message: &'a str, fingerprint: &'a str) -> Self {
        Self {
            session,
            message,
            fingerprint,
            done: false,
        }
    }
    pub fn observe(&mut self, event: Observation<'a>, hooks: &mut Hooks<'a>) -> Option<End<'a>> {
        if self.done || event.session != self.session || event.message != self.message {
            return None;
        }
        use State::*;
        let end = if event.fingerprint != self.fingerprint {
            End::Edited
        } else {
            match event.state {
                Queued | Pending | Running => return None,
                Success if event.asking => return None,
                Success if event.shared => End::Shared,
                Success => End::Success(event.prose),
                Failure => End::Failure(if event.shared { "" } else { event.prose }),
                Interrupted => End::Interrupted,
                Refused => {
                    hooks
                        .failures
                        .push((event.session, event.message, event.rejection));
                    End::Refused(event.rejection)
                }
                Unread => End::Unread,
                Unattributed => End::Unattributed,
                Removed => End::Removed,
            }
        };
        self.finish(event, end, hooks)
    }
    fn finish(
        &mut self,
        event: Observation<'a>,
        end: End<'a>,
        hooks: &mut Hooks<'a>,
    ) -> Option<End<'a>> {
        self.done = true;
        if matches!(
            event.state,
            State::Success | State::Failure | State::Interrupted
        ) && end != End::Edited
        {
            hooks.end(event.session, event.turn, end);
        }
        Some(end)
    }
}
#[derive(Clone, Copy)]
pub struct WakeTurn<'a> {
    pub origin: u64,
    pub state: State,
    pub prose: &'a str,
    pub steered: bool,
}
impl<'a> Watch<'a> {
    /// Only root turns in this session are supplied. The host clock owns the awake-time limit.
    pub fn background(
        &mut self,
        event: Observation<'a>,
        children: &[WakeTurn<'a>],
        blocking: bool,
        expired: bool,
        hooks: &mut Hooks<'a>,
    ) -> Option<End<'a>> {
        if event.state != State::Success
            || event.shared
            || event.asking
            || self.done
            || event.session != self.session
            || event.message != self.message
            || event.fingerprint != self.fingerprint
        {
            return self.observe(event, hooks);
        }
        let mut latest = None;
        let mut active = blocking;
        let mut prose = event.prose;
        for child in children
            .iter()
            .filter(|child| child.origin == event.turn && !child.steered)
        {
            latest = Some(child);
            if child.state == State::Running {
                active = true
            } else if !child.prose.trim().is_empty() {
                prose = child.prose
            }
        }
        if active && !expired {
            return None;
        }
        let end = match latest {
            Some(child) if child.state == State::Failure => End::Failure(child.prose),
            Some(child) if child.state == State::Interrupted => End::Interrupted,
            _ if active => End::TimedOut(prose),
            _ => End::Success(prose),
        };
        self.finish(event, end, hooks)
    }
}
