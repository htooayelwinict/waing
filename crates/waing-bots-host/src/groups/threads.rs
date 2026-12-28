//! A thread shares its parent roster and revision but has its own Core sessions and queue.
use super::{Audience, Host, Result, check_room, db, fault, owner};
use rusqlite::{Connection, OptionalExtension, params};
use waing_core::{
    OperationId, OperationState, Receipt, Sdk, SessionId, SessionKey, SessionSpec, Turn,
    TurnRequest, runtime::Driver,
};

#[derive(Debug, PartialEq, Eq)]
pub struct ThreadMember {
    pub bot: String,
    pub session: SessionKey,
    /// A profile selection only. The host must supply current workspace authority.
    pub coding: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GroupThread {
    pub id: String,
    pub created_at: i64,
    pub title: Option<String>,
    pub members: Vec<ThreadMember>,
}

fn scope(t: &Connection, room: &str, a: &Audience) -> Result<String> {
    let bot = control_scope(t, room, a)?;
    crate::store::require_dispatch(t, &bot)?;
    Ok(bot)
}

// A pause blocks new work, but the owner must still be able to stop and
// reconcile work admitted before the pause. Never return chat data here.
fn control_scope(t: &Connection, room: &str, a: &Audience) -> Result<String> {
    owner(a)?;
    let bot = super::mail::control_scope(t, room, a)?;
    t.execute_batch("CREATE TABLE IF NOT EXISTS group_threads(
        id TEXT PRIMARY KEY,room TEXT NOT NULL,created INTEGER NOT NULL,title TEXT,seq INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS thread_members(
        thread TEXT NOT NULL,bot TEXT NOT NULL,session TEXT UNIQUE NOT NULL,
        PRIMARY KEY(thread,bot));
        CREATE TABLE IF NOT EXISTS thread_coding(session TEXT PRIMARY KEY NOT NULL,workspace BLOB NOT NULL);
        CREATE TABLE IF NOT EXISTS thread_posts(
        thread TEXT NOT NULL,seq INTEGER NOT NULL,body TEXT NOT NULL,PRIMARY KEY(thread,seq));
        CREATE TABLE IF NOT EXISTS thread_cards(
        thread TEXT NOT NULL,seq INTEGER NOT NULL,session TEXT NOT NULL,operation TEXT UNIQUE NOT NULL,
        state TEXT NOT NULL DEFAULT 'waiting', started INTEGER NOT NULL DEFAULT 0, claimant TEXT,
        PRIMARY KEY(thread,seq,session));").map_err(db)?;
    Ok(bot)
}

pub(crate) fn title(text: &str) -> Result<String> {
    fn cut(text: &str, limit: usize) -> &str {
        let mut units = 0;
        for (i, c) in text.char_indices() {
            units += c.len_utf16();
            if units > limit {
                return &text[..i];
            }
        }
        text
    }
    let line = cut(text, 320)
        .split(super::drafts::space)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let short = cut(&line, 80).trim_end();
    if short.is_empty() {
        return Err(fault("invalid_argument"));
    }
    Ok(short.to_string())
}

fn key(id: &str) -> Result<SessionKey> {
    Ok(SessionKey {
        id: SessionId::new(id).map_err(|_| fault("storage_error"))?,
        generation: 1,
    })
}

fn load(t: &Connection, room: &str, id: &str) -> Result<GroupThread> {
    let (created_at, title) = t
        .query_row(
            "SELECT created,title FROM group_threads WHERE room=? AND id=?",
            [room, id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db)?
        .ok_or_else(|| fault("thread_missing"))?;
    let mut statement = t
        .prepare(
            "SELECT bot,session,EXISTS(SELECT 1 FROM thread_coding c WHERE c.session=m.session)
             FROM thread_members m WHERE thread=? ORDER BY rowid",
        )
        .map_err(db)?;
    let mut members = Vec::new();
    let mut rows = statement.query([id]).map_err(db)?;
    while let Some(row) = rows.next().map_err(db)? {
        members.push(ThreadMember {
            bot: row.get(0).map_err(db)?,
            session: key(&row.get::<_, String>(1).map_err(db)?)?,
            coding: row.get(2).map_err(db)?,
        });
    }
    Ok(GroupThread {
        id: id.into(),
        created_at,
        title,
        members,
    })
}

impl Host {
    /// Provision a fresh session for the room's local Bot. The host supplies
    /// its existing Core owner. A failed room commit retires the new session.
    pub fn create_thread(
        &self,
        room: &str,
        a: &Audience,
        sdk: &Sdk,
        now: i64,
    ) -> Result<GroupThread> {
        self.provision_thread(room, a, sdk, now, None)
    }

    /// Only the owner can select a coding session. Persist the profile, never
    /// the workspace grant. Each dispatch still requires a live host binding.
    pub fn create_coding_thread(
        &self,
        room: &str,
        a: &Audience,
        sdk: &Sdk,
        now: i64,
        tools: &dyn waing_core::runtime::Tools,
    ) -> Result<GroupThread> {
        owner(a)?;
        let workspace = tools
            .workspace_identity()
            .ok()
            .flatten()
            .ok_or_else(|| fault("denied"))?;
        self.provision_thread(room, a, sdk, now, Some(workspace))
    }

    fn provision_thread(
        &self,
        room: &str,
        a: &Audience,
        sdk: &Sdk,
        now: i64,
        workspace: Option<[u8; 32]>,
    ) -> Result<GroupThread> {
        let mut created = None;
        let result = self.lifecycle(|t| {
            let bot = scope(t, room, a)?;
            if bot.trim().is_empty() { return Err(fault("bot_missing")); }
            let (id, session): (String, String) = t.query_row(
                "SELECT 'bot-group-thread-'||lower(hex(randomblob(16))), 'room-'||lower(hex(randomblob(16)))",
                [], |r| Ok((r.get(0)?, r.get(1)?)),
            ).map_err(db)?;
            t.execute("INSERT INTO group_threads(id,room,created) VALUES(?,?,?)",
                params![id, room, now]).map_err(db)?;
            t.execute("INSERT INTO thread_members(thread,bot,session) VALUES(?,?,?)",
                params![id, bot, session]).map_err(db)?;
            if let Some(identity) = workspace {
                t.execute("INSERT INTO thread_coding(session,workspace) VALUES(?,?)",
                    params![session, identity.as_slice()]).map_err(db)?;
            }
            created = Some(sdk.owner().session(SessionSpec::Create(key(&session)?)).map_err(engine)?);
            load(t, room, &id)
        });
        if result.is_err()
            && let Some(handle) = created
        {
            handle.close().map_err(|_| fault("engine_unavailable"))?;
        }
        result
    }

    pub fn group_threads(&self, room: &str, a: &Audience) -> Result<Vec<GroupThread>> {
        self.lifecycle(|t| {
            scope(t, room, a)?;
            let mut q = t
                .prepare("SELECT id FROM group_threads WHERE room=? ORDER BY rowid")
                .map_err(db)?;
            q.query_map([room], |r| r.get::<_, String>(0))
                .map_err(db)?
                .map(|id| load(t, room, &id.map_err(db)?))
                .collect()
        })
    }

    pub fn rename_thread(&self, room: &str, id: &str, a: &Audience, name: &str) -> Result<()> {
        self.lifecycle(|t| {
            scope(t, room, a)?;
            if t.execute(
                "UPDATE group_threads SET title=? WHERE room=? AND id=?",
                params![title(name)?, room, id],
            )
            .map_err(db)?
                == 0
            {
                return Err(fault("thread_missing"));
            }
            Ok(())
        })
    }

    pub fn post_thread(
        &self,
        room: &str,
        id: &str,
        a: &Audience,
        body: &str,
        rev: i64,
    ) -> Result<i64> {
        self.lifecycle(|t| {
            scope(t, room, a)?;
            check_room(t, room, a, rev)?;
            let seq: i64 = t.query_row(
                "UPDATE group_threads SET title=COALESCE(title,?),seq=seq+1 WHERE room=? AND id=? RETURNING seq",
                params![title(body)?, room, id], |r| r.get(0),
            ).optional().map_err(db)?.ok_or_else(|| fault("thread_missing"))?;
            t.execute("INSERT INTO thread_posts(thread,seq,body) VALUES(?,?,?)",
                params![id, seq, body]).map_err(db)?;
            t.execute("INSERT INTO thread_cards(thread,seq,session,operation)
                SELECT thread,?2,session,lower(hex(randomblob(16))) FROM thread_members WHERE thread=?1",
                params![id, seq]).map_err(db)?;
            t.execute("UPDATE rooms SET rev=rev+1 WHERE id=?", [room]).map_err(db)?;
            Ok(seq)
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ThreadState {
    Waiting,
    Admitted,
    Running,
    StopPending,
    Stopped,
    Cancelled,
    Completed,
    Uncertain,
}

#[derive(Debug)]
pub struct ThreadCard {
    pub operation: OperationId,
    pub body: String,
    pub state: ThreadState,
    pub started: bool,
}

fn engine(_: waing_core::Error) -> waing_bots_wire::Fault {
    fault("engine_unavailable")
}

fn operation(value: &str) -> Result<OperationId> {
    OperationId::new(value).map_err(|_| fault("storage_error"))
}

fn resume(sdk: &Sdk, session: &str) -> Result<waing_core::Session> {
    sdk.local_session(SessionSpec::Resume(key(session)?))
        .map_err(engine)
}

// A terminal receipt wins even when Stop raced the last token. Never infer a
// successful cancellation from the presence of an intent alone.
fn reconcile(t: &Connection, id: &str, sdk: &Sdk, instance: &str) -> Result<()> {
    let mut q = t
        .prepare(
            "SELECT session,operation,state,claimant FROM thread_cards WHERE thread=?
        AND state IN ('admitted','stopping','uncertain')",
        )
        .map_err(db)?;
    let pending = q
        .query_map([id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    for (session, op, state, claimant) in pending {
        let session = resume(sdk, &session)?;
        let handle = session.automation_handle();
        let oid = operation(&op)?;
        let mut observed = handle.lookup(oid.clone()).map_err(engine)?;
        // Directory ownership fences prior hosts. An admitted operation with
        // no surviving caller cannot start. Retire it without retrying a turn.
        let abandoned = claimant != instance && matches!(observed, OperationState::Admitted(_));
        if (state == "stopping" || abandoned)
            && matches!(
                observed,
                OperationState::Running | OperationState::Admitted(_)
            )
        {
            match handle.cancel(oid.clone()) {
                Ok(_) | Err(waing_core::Error::Invalid) => {}
                Err(e) => return Err(engine(e)),
            }
            observed = handle.lookup(oid).map_err(engine)?;
        }
        let next = match observed {
            OperationState::Terminal { result, .. } => {
                let trace: serde_json::Value =
                    serde_json::from_str(&result).map_err(|_| fault("invalid_result"))?;
                if trace["cancelled"] == true {
                    "cancelled"
                } else {
                    "completed"
                }
            }
            OperationState::Uncertain => "uncertain",
            OperationState::Absent => return Err(fault("engine_unavailable")),
            _ => continue,
        };
        t.execute(
            "UPDATE thread_cards SET state=CASE WHEN ?1='cancelled' AND NOT started
                THEN 'stopped' ELSE ?1 END WHERE operation=?2",
            params![next, op],
        )
        .map_err(db)?;
    }
    Ok(())
}

impl Host {
    pub fn thread_cards(&self, room: &str, id: &str, a: &Audience) -> Result<Vec<ThreadCard>> {
        self.lifecycle(|t| {
            scope(t, room, a)?;
            load(t, room, id)?;
            let mut q = t
                .prepare(
                    "SELECT operation,body,state,started FROM thread_cards
                JOIN thread_posts USING(thread,seq) WHERE thread=? ORDER BY seq,session",
                )
                .map_err(db)?;
            let mut rows = q.query([id]).map_err(db)?;
            let mut cards = Vec::new();
            while let Some(r) = rows.next().map_err(db)? {
                let started = r.get(3).map_err(db)?;
                let state = match r.get::<_, String>(2).map_err(db)?.as_str() {
                    "waiting" => ThreadState::Waiting,
                    "admitted" if started => ThreadState::Running,
                    "admitted" => ThreadState::Admitted,
                    "stopping" => ThreadState::StopPending,
                    "stopped" => ThreadState::Stopped,
                    "completed" => ThreadState::Completed,
                    "cancelled" => ThreadState::Cancelled,
                    "uncertain" => ThreadState::Uncertain,
                    _ => return Err(fault("storage_error")),
                };
                cards.push(ThreadCard {
                    operation: operation(&r.get::<_, String>(0).map_err(db)?)?,
                    body: r.get(1).map_err(db)?,
                    state,
                    started,
                });
            }
            Ok(cards)
        })
    }

    /// Return queued cards and record the exact in-flight operations before
    /// asking Core to cancel. Recovery can only touch these same operations.
    pub fn stop_thread(
        &self,
        room: &str,
        id: &str,
        a: &Audience,
        sdk: &Sdk,
        rev: i64,
    ) -> Result<()> {
        self.lifecycle(|t| {
            control_scope(t, room, a)?;
            check_room(t, room, a, rev)?;
            load(t, room, id)?;
            t.execute(
                "UPDATE thread_cards SET state=CASE state WHEN 'waiting' THEN 'stopped'
                ELSE 'stopping' END WHERE thread=? AND state IN ('waiting','admitted')",
                [id],
            )
            .map_err(db)?;
            t.execute("UPDATE rooms SET rev=rev+1 WHERE id=?", [room])
                .map_err(db)?;
            Ok(())
        })?;
        self.reconcile_thread(room, id, a, sdk)
    }

    pub fn reconcile_thread(&self, room: &str, id: &str, a: &Audience, sdk: &Sdk) -> Result<()> {
        self.lifecycle(|t| {
            control_scope(t, room, a)?;
            load(t, room, id)?;
            reconcile(t, id, sdk, &self.instance)
        })
    }

    /// Claim one waiting post. Core owns execution, including the live abort flag.
    /// No host transaction remains open while the model or tools are running.
    pub fn run_thread(
        &self,
        room: &str,
        id: &str,
        a: &Audience,
        sdk: &Sdk,
        driver: &Driver<'_>,
    ) -> Result<Option<Receipt>> {
        // Match the supervisor: serialize admission with settings changes,
        // then release the guard as soon as Core owns the live cancellation flag.
        owner(a)?;
        let workspace = driver
            .tools
            .workspace_identity()
            .map_err(|_| fault("denied"))?;
        let mut start = Some(self.starts.read().map_err(|_| fault("host_busy"))?);
        let claim = self.lifecycle(|t| {
            let bot = scope(t, room, a)?;
            let thread = load(t, room, id)?;
            reconcile(t, id, sdk, &self.instance)?;
            let next = t
                .query_row(
                    "SELECT session,operation,body FROM thread_cards c
                JOIN thread_posts USING(thread,seq)
                WHERE thread=? AND state='waiting' AND NOT EXISTS(
                  SELECT 1 FROM thread_cards busy WHERE busy.session=c.session
                  AND busy.state IN ('admitted','stopping','uncertain'))
                ORDER BY seq LIMIT 1",
                    [id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(db)?;
            let Some((session, op, text)) = next else {
                return Ok(None);
            };
            let member = thread
                .members
                .iter()
                .find(|m| m.session.id.as_str() == session)
                .ok_or_else(|| fault("storage_error"))?;
            let coding = member.coding;
            let profile = if coding { "coding" } else { "personal" };
            if member.bot != bot
                || coding != workspace.is_some()
                || (coding && driver.constraints.is_none())
                || driver.constraints.is_some_and(|binding| {
                    binding.scope.session != member.session
                        || binding.scope.bot != member.bot
                        || binding.scope.profile != profile
                })
            {
                return Err(fault("denied"));
            }
            if let Some(identity) = workspace {
                let matches: bool = t.query_row(
                    "SELECT EXISTS(SELECT 1 FROM thread_coding WHERE session=? AND workspace=?)",
                    params![session, identity.as_slice()], |r| r.get(0),
                ).map_err(db)?;
                if !matches {
                    return Err(fault("denied"));
                }
            }
            let session = resume(sdk, &session)?;
            let request = TurnRequest {
                operation: operation(&op)?,
                turn: Turn::Prompt {
                    text,
                    images: vec![],
                },
            };
            let handle = session.automation_handle();
            match driver.constraints {
                Some(binding) => handle.submit_scoped(request.clone(), binding.scope),
                None => handle.submit(request.clone()),
            }
            .map_err(|error| match error {
                waing_core::Error::Revoked => fault("denied"),
                other => engine(other),
            })?;
            t.execute(
                "UPDATE thread_cards SET state='admitted',claimant=? WHERE operation=?",
                params![self.instance, op],
            )
            .map_err(db)?;
            Ok(Some((session, request)))
        })?;
        let Some((session, request)) = claim else {
            return Ok(None);
        };
        let op = request.operation.clone();
        let mut began = None;
        let result = session.run_notifying(driver, request, &mut |receipt| {
            drop(start.take());
            began = Some(self.lifecycle(|t| {
                t.execute(
                    "UPDATE thread_cards SET started=1 WHERE operation=?",
                    [receipt.operation.as_str()],
                )
                .map(drop)
                .map_err(db)
            }));
        });
        drop(start);
        // A driver may refuse the session before entering Core. Retire only
        // this admission so subsequent posts can run without replaying it.
        if result.is_err() && began.is_none() {
            self.lifecycle(|t| {
                t.execute(
                    "UPDATE thread_cards SET state='stopping'
                    WHERE operation=? AND state='admitted' AND NOT started",
                    [op.as_str()],
                )
                .map(drop)
                .map_err(db)
            })?;
        }
        self.reconcile_thread(room, id, a, sdk)?;
        began.transpose()?;
        result.map(Some).map_err(engine)
    }
}
