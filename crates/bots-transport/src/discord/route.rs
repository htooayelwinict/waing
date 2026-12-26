//! The host revision fences local access. A Gateway identity alone cannot
//! establish the recipient of an existing DM or current access to a thread.
use super::*;

impl Discord {
    pub fn on_revocation(&mut self, callback: impl Fn(&str, Revocation) -> bool + Send + Sync + 'static) {
        self.withdrawal = Some(Box::new(callback));
    }

    pub fn on_delivery(&mut self, callback: impl Fn(&str) -> bool + Send + Sync + 'static) {
        self.delivery_check = Some(Box::new(callback));
    }

    pub(super) fn flush_withdrawal(&mut self) {
        if let Some(scope) = self.outstanding
            && self.withdrawal.as_ref().is_some_and(|save| save(&self.installation, scope))
        {
            self.outstanding = None;
        }
    }

    pub(super) fn revoke(&mut self, scope: Revocation) {
        self.revoked = true;
        self.session = None;
        self.connection = None;
        self.pending = None;
        self.outstanding = self.withdrawal.is_some().then_some(scope);
        self.flush_withdrawal();
    }

    pub(super) fn current(&mut self) -> Result<(), PollError> {
        if self.revoked {
            self.flush_withdrawal();
            if self.outstanding.is_some() { return Err(Unavailable); }
            return Err(PollError::Unauthorized);
        }
        if self.delivery_check.as_ref().is_some_and(|check| !check(&self.installation)) {
            return Err(Unavailable);
        }
        Ok(())
    }

    // Never advance the saved Gateway sequence here. A control frame may
    // arrive while the host is deciding whether to acknowledge an older offer.
    pub(super) fn pending_control(&mut self, v: &Value) -> Result<(), PollError> {
        let seq = v["s"].as_u64().ok_or(Unavailable)?;
        let last = self.pending.as_ref().map(|(s,_)| *s)
            .or_else(|| self.session.as_ref().map(|s|s.sequence)).ok_or(Unavailable)?;
        if seq <= last { return Ok(()); }
        let data = &v["d"];
        let same = self.guild.as_deref().is_some_and(|guild| data["id"] == guild);
        let scoped = match self.guild.as_deref() {
            Some(guild) => data["guild_id"] == guild,
            None => data.get("guild_id").is_none(),
        };
        match v["t"].as_str().ok_or(Unavailable)? {
            "GUILD_DELETE" if same && data["unavailable"] == true => {
                self.unavailable = true;
                return Err(Unavailable);
            }
            "GUILD_CREATE" if same => {
                self.unavailable = data["unavailable"] == true;
                if self.unavailable { return Err(Unavailable); }
                return Ok(());
            }
            "GUILD_DELETE" if same => self.revoke(Revocation::Guild),
            "CHANNEL_DELETE" if scoped && (data["id"] == self.channel
                || self.parent.as_ref().is_some_and(|p| data["id"] == *p)) =>
                self.revoke(Revocation::Channel),
            "THREAD_DELETE" if scoped && self.guild.is_some() && data["id"] == self.channel =>
                self.revoke(Revocation::Channel),
            _ => return Ok(()),
        }
        if self.outstanding.is_some() { return Err(Unavailable); }
        Err(PollError::Unauthorized)
    }

    pub(super) fn inspect(&self, mut get: impl FnMut(&str) -> Result<Value, PollError>)
        -> Result<Option<String>, PollError>
    {
        // A held outbox can drain before the first READY in a new process.
        if self.session.is_none() {
            let me = get("/api/v10/users/@me")?;
            if me["id"] != self.bot || me["bot"] != true {
                return Err(PollError::Unauthorized);
            }
        }
        let channel = get(&format!("/api/v10/channels/{}", self.channel))?;
        if channel["id"] != self.channel { return Err(PollError::Unauthorized); }
        let kind = channel["type"].as_u64();
        match self.guild.as_deref() {
            None => {
                let peers = channel["recipients"].as_array().ok_or(PollError::Unauthorized)?;
                if kind != Some(1) || channel.get("guild_id").is_some()
                    || peers.len() != 1 || peers[0]["id"] != self.people[0]
                    || ["bot","system"].iter().any(|k| peers[0].get(*k).is_some_and(|v| v != false))
                {
                    return Err(PollError::Unauthorized);
                }
                Ok(None)
            }
            Some(guild) if channel["guild_id"] == guild => match kind {
                Some(0 | 5) if self.parent.is_none() => Ok(None),
                Some(10..=12) => {
                    let parent = channel["parent_id"].as_str().filter(|p| snowflake(p)
                        && *p != self.channel && self.parent.as_deref().is_none_or(|old|old == *p))
                        .ok_or(PollError::Unauthorized)?;
                    let thread = &channel["thread_metadata"];
                    if thread["archived"] != false || thread.get("locked").is_some_and(|v| v != false) {
                        return Err(Unavailable);
                    }
                    Ok(Some(parent.to_owned()))
                }
                _ => Err(PollError::Unauthorized),
            },
            _ => Err(PollError::Unauthorized),
        }
    }

    pub(super) fn preflight(&mut self) -> Result<(), PollError> {
        self.current()?;
        if self.unavailable { return Err(Unavailable); }
        // Only revision-bound host routes can admit work or drain a durable
        // outbox. The standalone protocol adapter has no installation record.
        if !self.installation.contains('@') { return Ok(()); }
        let mut lost = false;
        let result = self.inspect(|path| {
            let r = rest::request(&self.origin, path, &format!("Bot {}", self.token),
                None, None, Duration::from_secs(10)).map_err(|_|Unavailable)?;
            if let Some(PollError::RateLimited(delay)) = r.poll_error() {
                return Err(PollError::RateLimited(delay));
            }
            if path.starts_with("/api/v10/channels/") && matches!(r.status,403|404)
                && matches!(r.json["code"].as_u64(), Some(50001|10003))
            {
                lost = true;
                return Err(PollError::Unauthorized);
            }
            if r.status != 200 { return Err(r.poll_error().unwrap_or(Unavailable)); }
            Ok(r.json)
        });
        if lost {
            self.revoke(Revocation::Channel);
            if self.outstanding.is_some() { return Err(Unavailable); }
        }
        self.parent = result?;
        self.current()
    }

    fn check_waiting_controls(&mut self) -> Result<(), PollError> {
        if self.connection.is_some() && let Some((_, update)) = &self.pending
            && let Some(message) = &update.message
        {
            // Inspect waiting control frames without consuming the unacknowledged
            // dispatch, even after a long turn.
            let sent_at = message.sent_at;
            self.receive(None, Duration::from_millis(10), sent_at, true)?;
        }
        Ok(())
    }

    pub(super) fn before_delivery(&mut self) -> Result<(), PollError> {
        self.current()?;
        if self.unavailable { return Err(Unavailable); }
        self.check_waiting_controls()?;
        self.preflight()?;
        self.check_waiting_controls()?;
        self.current()
    }
}
